//! Compositor e conversor `BGRA → NV12` direto na GPU (D3D11 + HLSL `cs_5_0`).
//!
//! Mantém a textura capturada pelo WGC residente na VRAM e executa composição
//! horizontal (com PiP arredondado), composição vertical 9:16 (crop seguindo o
//! cursor, PiP flutuante ou modo dividido com câmera/imagem estática), conversão
//! BT.709 para `NV12` e downscale de preview diretamente em Compute Shaders.
//!
//! Tipos Win32/D3D11/COM permanecem estritamente confinados a este módulo e a
//! `src/capture/windows.rs`.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BIND_UNORDERED_ACCESS, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_FLAG_DO_NOT_WAIT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
    D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice,
    ID3D11Buffer, ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Query, ID3D11Resource, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11UnorderedAccessView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::core::{Interface, s};

use super::Frame;
use crate::encoder::nv12_frame_bytes;
use crate::memory::{BudgetLease, MemoryBudget, MemoryKind, MemoryPool};
use crate::overlay::{CameraFrame, OverlayRect, corner_radius};
use crate::settings::{CameraOverlay, VerticalPipStyle, VerticalSettings, VerticalSplitImageFit};
use crate::vertical::{
    CropRectF, EMPTY_BG_BGRA, SPLIT_DIVIDER_BGRA, StaticImage, center_cover_crop, contain_fit_rect,
    split_heights,
};

const HLSL_DOWNSCALE_2X: &str = r#"
cbuffer Downscale2xParams : register(b0) {
    uint src_w;
    uint src_h;
    uint dst_w;
    uint dst_h;
};

Texture2D<float4> src_tex : register(t0);
SamplerState linear_clamp : register(s0);
RWTexture2D<unorm float4> out_half : register(u0);

[numthreads(8, 8, 1)]
void cs_downscale_2x(uint3 tid : SV_DispatchThreadID) {
    if (tid.x >= dst_w || tid.y >= dst_h) {
        return;
    }
    float2 inv_dst = 1.0 / float2(max(dst_w, 1u), max(dst_h, 1u));
    float2 cell = float2(tid.x, tid.y);
    float2 uv00 = (cell + float2(0.25, 0.25)) * inv_dst;
    float2 uv10 = (cell + float2(0.75, 0.25)) * inv_dst;
    float2 uv01 = (cell + float2(0.25, 0.75)) * inv_dst;
    float2 uv11 = (cell + float2(0.75, 0.75)) * inv_dst;
    float4 sum = src_tex.SampleLevel(linear_clamp, uv00, 0.0)
               + src_tex.SampleLevel(linear_clamp, uv10, 0.0)
               + src_tex.SampleLevel(linear_clamp, uv01, 0.0)
               + src_tex.SampleLevel(linear_clamp, uv11, 0.0);
    out_half[tid.xy] = sum * 0.25;
}
"#;

const HLSL_HORIZONTAL_NV12: &str = r#"
cbuffer HorizontalParams : register(b0) {
    uint out_w;
    uint out_h;
    uint src_w;
    uint src_h;
    uint pip_enabled;
    uint pip_x;
    uint pip_y;
    uint pip_w;
    uint pip_h;
    uint cam_w;
    uint cam_h;
    uint filter_taps_x;
    float pip_radius;
    uint filter_taps_y;
    float2 _pad1;
};

Texture2D<float4> src_tex : register(t0);
Texture2D<float4> cam_tex : register(t1);
SamplerState linear_clamp : register(s0);

RWTexture2D<unorm float> out_y : register(u0);
RWTexture2D<unorm float2> out_uv : register(u1);

float corner_coverage(float lx, float ly, float rw, float rh, float radius) {
    if (radius <= 0.0) {
        return 1.0;
    }
    float dx = 0.0;
    if (lx < radius) {
        dx = radius - lx;
    } else if (lx > rw - radius) {
        dx = lx - (rw - radius);
    }
    float dy = 0.0;
    if (ly < radius) {
        dy = radius - ly;
    } else if (ly > rh - radius) {
        dy = ly - (rh - radius);
    }
    if (dx <= 0.0 || dy <= 0.0) {
        return 1.0;
    }
    float dist = sqrt(dx * dx + dy * dy);
    return saturate(0.5 - (dist - radius));
}

float3 sample_horizontal(uint px, uint py) {
    float3 col;
    if (filter_taps_x <= 1u && filter_taps_y <= 1u) {
        float2 uv = (float2(px, py) + 0.5) / float2(max(out_w, 1u), max(out_h, 1u));
        col = src_tex.SampleLevel(linear_clamp, uv, 0.0).rgb;
    } else {
        uint tx_count = clamp(filter_taps_x, 1u, 4u);
        uint ty_count = clamp(filter_taps_y, 1u, 4u);
        float2 inv_out = 1.0 / float2(max(out_w, 1u), max(out_h, 1u));
        float3 acc = float3(0.0, 0.0, 0.0);
        [loop]
        for (uint ty = 0u; ty < ty_count; ++ty) {
            float oy = (float(ty) + 0.5) / float(ty_count) - 0.5;
            [loop]
            for (uint tx = 0u; tx < tx_count; ++tx) {
                float ox = (float(tx) + 0.5) / float(tx_count) - 0.5;
                float2 suv = (float2(px, py) + 0.5 + float2(ox, oy)) * inv_out;
                acc += src_tex.SampleLevel(linear_clamp, suv, 0.0).rgb;
            }
        }
        col = acc / float(tx_count * ty_count);
    }
    if (pip_enabled != 0 &&
        px >= pip_x && px < pip_x + pip_w &&
        py >= pip_y && py < pip_y + pip_h) {
        float lx = float(px - pip_x) + 0.5;
        float ly = float(py - pip_y) + 0.5;
        float cov = corner_coverage(lx, ly, float(pip_w), float(pip_h), pip_radius);
        if (cov > 0.0) {
            float2 cuv = float2(lx / float(pip_w), ly / float(pip_h));
            float4 cam = cam_tex.SampleLevel(linear_clamp, cuv, 0.0);
            float alpha = saturate(cam.a * cov);
            col = lerp(col, cam.rgb, alpha);
        }
    }
    return col;
}

float rgb_to_y(float3 rgb) {
    float3 c = saturate(rgb) * 255.0;
    float y = 16.0 + (47.0 * c.r + 157.0 * c.g + 16.0 * c.b + 128.0) / 256.0;
    return saturate(y / 255.0);
}

float2 rgb_to_uv(float3 avg_rgb) {
    float3 c = saturate(avg_rgb) * 255.0;
    float u = 128.0 + (-26.0 * c.r - 86.0 * c.g + 112.0 * c.b + 128.0) / 256.0;
    float v = 128.0 + (112.0 * c.r - 102.0 * c.g - 10.0 * c.b + 128.0) / 256.0;
    return float2(saturate(u / 255.0), saturate(v / 255.0));
}

[numthreads(8, 8, 1)]
void cs_horizontal_nv12(uint3 tid : SV_DispatchThreadID) {
    uint bx = tid.x * 2;
    uint by = tid.y * 2;
    if (bx + 1 >= out_w || by + 1 >= out_h) {
        return;
    }

    float3 c00 = sample_horizontal(bx, by);
    float3 c01 = sample_horizontal(bx + 1, by);
    float3 c10 = sample_horizontal(bx, by + 1);
    float3 c11 = sample_horizontal(bx + 1, by + 1);

    out_y[uint2(bx, by)] = rgb_to_y(c00);
    out_y[uint2(bx + 1, by)] = rgb_to_y(c01);
    out_y[uint2(bx, by + 1)] = rgb_to_y(c10);
    out_y[uint2(bx + 1, by + 1)] = rgb_to_y(c11);

    float3 avg = (c00 + c01 + c10 + c11) * 0.25;
    out_uv[tid.xy] = rgb_to_uv(avg);
}
"#;

const HLSL_VERTICAL_NV12: &str = r#"
cbuffer VerticalParams : register(b0) {
    uint out_w;
    uint out_h;
    uint src_w;
    uint src_h;
    float crop_x;
    float crop_y;
    float crop_w;
    float crop_h;
    uint split_mode;
    uint screen_y;
    uint screen_h;
    uint panel_y;
    uint panel_h;
    uint divider_y;
    uint panel_kind; // 0 = vazio, 1 = câmera, 2 = imagem estática
    uint _pad0;
    float panel_src_w;
    float panel_src_h;
    float _pad1;
    float _pad2;
    float panel_crop_x;
    float panel_crop_y;
    float panel_crop_w;
    float panel_crop_h;
    uint panel_dst_x;
    uint panel_dst_y;
    uint panel_dst_w;
    uint panel_dst_h;
    uint pip_enabled;
    uint pip_x;
    uint pip_y;
    uint pip_w;
    uint pip_h;
    float pip_radius;
    float empty_r;
    float empty_g;
    float empty_b;
    float div_r;
    float div_g;
    float div_b;
    uint filter_taps_x;
    uint filter_taps_y;
    uint _pad5;
    uint _pad6;
};

Texture2D<float4> src_tex : register(t0);
Texture2D<float4> cam_tex : register(t1);
Texture2D<float4> img_tex : register(t2);
SamplerState linear_clamp : register(s0);

RWTexture2D<unorm float> out_y : register(u0);
RWTexture2D<unorm float2> out_uv : register(u1);

float corner_coverage(float lx, float ly, float rw, float rh, float radius) {
    if (radius <= 0.0) {
        return 1.0;
    }
    float dx = 0.0;
    if (lx < radius) {
        dx = radius - lx;
    } else if (lx > rw - radius) {
        dx = lx - (rw - radius);
    }
    float dy = 0.0;
    if (ly < radius) {
        dy = radius - ly;
    } else if (ly > rh - radius) {
        dy = ly - (rh - radius);
    }
    if (dx <= 0.0 || dy <= 0.0) {
        return 1.0;
    }
    float dist = sqrt(dx * dx + dy * dy);
    return saturate(0.5 - (dist - radius));
}

float2 crop_uv(float lx, float ly, float dst_w, float dst_h, float cx, float cy, float cw, float ch, float sw, float sh) {
    float sx = cx + (lx / max(dst_w, 1.0)) * cw;
    float sy = cy + (ly / max(dst_h, 1.0)) * ch;
    float min_u = 0.5 / max(sw, 1.0);
    float min_v = 0.5 / max(sh, 1.0);
    float max_u = 1.0 - min_u;
    float max_v = 1.0 - min_v;
    return float2(clamp(sx / max(sw, 1.0), min_u, max_u), clamp(sy / max(sh, 1.0), min_v, max_v));
}

float3 sample_src_area(float lx, float ly, float dst_w, float dst_h) {
    if (filter_taps_x <= 1u && filter_taps_y <= 1u) {
        float2 uv = crop_uv(lx, ly, dst_w, dst_h, crop_x, crop_y, crop_w, crop_h, float(src_w), float(src_h));
        return src_tex.SampleLevel(linear_clamp, uv, 0.0).rgb;
    }
    uint tx_count = clamp(filter_taps_x, 1u, 4u);
    uint ty_count = clamp(filter_taps_y, 1u, 4u);
    float3 acc = float3(0.0, 0.0, 0.0);
    [loop]
    for (uint ty = 0u; ty < ty_count; ++ty) {
        float oy = (float(ty) + 0.5) / float(ty_count) - 0.5;
        [loop]
        for (uint tx = 0u; tx < tx_count; ++tx) {
            float ox = (float(tx) + 0.5) / float(tx_count) - 0.5;
            float2 uv = crop_uv(lx + ox, ly + oy, dst_w, dst_h, crop_x, crop_y, crop_w, crop_h, float(src_w), float(src_h));
            acc += src_tex.SampleLevel(linear_clamp, uv, 0.0).rgb;
        }
    }
    return acc / float(tx_count * ty_count);
}

float3 sample_vertical(uint px, uint py) {
    float3 empty_bg = float3(empty_r, empty_g, empty_b);
    float3 divider_rgb = float3(div_r, div_g, div_b);

    if (split_mode != 0) {
        if (divider_y > 0 && divider_y < out_h) {
            uint start_y = divider_y - 1;
            uint end_y = min(start_y + 2, out_h);
            if (py >= start_y && py < end_y) {
                return divider_rgb;
            }
        }
        if (py >= screen_y && py < screen_y + screen_h) {
            float lx = float(px) + 0.5;
            float ly = float(py - screen_y) + 0.5;
            return sample_src_area(lx, ly, float(out_w), float(screen_h));
        }
        if (py >= panel_y && py < panel_y + panel_h) {
            uint ly_u = py - panel_y;
            if (panel_kind != 0 &&
                px >= panel_dst_x && px < panel_dst_x + panel_dst_w &&
                ly_u >= panel_dst_y && ly_u < panel_dst_y + panel_dst_h) {
                float lx = float(px - panel_dst_x) + 0.5;
                float ly = float(ly_u - panel_dst_y) + 0.5;
                float2 uv = crop_uv(
                    lx,
                    ly,
                    float(panel_dst_w),
                    float(panel_dst_h),
                    panel_crop_x,
                    panel_crop_y,
                    panel_crop_w,
                    panel_crop_h,
                    panel_src_w,
                    panel_src_h
                );
                float4 p = (panel_kind == 1)
                    ? cam_tex.SampleLevel(linear_clamp, uv, 0.0)
                    : img_tex.SampleLevel(linear_clamp, uv, 0.0);
                return lerp(empty_bg, p.rgb, saturate(p.a));
            }
            return empty_bg;
        }
        return empty_bg;
    }

    float3 col = sample_src_area(float(px) + 0.5, float(py) + 0.5, float(out_w), float(out_h));
    if (pip_enabled != 0 &&
        px >= pip_x && px < pip_x + pip_w &&
        py >= pip_y && py < pip_y + pip_h) {
        float lx = float(px - pip_x) + 0.5;
        float ly = float(py - pip_y) + 0.5;
        float cov = corner_coverage(lx, ly, float(pip_w), float(pip_h), pip_radius);
        if (cov > 0.0) {
            float2 cuv = float2(lx / float(pip_w), ly / float(pip_h));
            float4 cam = cam_tex.SampleLevel(linear_clamp, cuv, 0.0);
            float alpha = saturate(cam.a * cov);
            col = lerp(col, cam.rgb, alpha);
        }
    }
    return col;
}

float rgb_to_y(float3 rgb) {
    float3 c = saturate(rgb) * 255.0;
    float y = 16.0 + (47.0 * c.r + 157.0 * c.g + 16.0 * c.b + 128.0) / 256.0;
    return saturate(y / 255.0);
}

float2 rgb_to_uv(float3 avg_rgb) {
    float3 c = saturate(avg_rgb) * 255.0;
    float u = 128.0 + (-26.0 * c.r - 86.0 * c.g + 112.0 * c.b + 128.0) / 256.0;
    float v = 128.0 + (112.0 * c.r - 102.0 * c.g - 10.0 * c.b + 128.0) / 256.0;
    return float2(saturate(u / 255.0), saturate(v / 255.0));
}

[numthreads(8, 8, 1)]
void cs_vertical_nv12(uint3 tid : SV_DispatchThreadID) {
    uint bx = tid.x * 2;
    uint by = tid.y * 2;
    if (bx + 1 >= out_w || by + 1 >= out_h) {
        return;
    }

    float3 c00 = sample_vertical(bx, by);
    float3 c01 = sample_vertical(bx + 1, by);
    float3 c10 = sample_vertical(bx, by + 1);
    float3 c11 = sample_vertical(bx + 1, by + 1);

    out_y[uint2(bx, by)] = rgb_to_y(c00);
    out_y[uint2(bx + 1, by)] = rgb_to_y(c01);
    out_y[uint2(bx, by + 1)] = rgb_to_y(c10);
    out_y[uint2(bx + 1, by + 1)] = rgb_to_y(c11);

    float3 avg = (c00 + c01 + c10 + c11) * 0.25;
    out_uv[tid.xy] = rgb_to_uv(avg);
}
"#;

const HLSL_NV12_TO_PREVIEW_RGBA: &str = r#"
cbuffer PreviewParams : register(b0) {
    uint src_w;
    uint src_h;
    uint dst_w;
    uint dst_h;
};

Texture2D<unorm float> in_y : register(t0);
Texture2D<unorm float2> in_uv : register(t1);
RWTexture2D<unorm float4> out_rgba : register(u0);

[numthreads(8, 8, 1)]
void cs_nv12_to_preview_rgba(uint3 tid : SV_DispatchThreadID) {
    if (tid.x >= dst_w || tid.y >= dst_h) {
        return;
    }
    int sx = int((tid.x * src_w) / max(dst_w, 1u));
    int sy = int((tid.y * src_h) / max(dst_h, 1u));
    float y = in_y.Load(int3(sx, sy, 0)) * 255.0 - 16.0;
    float2 uv = in_uv.Load(int3(sx / 2, sy / 2, 0)) * 255.0 - 128.0;
    float r = saturate((1.164384 * y + 1.792741 * uv.y) / 255.0);
    float g = saturate((1.164384 * y - 0.213249 * uv.x - 0.532909 * uv.y) / 255.0);
    float b = saturate((1.164384 * y + 2.112402 * uv.x) / 255.0);
    out_rgba[tid.xy] = float4(r, g, b, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct Downscale2xParams {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct HorizontalParams {
    out_w: u32,
    out_h: u32,
    src_w: u32,
    src_h: u32,
    pip_enabled: u32,
    pip_x: u32,
    pip_y: u32,
    pip_w: u32,
    pip_h: u32,
    cam_w: u32,
    cam_h: u32,
    filter_taps_x: u32,
    pip_radius: f32,
    filter_taps_y: u32,
    _pad1: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct VerticalParams {
    out_w: u32,
    out_h: u32,
    src_w: u32,
    src_h: u32,
    crop_x: f32,
    crop_y: f32,
    crop_w: f32,
    crop_h: f32,
    split_mode: u32,
    screen_y: u32,
    screen_h: u32,
    panel_y: u32,
    panel_h: u32,
    divider_y: u32,
    panel_kind: u32,
    _pad0: u32,
    panel_src_w: f32,
    panel_src_h: f32,
    _pad1: f32,
    _pad2: f32,
    panel_crop_x: f32,
    panel_crop_y: f32,
    panel_crop_w: f32,
    panel_crop_h: f32,
    panel_dst_x: u32,
    panel_dst_y: u32,
    panel_dst_w: u32,
    panel_dst_h: u32,
    pip_enabled: u32,
    pip_x: u32,
    pip_y: u32,
    pip_w: u32,
    pip_h: u32,
    pip_radius: f32,
    empty_r: f32,
    empty_g: f32,
    empty_b: f32,
    div_r: f32,
    div_g: f32,
    div_b: f32,
    filter_taps_x: u32,
    filter_taps_y: u32,
    _pad5: u32,
    _pad6: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct PreviewParams {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

const _: () = assert!(std::mem::size_of::<Downscale2xParams>().is_multiple_of(16));
const _: () = assert!(std::mem::size_of::<HorizontalParams>().is_multiple_of(16));
const _: () = assert!(std::mem::size_of::<VerticalParams>().is_multiple_of(16));
const _: () = assert!(std::mem::size_of::<PreviewParams>().is_multiple_of(16));

struct CompiledShaders {
    downscale_2x: Vec<u8>,
    horizontal: Vec<u8>,
    vertical: Vec<u8>,
    preview: Vec<u8>,
}

static SHADER_BYTECODE: OnceLock<std::result::Result<CompiledShaders, String>> = OnceLock::new();
static HW_SUPPORT_CACHE: OnceLock<bool> = OnceLock::new();

fn compile_shader(
    source: &str,
    entry: windows::core::PCSTR,
) -> std::result::Result<Vec<u8>, String> {
    let mut code: Option<ID3DBlob> = None;
    let mut error_msgs: Option<ID3DBlob> = None;
    // SAFETY: `source.as_bytes()` e `entry` são válidos durante a chamada;
    // os ponteiros de saída são inicializados pela API em caso de sucesso/erro.
    let hr = unsafe {
        D3DCompile(
            source.as_ptr().cast::<c_void>(),
            source.len(),
            s!("deskrec_gpu.hlsl"),
            None,
            None,
            entry,
            s!("cs_5_0"),
            0,
            0,
            &mut code,
            Some(&mut error_msgs),
        )
    };
    if let Err(err) = hr {
        let details = error_msgs
            .as_ref()
            .map(blob_to_string)
            .unwrap_or_else(|| err.to_string());
        return Err(format!("falha ao compilar shader HLSL: {details}"));
    }
    let Some(blob) = code else {
        return Err("D3DCompile retornou blob vazio".to_string());
    };
    Ok(blob_to_bytes(&blob))
}

fn blob_to_bytes(blob: &ID3DBlob) -> Vec<u8> {
    // SAFETY: `blob` é um `ID3DBlob` válido retornado por `D3DCompile`.
    unsafe {
        let ptr = blob.GetBufferPointer().cast::<u8>();
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr, len).to_vec()
        }
    }
}

fn blob_to_string(blob: &ID3DBlob) -> String {
    String::from_utf8_lossy(&blob_to_bytes(blob))
        .trim()
        .to_string()
}

fn compiled_shaders() -> std::result::Result<&'static CompiledShaders, &'static str> {
    SHADER_BYTECODE
        .get_or_init(|| {
            Ok(CompiledShaders {
                downscale_2x: compile_shader(HLSL_DOWNSCALE_2X, s!("cs_downscale_2x"))?,
                horizontal: compile_shader(HLSL_HORIZONTAL_NV12, s!("cs_horizontal_nv12"))?,
                vertical: compile_shader(HLSL_VERTICAL_NV12, s!("cs_vertical_nv12"))?,
                preview: compile_shader(HLSL_NV12_TO_PREVIEW_RGBA, s!("cs_nv12_to_preview_rgba"))?,
            })
        })
        .as_ref()
        .map_err(String::as_str)
}

/// Verifica se os compute shaders HLSL compilam com `d3dcompiler_47.dll`.
pub(crate) fn shaders_available() -> bool {
    compiled_shaders().is_ok()
}

fn create_event_query(device: &ID3D11Device) -> Result<ID3D11Query> {
    let desc = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_EVENT,
        MiscFlags: 0,
    };
    let mut query = None;
    // SAFETY: `desc` é válido para `D3D11_QUERY_EVENT` sem flags extras.
    unsafe {
        device
            .CreateQuery(&desc, Some(&mut query))
            .context("CreateQuery (D3D11_QUERY_EVENT)")?;
    }
    query.ok_or_else(|| anyhow!("CreateQuery retornou None"))
}

/// Valida em uma textura staging 2×2 se o driver suporta `D3D11_MAP_FLAG_DO_NOT_WAIT`
/// ou o fallback não-bloqueante via `D3D11_QUERY_EVENT` (`DONOTFLUSH`).
fn probe_do_not_wait_support(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<()> {
    let probe_tex = create_staging_read(device, 2, 2, DXGI_FORMAT_B8G8R8A8_UNORM)?;
    let resource: ID3D11Resource = probe_tex.cast().context("cast probe staging")?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: `probe_tex` é `D3D11_USAGE_STAGING` 2×2 com `CPU_ACCESS_READ`.
    let res = unsafe {
        context.Map(
            &resource,
            0,
            D3D11_MAP_READ,
            D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
            Some(&mut mapped),
        )
    };
    match res {
        Ok(()) => {
            // SAFETY: desfaz o `Map` bem-sucedido do probe.
            unsafe {
                context.Unmap(&resource, 0);
            }
            Ok(())
        }
        Err(err) if err.code() == DXGI_ERROR_WAS_STILL_DRAWING => Ok(()),
        Err(err) if err.code() == E_INVALIDARG => {
            let query = create_event_query(device)?;
            let mut signaled: u32 = 0;
            // SAFETY: `query` é `D3D11_QUERY_EVENT` (`sizeof(BOOL) == 4`); `DONOTFLUSH` não bloqueia.
            let res = unsafe {
                context.End(&query);
                context.GetData(
                    &query,
                    Some((&mut signaled as *mut u32).cast::<c_void>()),
                    std::mem::size_of::<u32>() as u32,
                    D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                )
            };
            res.context("driver D3D11 sem suporte a DO_NOT_WAIT nem D3D11_QUERY_EVENT")
        }
        Err(err) => Err(err).context("probe DO_NOT_WAIT em staging 2x2"),
    }
}

/// Pré-valida suporte real de hardware D3D11 + compilação/criação dos shaders +
/// readback assíncrono `DO_NOT_WAIT` antes de abrir a captura WGC.
pub(crate) fn probe_hardware_support() -> bool {
    *HW_SUPPORT_CACHE.get_or_init(|| {
        if compiled_shaders().is_err() {
            return false;
        }
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        // SAFETY: criação padrão de device D3D11 hardware apenas para validação.
        let ok = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .is_ok()
        };
        if !ok {
            return false;
        }
        let (Some(device), Some(context)) = (device, context) else {
            return false;
        };
        D3D11GpuCompositor::new(device, context).is_ok()
    })
}

/// Cria um frame `NV12` preto (BT.709 limited range: `Y = 16`, `UV = 128`).
pub(crate) fn make_black_nv12(width: u32, height: u32) -> Arc<Vec<u8>> {
    let y_len = width as usize * height as usize;
    let total = nv12_frame_bytes(width, height);
    let mut data = vec![128u8; total];
    data[..y_len].fill(16);
    Arc::new(data)
}

enum MapOutcome<'a> {
    Ready(MappedRead<'a>),
    StillDrawing,
    Unsupported,
}

struct MappedRead<'a> {
    context: &'a ID3D11DeviceContext,
    resource: ID3D11Resource,
    mapped: D3D11_MAPPED_SUBRESOURCE,
}

impl<'a> MappedRead<'a> {
    fn map<T: Interface>(context: &'a ID3D11DeviceContext, texture: &T) -> Result<Self> {
        let resource: ID3D11Resource = texture.cast().context("cast para ID3D11Resource")?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `resource` é uma textura `D3D11_USAGE_STAGING` válida com `CPU_ACCESS_READ`.
        unsafe {
            context
                .Map(&resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("ID3D11DeviceContext::Map")?;
        }
        Ok(Self {
            context,
            resource,
            mapped,
        })
    }

    fn try_map_nonblocking<T: Interface>(
        context: &'a ID3D11DeviceContext,
        texture: &T,
        event_query: Option<&ID3D11Query>,
    ) -> Result<MapOutcome<'a>> {
        let resource: ID3D11Resource = texture.cast().context("cast para ID3D11Resource")?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `resource` é uma textura `D3D11_USAGE_STAGING` válida com `CPU_ACCESS_READ`;
        // `D3D11_MAP_FLAG_DO_NOT_WAIT` evita bloquear a CPU caso a GPU ainda esteja gravando.
        let res = unsafe {
            context.Map(
                &resource,
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                Some(&mut mapped),
            )
        };
        match res {
            Ok(()) => Ok(MapOutcome::Ready(Self {
                context,
                resource,
                mapped,
            })),
            Err(err) if err.code() == DXGI_ERROR_WAS_STILL_DRAWING => Ok(MapOutcome::StillDrawing),
            Err(err) if err.code() == E_INVALIDARG => {
                // Nunca faz fallback silencioso para `Map(..., 0)` bloqueante: só mapeia
                // quando `D3D11_QUERY_EVENT` (`DONOTFLUSH`) já confirmou conclusão na GPU.
                let Some(query) = event_query else {
                    return Ok(MapOutcome::Unsupported);
                };
                let mut signaled: u32 = 0;
                // SAFETY: `query` é `D3D11_QUERY_EVENT` (`sizeof(BOOL) == 4`) encerrada
                // logo após o `CopyResource` deste slot; `DONOTFLUSH` nunca bloqueia.
                let res = unsafe {
                    context.GetData(
                        query,
                        Some((&mut signaled as *mut u32).cast::<c_void>()),
                        std::mem::size_of::<u32>() as u32,
                        D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                    )
                };
                match res {
                    Ok(()) if signaled != 0 => {
                        // SAFETY: a query sinalizada garante que o recurso não está em uso pela GPU.
                        unsafe {
                            context
                                .Map(&resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                                .context("ID3D11DeviceContext::Map (query ready)")?;
                        }
                        Ok(MapOutcome::Ready(Self {
                            context,
                            resource,
                            mapped,
                        }))
                    }
                    Ok(()) => Ok(MapOutcome::StillDrawing),
                    Err(_) => Ok(MapOutcome::Unsupported),
                }
            }
            Err(err) => Err(err).context("ID3D11DeviceContext::Map (DO_NOT_WAIT)"),
        }
    }

    fn copy_rows_into(&self, row_bytes: usize, rows: usize, dst: &mut [u8]) -> Result<()> {
        let total = row_bytes
            .checked_mul(rows)
            .context("overflow ao calcular tamanho do readback")?;
        if dst.len() < total {
            bail!("buffer de destino curto para readback GPU");
        }
        let pitch = self.mapped.RowPitch as usize;
        if self.mapped.pData.is_null() || pitch < row_bytes {
            bail!("RowPitch inválido no staging texture D3D11 ({pitch} < {row_bytes})");
        }
        // SAFETY: o driver garante `rows * pitch` bytes legíveis enquanto mapeado.
        let src =
            unsafe { std::slice::from_raw_parts(self.mapped.pData.cast::<u8>(), rows * pitch) };
        if pitch == row_bytes {
            dst[..total].copy_from_slice(&src[..total]);
        } else {
            for y in 0..rows {
                let s = y * pitch;
                let d = y * row_bytes;
                dst[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
            }
        }
        Ok(())
    }
}

impl Drop for MappedRead<'_> {
    fn drop(&mut self) {
        // SAFETY: desfaz exatamente uma vez o `Map` bem-sucedido feito em `map()`.
        unsafe {
            self.context.Unmap(&self.resource, 0);
        }
    }
}

struct GpuTexture2dSrv {
    width: u32,
    height: u32,
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    _vram_lease: Option<BudgetLease>,
}

impl GpuTexture2dSrv {
    fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        initial: Option<&[u8]>,
    ) -> Result<Self> {
        Self::new_with_budget(
            device,
            width,
            height,
            format,
            initial,
            None,
            MemoryPool::Compositor,
        )
    }

    fn new_with_budget(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        initial: Option<&[u8]>,
        budget: Option<&Arc<MemoryBudget>>,
        pool: MemoryPool,
    ) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init_data = initial.map(|bytes| D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast::<c_void>(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        });
        let mut tex = None;
        // SAFETY: descritor válido e `init_data` (quando presente) aponta para buffer válido.
        unsafe {
            device
                .CreateTexture2D(
                    &desc,
                    init_data.as_ref().map(|d| d as *const _),
                    Some(&mut tex),
                )
                .context("CreateTexture2D (SRV)")?;
        }
        let tex = tex.ok_or_else(|| anyhow!("CreateTexture2D retornou None"))?;
        let mut srv = None;
        // SAFETY: `tex` possui `D3D11_BIND_SHADER_RESOURCE`.
        unsafe {
            device
                .CreateShaderResourceView(&tex, None, Some(&mut srv))
                .context("CreateShaderResourceView")?;
        }
        let srv = srv.ok_or_else(|| anyhow!("CreateShaderResourceView retornou None"))?;
        let vram_bytes = texture_bytes_estimate(width, height, format);
        let _vram_lease = budget.map(|b| b.reserve(MemoryKind::GpuVram, pool, vram_bytes));
        Ok(Self {
            width,
            height,
            tex,
            srv,
            _vram_lease,
        })
    }
}

fn texture_bytes_estimate(width: u32, height: u32, format: DXGI_FORMAT) -> u64 {
    let bpp = if format == DXGI_FORMAT_R8_UNORM {
        1u64
    } else if format == DXGI_FORMAT_R8G8_UNORM {
        2u64
    } else {
        4u64
    };
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(bpp)
}

/// Estratégia de filtragem no downscale na GPU (N5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub(crate) enum DownscaleFilterMode {
    #[default]
    Auto,
    Bilinear,
    BoxArea,
    TwoPass,
}

impl DownscaleFilterMode {
    pub(crate) fn from_env() -> Self {
        let Ok(raw) = std::env::var("DESKREC_GPU_FILTER") else {
            return Self::Auto;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "bilinear" => Self::Bilinear,
            "box" | "boxarea" | "box_area" | "box-area" => Self::BoxArea,
            "twopass" | "two_pass" | "two-pass" => Self::TwoPass,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DownscalePlan {
    use_two_pass: bool,
    taps_x: u32,
    taps_y: u32,
}

fn resolve_downscale_plan(
    mode: DownscaleFilterMode,
    src_w: u32,
    src_h: u32,
    region_w: f32,
    region_h: f32,
    dst_w: u32,
    dst_h: u32,
) -> DownscalePlan {
    let dst_wf = dst_w.max(1) as f32;
    let dst_hf = dst_h.max(1) as f32;
    let ratio_x = region_w / dst_wf;
    let ratio_y = region_h / dst_hf;
    let max_ratio = ratio_x.max(ratio_y);
    let can_two_pass = src_w >= 2 && src_h >= 2;

    match mode {
        DownscaleFilterMode::Bilinear => DownscalePlan {
            use_two_pass: false,
            taps_x: 1,
            taps_y: 1,
        },
        DownscaleFilterMode::BoxArea => DownscalePlan {
            use_two_pass: false,
            taps_x: ratio_x.ceil().clamp(2.0, 4.0) as u32,
            taps_y: ratio_y.ceil().clamp(2.0, 4.0) as u32,
        },
        DownscaleFilterMode::TwoPass => {
            if !can_two_pass {
                return DownscalePlan {
                    use_two_pass: false,
                    taps_x: 1,
                    taps_y: 1,
                };
            }
            let half_w = (src_w / 2).max(1);
            let half_h = (src_h / 2).max(1);
            let eff_rx = (region_w * (half_w as f32 / src_w as f32)) / dst_wf;
            let eff_ry = (region_h * (half_h as f32 / src_h as f32)) / dst_hf;
            DownscalePlan {
                use_two_pass: true,
                taps_x: if eff_rx > 1.5 {
                    eff_rx.ceil().clamp(2.0, 4.0) as u32
                } else {
                    1
                },
                taps_y: if eff_ry > 1.5 {
                    eff_ry.ceil().clamp(2.0, 4.0) as u32
                } else {
                    1
                },
            }
        }
        DownscaleFilterMode::Auto => {
            if max_ratio > 3.0 && can_two_pass {
                let half_w = (src_w / 2).max(1);
                let half_h = (src_h / 2).max(1);
                let eff_rx = (region_w * (half_w as f32 / src_w as f32)) / dst_wf;
                let eff_ry = (region_h * (half_h as f32 / src_h as f32)) / dst_hf;
                DownscalePlan {
                    use_two_pass: true,
                    taps_x: if eff_rx > 1.5 {
                        eff_rx.ceil().clamp(2.0, 4.0) as u32
                    } else {
                        1
                    },
                    taps_y: if eff_ry > 1.5 {
                        eff_ry.ceil().clamp(2.0, 4.0) as u32
                    } else {
                        1
                    },
                }
            } else if max_ratio > 1.5 {
                DownscalePlan {
                    use_two_pass: false,
                    taps_x: if ratio_x > 1.5 {
                        ratio_x.ceil().clamp(2.0, 4.0) as u32
                    } else {
                        1
                    },
                    taps_y: if ratio_y > 1.5 {
                        ratio_y.ceil().clamp(2.0, 4.0) as u32
                    } else {
                        1
                    },
                }
            } else {
                DownscalePlan {
                    use_two_pass: false,
                    taps_x: 1,
                    taps_y: 1,
                }
            }
        }
    }
}

struct GpuTexture2dUavSrv {
    width: u32,
    height: u32,
    _tex: ID3D11Texture2D,
    uav: ID3D11UnorderedAccessView,
    srv: ID3D11ShaderResourceView,
    _vram_lease: Option<BudgetLease>,
}

#[derive(Clone, Debug)]
pub(crate) struct PinnedSourceFrame {
    pub(crate) slot_idx: usize,
    pub(crate) src_gen: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) captured_at: Instant,
    pub(crate) srv: ID3D11ShaderResourceView,
}

struct SourceIngestorState {
    slots: [Option<GpuTexture2dSrv>; 3],
    latest_idx: Option<usize>,
    pacer_pinned_idx: Option<usize>,
    ingesting_idx: Option<usize>,
    free_idx: usize,
    src_gen: u64,
    captured_at: Option<Instant>,
    session_gen: u64,
    width: u32,
    height: u32,
}

/// Anel de ingestão GPU de 3 slots desacoplado entre o callback WGC e o Pacer (N1).
///
/// Garante que o callback WGC (`ingest_wgc_texture`) nunca espera pelo dispatch
/// de shaders nem pelo readback, e nunca sobrescreve o slot atualmente pinado
/// pelo pacer (`pacer_pinned_idx`).
pub(crate) struct GpuSourceIngestor {
    inner: Mutex<SourceIngestorState>,
    budget: Option<Arc<MemoryBudget>>,
}

impl GpuSourceIngestor {
    pub(crate) fn new(session_gen: u64) -> Self {
        Self::new_with_budget(session_gen, None)
    }

    pub(crate) fn new_with_budget(session_gen: u64, budget: Option<Arc<MemoryBudget>>) -> Self {
        Self {
            inner: Mutex::new(SourceIngestorState {
                slots: [None, None, None],
                latest_idx: None,
                pacer_pinned_idx: None,
                ingesting_idx: None,
                free_idx: 0,
                src_gen: 0,
                captured_at: None,
                session_gen,
                width: 0,
                height: 0,
            }),
            budget,
        }
    }

    pub(crate) fn reset(&self, new_session_gen: u64) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        inner.slots = [None, None, None];
        inner.latest_idx = None;
        inner.pacer_pinned_idx = None;
        inner.ingesting_idx = None;
        inner.free_idx = 0;
        inner.src_gen = 0;
        inner.captured_at = None;
        inner.session_gen = new_session_gen;
        inner.width = 0;
        inner.height = 0;
    }

    pub(crate) fn has_source(&self) -> bool {
        self.inner
            .lock()
            .ok()
            .is_some_and(|inner| inner.latest_idx.is_some())
    }

    pub(crate) fn source_size(&self) -> Option<(u32, u32)> {
        let inner = self.inner.lock().ok()?;
        let idx = inner.latest_idx?;
        let slot = inner.slots[idx].as_ref()?;
        Some((slot.width, slot.height))
    }

    pub(crate) fn pin_latest(&self) -> Option<PinnedSourceFrame> {
        let mut inner = self.inner.lock().ok()?;
        let idx = inner.latest_idx?;
        let slot = inner.slots[idx].as_ref()?;
        let pinned = PinnedSourceFrame {
            slot_idx: idx,
            src_gen: inner.src_gen,
            width: slot.width,
            height: slot.height,
            captured_at: inner.captured_at.unwrap_or_else(Instant::now),
            srv: slot.srv.clone(),
        };
        inner.pacer_pinned_idx = Some(idx);
        Some(pinned)
    }

    pub(crate) fn unpin(&self, expected_slot_idx: Option<usize>) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let Some(pinned) = inner.pacer_pinned_idx else {
            return;
        };
        if expected_slot_idx.is_some_and(|exp| exp != pinned) {
            return;
        }
        inner.pacer_pinned_idx = None;
        if Some(pinned) != inner.latest_idx && Some(pinned) != inner.ingesting_idx {
            inner.free_idx = pinned;
        }
    }

    /// Seleciona um slot livre `!= pacer_pinned_idx` e `!= latest_idx`, garante
    /// dimensões e copia a textura WGC em VRAM fora do lock sem bloquear em readback.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ingest_wgc_texture(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
        width: u32,
        height: u32,
        captured_at: Instant,
        session_gen: u64,
    ) -> Result<bool> {
        if width == 0 || height == 0 {
            bail!("dimensão de textura WGC inválida: {width}x{height}");
        }

        let (target_idx, dst_tex) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| anyhow!("mutex do GpuSourceIngestor envenenado"))?;
            if session_gen != 0 && inner.session_gen != 0 && session_gen != inner.session_gen {
                return Ok(false);
            }
            let preferred = inner.free_idx;
            let is_free = |i: usize| {
                Some(i) != inner.pacer_pinned_idx
                    && Some(i) != inner.latest_idx
                    && Some(i) != inner.ingesting_idx
            };
            let target_idx = if preferred < 3 && is_free(preferred) {
                preferred
            } else if let Some(idx) = (0..3).find(|&i| is_free(i)) {
                idx
            } else {
                return Ok(false);
            };

            let needs_recreate = inner.slots[target_idx]
                .as_ref()
                .is_none_or(|t| t.width != width || t.height != height);
            if needs_recreate {
                inner.slots[target_idx] = Some(GpuTexture2dSrv::new_with_budget(
                    device,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    None,
                    self.budget.as_ref(),
                    MemoryPool::Capture,
                )?);
            }
            let dst_tex = inner.slots[target_idx]
                .as_ref()
                .ok_or_else(|| anyhow!("slot de origem GPU ausente"))?
                .tex
                .clone();
            inner.ingesting_idx = Some(target_idx);
            (target_idx, dst_tex)
        };

        // SAFETY: `dst_tex` e `tex` são `BGRA8` com dimensões `width × height`.
        unsafe {
            context.CopyResource(&dst_tex, tex);
        }

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| anyhow!("mutex do GpuSourceIngestor envenenado"))?;
        if inner.ingesting_idx == Some(target_idx) {
            inner.ingesting_idx = None;
        }
        if session_gen != 0 && inner.session_gen != 0 && session_gen != inner.session_gen {
            return Ok(false);
        }

        let prev_latest = inner.latest_idx;
        inner.latest_idx = Some(target_idx);
        inner.src_gen = Frame::next_generation();
        inner.captured_at = Some(captured_at);
        inner.width = width;
        inner.height = height;

        if let Some(prev) = prev_latest
            && Some(prev) != inner.pacer_pinned_idx
            && prev != target_idx
        {
            inner.free_idx = prev;
        } else if let Some(next_free) =
            (0..3).find(|&i| Some(i) != inner.latest_idx && Some(i) != inner.pacer_pinned_idx)
        {
            inner.free_idx = next_free;
        }

        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn upload_src_bgra(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        bgra: &[u8],
        captured_at: Instant,
        session_gen: u64,
    ) -> Result<()> {
        let needed = Frame::frame_bytes(width, height);
        if width == 0 || height == 0 || bgra.len() < needed {
            bail!("buffer BGRA inválido para upload GPU");
        }

        let (target_idx, dst_tex, already_initialized) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| anyhow!("mutex do GpuSourceIngestor envenenado"))?;
            if session_gen != 0 && inner.session_gen != 0 && session_gen != inner.session_gen {
                return Ok(());
            }
            let preferred = inner.free_idx;
            let is_free = |i: usize| {
                Some(i) != inner.pacer_pinned_idx
                    && Some(i) != inner.latest_idx
                    && Some(i) != inner.ingesting_idx
            };
            let target_idx = if preferred < 3 && is_free(preferred) {
                preferred
            } else {
                (0..3)
                    .find(|&i| is_free(i))
                    .ok_or_else(|| anyhow!("sem slot livre no GpuSourceIngestor"))?
            };

            let needs_recreate = inner.slots[target_idx]
                .as_ref()
                .is_none_or(|t| t.width != width || t.height != height);
            if needs_recreate {
                inner.slots[target_idx] = Some(GpuTexture2dSrv::new_with_budget(
                    device,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    Some(&bgra[..needed]),
                    self.budget.as_ref(),
                    MemoryPool::Capture,
                )?);
            }
            let dst_tex = inner.slots[target_idx]
                .as_ref()
                .ok_or_else(|| anyhow!("slot de origem GPU ausente"))?
                .tex
                .clone();
            inner.ingesting_idx = Some(target_idx);
            (target_idx, dst_tex, needs_recreate)
        };

        if !already_initialized {
            // SAFETY: dimensões e formato conferem com `bgra[..needed]`.
            unsafe {
                context.UpdateSubresource(
                    &dst_tex,
                    0,
                    None,
                    bgra.as_ptr().cast::<c_void>(),
                    width * 4,
                    0,
                );
            }
        }

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| anyhow!("mutex do GpuSourceIngestor envenenado"))?;
        if inner.ingesting_idx == Some(target_idx) {
            inner.ingesting_idx = None;
        }
        let prev_latest = inner.latest_idx;
        inner.latest_idx = Some(target_idx);
        inner.src_gen = Frame::next_generation();
        inner.captured_at = Some(captured_at);
        inner.width = width;
        inner.height = height;
        if let Some(prev) = prev_latest
            && Some(prev) != inner.pacer_pinned_idx
            && prev != target_idx
        {
            inner.free_idx = prev;
        } else if let Some(next_free) =
            (0..3).find(|&i| Some(i) != inner.latest_idx && Some(i) != inner.pacer_pinned_idx)
        {
            inner.free_idx = next_free;
        }
        Ok(())
    }

    pub(crate) fn snapshot_src_bgra(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let (width, height, src_tex) = {
            let inner = self.inner.lock().ok()?;
            let idx = inner.latest_idx?;
            let slot = inner.slots[idx].as_ref()?;
            (slot.width, slot.height, slot.tex.clone())
        };
        let staging =
            create_staging_read(device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM).ok()?;
        // SAFETY: dimensões e formato idênticos a `src_tex`.
        unsafe {
            context.CopyResource(&staging, &src_tex);
        }
        let mut out = vec![0u8; Frame::frame_bytes(width, height)];
        let mapped = MappedRead::map(context, &staging).ok()?;
        mapped
            .copy_rows_into(width as usize * 4, height as usize, &mut out)
            .ok()?;
        Some((width, height, out))
    }

    #[cfg(test)]
    fn debug_indices(&self) -> (Option<usize>, Option<usize>, usize) {
        let inner = self.inner.lock().expect("lock");
        (inner.latest_idx, inner.pacer_pinned_idx, inner.free_idx)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HorizontalRenderKey {
    src_gen: u64,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    filter_mode: DownscaleFilterMode,
    cam_gen: u64,
    pip_enabled: bool,
    pip_rect: Option<OverlayRect>,
    pip_radius_bits: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct VerticalRenderKey {
    src_gen: u64,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    filter_mode: DownscaleFilterMode,
    crop_x_bits: u32,
    crop_y_bits: u32,
    crop_w_bits: u32,
    crop_h_bits: u32,
    split_mode: bool,
    screen_y: u32,
    screen_h: u32,
    panel_y: u32,
    panel_h: u32,
    divider_y: u32,
    panel_kind: u32,
    cam_gen: u64,
    img_gen: u64,
    image_fit: VerticalSplitImageFit,
    pip_rect: Option<OverlayRect>,
    pip_radius_bits: u32,
}

pub(crate) const STAGING_RING_LEN: usize = 4;
pub(crate) const NV12_POOL_LEN: usize = 8;
const PREVIEW_RING_LEN: usize = 2;

#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotMetadata {
    pub(crate) slot_idx: usize,
    pub(crate) gen_id: u64,
    #[allow(dead_code)]
    pub(crate) sequence: u64,
    #[allow(dead_code)]
    pub(crate) width: u32,
    #[allow(dead_code)]
    pub(crate) height: u32,
    pub(crate) y_stride: usize,
    pub(crate) uv_stride: usize,
    pub(crate) captured_at: Instant,
    pub(crate) submitted_at: Instant,
}

#[derive(Clone, Debug)]
pub(crate) struct HarvestedNv12Frame {
    pub(crate) gen_id: u64,
    #[allow(dead_code)]
    pub(crate) sequence: u64,
    pub(crate) captured_at: Instant,
    #[allow(dead_code)]
    pub(crate) submitted_at: Instant,
    pub(crate) data: Arc<Vec<u8>>,
}

#[derive(Clone)]
struct Nv12StagingSlot {
    y_staging: ID3D11Texture2D,
    uv_staging: ID3D11Texture2D,
    event_query: Option<ID3D11Query>,
}

struct PendingNv12Slot {
    meta: SlotMetadata,
    slot: Nv12StagingSlot,
}

pub(crate) struct CheckedOutNv12 {
    width: u32,
    height: u32,
    candidates: [Option<PendingNv12Slot>; STAGING_RING_LEN],
    candidate_len: usize,
    buf: Option<Vec<u8>>,
    allocs: u64,
    fallback: Option<HarvestedNv12Frame>,
}

impl CheckedOutNv12 {
    fn harvest(self, context: &ID3D11DeviceContext) -> HarvestedNv12 {
        let width = self.width;
        let height = self.height;
        let mut allocs = self.allocs;
        if self.candidate_len == 0 {
            return HarvestedNv12 {
                width,
                height,
                frame: self.fallback,
                fresh_frame: None,
                freed_slots: [0; STAGING_RING_LEN],
                freed_len: 0,
                still_drawing: [None; STAGING_RING_LEN],
                still_drawing_len: 0,
                unused_buf: self.buf,
                had_still_drawing: false,
                superseded: 0,
                do_not_wait_unsupported: false,
                buffer_allocs: allocs,
                readback_wait_dur: None,
            };
        }

        let y_len = width as usize * height as usize;
        let uv_w = width as usize / 2;
        let uv_h = height as usize / 2;
        let uv_row_bytes = uv_w * 2;
        let total = nv12_frame_bytes(width, height);
        let mut buf = match self.buf {
            Some(mut b) => {
                if b.len() != total {
                    b.resize(total, 0);
                    allocs += 1;
                }
                b
            }
            None => {
                allocs += 1;
                vec![0u8; total]
            }
        };

        // Busca do mais recente pronto para o mais antigo: como o immediate context
        // executa em FIFO, se `idx` já terminou, `0..=idx` também terminaram e
        // evitamos `memcpy` desnecessário de quadros intermediários superados.
        let mut chosen: Option<(usize, SlotMetadata)> = None;
        let mut failed_mask = [false; STAGING_RING_LEN];
        let mut saw_still_drawing = false;
        let mut saw_unsupported = false;

        for idx in (0..self.candidate_len).rev() {
            let Some(cand) = self.candidates[idx].as_ref() else {
                continue;
            };
            let query_ref = cand.slot.event_query.as_ref();
            match (
                MappedRead::try_map_nonblocking(context, &cand.slot.y_staging, query_ref),
                MappedRead::try_map_nonblocking(context, &cand.slot.uv_staging, query_ref),
            ) {
                (Ok(MapOutcome::Ready(mapped_y)), Ok(MapOutcome::Ready(mapped_uv))) => {
                    let ok_y = mapped_y.copy_rows_into(
                        cand.meta.y_stride,
                        height as usize,
                        &mut buf[..y_len],
                    );
                    drop(mapped_y);
                    let ok_uv = mapped_uv.copy_rows_into(
                        cand.meta.uv_stride.min(uv_row_bytes),
                        uv_h,
                        &mut buf[y_len..total],
                    );
                    drop(mapped_uv);
                    match (ok_y, ok_uv) {
                        (Ok(()), Ok(())) => {
                            chosen = Some((idx, cand.meta));
                            break;
                        }
                        (Err(err), _) | (_, Err(err)) => {
                            log::debug!("falha ao copiar plano NV12 mapeado: {err:#}");
                            failed_mask[idx] = true;
                        }
                    }
                }
                (Ok(MapOutcome::Unsupported), _) | (_, Ok(MapOutcome::Unsupported)) => {
                    saw_unsupported = true;
                    failed_mask[idx] = true;
                }
                (Ok(MapOutcome::StillDrawing), _) | (_, Ok(MapOutcome::StillDrawing)) => {
                    saw_still_drawing = true;
                }
                (Err(err), _) | (_, Err(err)) => {
                    log::debug!("erro ao mapear staging NV12 (DO_NOT_WAIT): {err:#}");
                    failed_mask[idx] = true;
                }
            }
        }

        let mut freed_slots = [0usize; STAGING_RING_LEN];
        let mut freed_len = 0usize;
        let mut still_drawing = [None; STAGING_RING_LEN];
        let mut still_drawing_len = 0usize;

        if let Some((ready_idx, meta)) = chosen {
            let mut superseded = 0u64;
            for (i, &failed) in failed_mask.iter().enumerate().take(self.candidate_len) {
                let Some(cand) = self.candidates[i].as_ref() else {
                    continue;
                };
                if i <= ready_idx || failed {
                    if i < ready_idx && !failed {
                        superseded += 1;
                    }
                    freed_slots[freed_len] = cand.meta.slot_idx;
                    freed_len += 1;
                } else {
                    still_drawing[still_drawing_len] = Some(cand.meta);
                    still_drawing_len += 1;
                }
            }
            let readback_wait_dur =
                Some(Instant::now().saturating_duration_since(meta.submitted_at));
            let arc = Arc::new(buf);
            let harvested_frame = HarvestedNv12Frame {
                gen_id: meta.gen_id,
                sequence: meta.sequence,
                captured_at: meta.captured_at,
                submitted_at: meta.submitted_at,
                data: arc,
            };
            HarvestedNv12 {
                width,
                height,
                frame: Some(harvested_frame.clone()),
                fresh_frame: Some(harvested_frame),
                freed_slots,
                freed_len,
                still_drawing,
                still_drawing_len,
                unused_buf: None,
                had_still_drawing: saw_still_drawing,
                superseded,
                do_not_wait_unsupported: saw_unsupported,
                buffer_allocs: allocs,
                readback_wait_dur,
            }
        } else {
            for (i, &failed) in failed_mask.iter().enumerate().take(self.candidate_len) {
                let Some(cand) = self.candidates[i].as_ref() else {
                    continue;
                };
                if failed {
                    freed_slots[freed_len] = cand.meta.slot_idx;
                    freed_len += 1;
                } else {
                    still_drawing[still_drawing_len] = Some(cand.meta);
                    still_drawing_len += 1;
                }
            }
            HarvestedNv12 {
                width,
                height,
                frame: self.fallback,
                fresh_frame: None,
                freed_slots,
                freed_len,
                still_drawing,
                still_drawing_len,
                unused_buf: Some(buf),
                had_still_drawing: saw_still_drawing,
                superseded: 0,
                do_not_wait_unsupported: saw_unsupported,
                buffer_allocs: allocs,
                readback_wait_dur: None,
            }
        }
    }
}

pub(crate) struct HarvestedNv12 {
    width: u32,
    height: u32,
    pub(crate) frame: Option<HarvestedNv12Frame>,
    fresh_frame: Option<HarvestedNv12Frame>,
    freed_slots: [usize; STAGING_RING_LEN],
    freed_len: usize,
    still_drawing: [Option<SlotMetadata>; STAGING_RING_LEN],
    still_drawing_len: usize,
    unused_buf: Option<Vec<u8>>,
    had_still_drawing: bool,
    superseded: u64,
    do_not_wait_unsupported: bool,
    buffer_allocs: u64,
    readback_wait_dur: Option<Duration>,
}

struct Nv12OutputTarget {
    width: u32,
    height: u32,
    y_tex: ID3D11Texture2D,
    y_uav: ID3D11UnorderedAccessView,
    y_srv: ID3D11ShaderResourceView,
    uv_tex: ID3D11Texture2D,
    uv_uav: ID3D11UnorderedAccessView,
    uv_srv: ID3D11ShaderResourceView,
    staging_ring: [Nv12StagingSlot; STAGING_RING_LEN],
    free_slots: VecDeque<usize>,
    pending_slots: VecDeque<SlotMetadata>,
    free_vecs: Vec<Vec<u8>>,
    in_flight: Vec<Arc<Vec<u8>>>,
    last_frame: Option<HarvestedNv12Frame>,
    next_sequence: u64,
    _compositor_vram_lease: Option<BudgetLease>,
    _staging_vram_lease: Option<BudgetLease>,
    nv12_ram_lease: Option<BudgetLease>,
}

impl Nv12OutputTarget {
    fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        budget: Option<&Arc<MemoryBudget>>,
    ) -> Result<Self> {
        let uv_w = width / 2;
        let uv_h = height / 2;
        let (y_tex, y_uav, y_srv) =
            create_uav_srv_pair(device, width, height, DXGI_FORMAT_R8_UNORM)?;
        let (uv_tex, uv_uav, uv_srv) =
            create_uav_srv_pair(device, uv_w, uv_h, DXGI_FORMAT_R8G8_UNORM)?;
        let make_slot = || -> Result<Nv12StagingSlot> {
            Ok(Nv12StagingSlot {
                y_staging: create_staging_read(device, width, height, DXGI_FORMAT_R8_UNORM)?,
                uv_staging: create_staging_read(device, uv_w, uv_h, DXGI_FORMAT_R8G8_UNORM)?,
                event_query: create_event_query(device).ok(),
            })
        };
        let staging_ring = [make_slot()?, make_slot()?, make_slot()?, make_slot()?];
        let mut free_slots = VecDeque::with_capacity(STAGING_RING_LEN);
        for idx in 0..STAGING_RING_LEN {
            free_slots.push_back(idx);
        }
        let total = nv12_frame_bytes(width, height);
        let mut free_vecs = Vec::with_capacity(NV12_POOL_LEN);
        for _ in 0..NV12_POOL_LEN {
            free_vecs.push(vec![0u8; total]);
        }
        let plane_bytes = total as u64;
        let _compositor_vram_lease =
            budget.map(|b| b.reserve(MemoryKind::GpuVram, MemoryPool::Compositor, plane_bytes));
        let _staging_vram_lease = budget.map(|b| {
            b.reserve(
                MemoryKind::GpuVram,
                MemoryPool::Staging,
                plane_bytes.saturating_mul(STAGING_RING_LEN as u64),
            )
        });
        let nv12_ram_lease = budget.map(|b| {
            b.reserve(
                MemoryKind::CpuRam,
                MemoryPool::Nv12Pool,
                plane_bytes.saturating_mul(NV12_POOL_LEN as u64),
            )
        });
        Ok(Self {
            width,
            height,
            y_tex,
            y_uav,
            y_srv,
            uv_tex,
            uv_uav,
            uv_srv,
            staging_ring,
            free_slots,
            pending_slots: VecDeque::with_capacity(STAGING_RING_LEN),
            free_vecs,
            in_flight: Vec::with_capacity(NV12_POOL_LEN),
            last_frame: None,
            next_sequence: 1,
            _compositor_vram_lease,
            _staging_vram_lease,
            nv12_ram_lease,
        })
    }

    fn sync_ram_lease(&mut self) {
        if let Some(lease) = self.nv12_ram_lease.as_mut() {
            let count = (self.free_vecs.len() + self.in_flight.len()) as u64;
            let bytes = (nv12_frame_bytes(self.width, self.height) as u64).saturating_mul(count);
            lease.resize(bytes);
        }
    }

    fn reclaim_in_flight(&mut self) {
        let total = nv12_frame_bytes(self.width, self.height);
        let mut idx = 0;
        while idx < self.in_flight.len() {
            if Arc::strong_count(&self.in_flight[idx]) == 1 {
                let arc = self.in_flight.swap_remove(idx);
                if let Ok(mut vec) = Arc::try_unwrap(arc)
                    && (vec.len() == total || vec.capacity() >= total)
                {
                    vec.resize(total, 0);
                    self.free_vecs.push(vec);
                }
            } else {
                idx += 1;
            }
        }
    }

    fn take_nv12_buf(&mut self) -> (Vec<u8>, u64) {
        let total = nv12_frame_bytes(self.width, self.height);
        if self.free_vecs.is_empty() {
            self.reclaim_in_flight();
        }
        if let Some(mut vec) = self.free_vecs.pop() {
            if vec.len() != total {
                vec.resize(total, 0);
                return (vec, 1);
            }
            return (vec, 0);
        }
        if let Some(lease) = self.nv12_ram_lease.as_mut() {
            let next = lease.bytes().saturating_add(total as u64);
            lease.resize(next);
        }
        (vec![0u8; total], 1)
    }

    fn checkout_pending(&mut self) -> ([Option<PendingNv12Slot>; STAGING_RING_LEN], usize) {
        let mut out: [Option<PendingNv12Slot>; STAGING_RING_LEN] = [None, None, None, None];
        let mut len = 0usize;
        while let Some(meta) = self.pending_slots.pop_front() {
            if len < STAGING_RING_LEN {
                out[len] = Some(PendingNv12Slot {
                    meta,
                    slot: self.staging_ring[meta.slot_idx].clone(),
                });
                len += 1;
            }
        }
        (out, len)
    }

    fn enqueue_copy_to_slot(
        &mut self,
        context: &ID3D11DeviceContext,
        captured_at: Instant,
    ) -> Option<(SlotMetadata, Duration)> {
        let slot_idx = self.free_slots.pop_front()?;
        let slot = &self.staging_ring[slot_idx];
        let copy_t0 = Instant::now();
        // SAFETY: texturas compatíveis em formato e dimensão.
        unsafe {
            context.CopyResource(&slot.y_staging, &self.y_tex);
            context.CopyResource(&slot.uv_staging, &self.uv_tex);
            if let Some(ref query) = slot.event_query {
                context.End(query);
            }
        }
        let copy_dur = copy_t0.elapsed();
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        let gen_id = Frame::next_generation();
        let meta = SlotMetadata {
            slot_idx,
            gen_id,
            sequence,
            width: self.width,
            height: self.height,
            y_stride: self.width as usize,
            uv_stride: (self.width as usize / 2) * 2,
            captured_at,
            submitted_at: Instant::now(),
        };
        Some((meta, copy_dur))
    }

    fn commit_harvest(&mut self, harvested: HarvestedNv12) {
        if self.width != harvested.width || self.height != harvested.height {
            return;
        }
        for slot_idx in &harvested.freed_slots[..harvested.freed_len] {
            self.free_slots.push_back(*slot_idx);
        }
        for meta in harvested.still_drawing[..harvested.still_drawing_len]
            .iter()
            .rev()
            .flatten()
        {
            self.pending_slots.push_front(*meta);
        }
        if let Some(buf) = harvested.unused_buf {
            self.free_vecs.push(buf);
        }
        if let Some(frame) = harvested.fresh_frame {
            self.in_flight.push(frame.data.clone());
            self.last_frame = Some(frame);
        }
        self.reclaim_in_flight();
        self.sync_ram_lease();
    }

    fn occupied_slots(&self) -> usize {
        STAGING_RING_LEN.saturating_sub(self.free_slots.len())
    }

    #[cfg(test)]
    fn readback_nv12_sync(&mut self, context: &ID3D11DeviceContext) -> Result<(u64, Arc<Vec<u8>>)> {
        let Some((meta, _)) = self.enqueue_copy_to_slot(context, Instant::now()) else {
            bail!("anel de staging NV12 sem slots livres para readback síncrono");
        };
        let slot = self.staging_ring[meta.slot_idx].clone();
        let y_len = self.width as usize * self.height as usize;
        let uv_h = self.height as usize / 2;
        let uv_row_bytes = (self.width as usize / 2) * 2;
        let total = nv12_frame_bytes(self.width, self.height);
        let (mut buf, _) = self.take_nv12_buf();
        let copy_res = (|| -> Result<()> {
            let mapped_y = MappedRead::map(context, &slot.y_staging)?;
            mapped_y.copy_rows_into(meta.y_stride, self.height as usize, &mut buf[..y_len])?;
            drop(mapped_y);
            let mapped_uv = MappedRead::map(context, &slot.uv_staging)?;
            mapped_uv.copy_rows_into(uv_row_bytes, uv_h, &mut buf[y_len..total])?;
            Ok(())
        })();
        self.free_slots.push_back(meta.slot_idx);
        copy_res?;
        let arc = Arc::new(buf);
        self.in_flight.push(arc.clone());
        let frame = HarvestedNv12Frame {
            gen_id: meta.gen_id,
            sequence: meta.sequence,
            captured_at: meta.captured_at,
            submitted_at: meta.submitted_at,
            data: arc.clone(),
        };
        self.last_frame = Some(frame);
        self.reclaim_in_flight();
        Ok((meta.gen_id, arc))
    }
}

pub(crate) struct CheckedOutPreview {
    width: u32,
    height: u32,
    candidates: [Option<(usize, PreviewStagingSlot)>; PREVIEW_RING_LEN],
    candidate_len: usize,
    buf: Option<Vec<u8>>,
}

#[derive(Clone)]
struct PreviewStagingSlot {
    tex: ID3D11Texture2D,
    event_query: Option<ID3D11Query>,
}

pub(crate) struct HarvestedPreview {
    width: u32,
    height: u32,
    pub(crate) rgba: Option<(u32, u32, Vec<u8>)>,
    freed_slots: [usize; PREVIEW_RING_LEN],
    freed_len: usize,
    still_drawing: [usize; PREVIEW_RING_LEN],
    still_drawing_len: usize,
    unused_buf: Option<Vec<u8>>,
}

impl CheckedOutPreview {
    fn harvest(self, context: &ID3D11DeviceContext) -> HarvestedPreview {
        let width = self.width;
        let height = self.height;
        if self.candidate_len == 0 {
            return HarvestedPreview {
                width,
                height,
                rgba: None,
                freed_slots: [0; PREVIEW_RING_LEN],
                freed_len: 0,
                still_drawing: [0; PREVIEW_RING_LEN],
                still_drawing_len: 0,
                unused_buf: self.buf,
            };
        }

        let total = width as usize * height as usize * 4;
        let mut buf = self.buf.unwrap_or_else(|| vec![0u8; total]);
        buf.resize(total, 0);

        let mut chosen_idx: Option<usize> = None;
        let mut failed_mask = [false; PREVIEW_RING_LEN];
        for idx in (0..self.candidate_len).rev() {
            let Some((_, ref slot)) = self.candidates[idx] else {
                continue;
            };
            match MappedRead::try_map_nonblocking(context, &slot.tex, slot.event_query.as_ref()) {
                Ok(MapOutcome::Ready(mapped)) => {
                    let ok = mapped.copy_rows_into(width as usize * 4, height as usize, &mut buf);
                    drop(mapped);
                    match ok {
                        Ok(()) => {
                            chosen_idx = Some(idx);
                            break;
                        }
                        Err(err) => {
                            log::debug!("erro ao copiar preview RGBA mapeado: {err:#}");
                            failed_mask[idx] = true;
                        }
                    }
                }
                Ok(MapOutcome::StillDrawing) => {}
                Ok(MapOutcome::Unsupported) => {
                    failed_mask[idx] = true;
                }
                Err(err) => {
                    log::debug!("erro ao mapear preview staging (DO_NOT_WAIT): {err:#}");
                    failed_mask[idx] = true;
                }
            }
        }

        let mut freed_slots = [0usize; PREVIEW_RING_LEN];
        let mut freed_len = 0usize;
        let mut still_drawing = [0usize; PREVIEW_RING_LEN];
        let mut still_drawing_len = 0usize;

        if let Some(ready_idx) = chosen_idx {
            for (i, &failed) in failed_mask.iter().enumerate().take(self.candidate_len) {
                let Some((slot_idx, _)) = self.candidates[i] else {
                    continue;
                };
                if i <= ready_idx || failed {
                    freed_slots[freed_len] = slot_idx;
                    freed_len += 1;
                } else {
                    still_drawing[still_drawing_len] = slot_idx;
                    still_drawing_len += 1;
                }
            }
            HarvestedPreview {
                width,
                height,
                rgba: Some((width, height, buf)),
                freed_slots,
                freed_len,
                still_drawing,
                still_drawing_len,
                unused_buf: None,
            }
        } else {
            for (i, &failed) in failed_mask.iter().enumerate().take(self.candidate_len) {
                let Some((slot_idx, _)) = self.candidates[i] else {
                    continue;
                };
                if failed {
                    freed_slots[freed_len] = slot_idx;
                    freed_len += 1;
                } else {
                    still_drawing[still_drawing_len] = slot_idx;
                    still_drawing_len += 1;
                }
            }
            HarvestedPreview {
                width,
                height,
                rgba: None,
                freed_slots,
                freed_len,
                still_drawing,
                still_drawing_len,
                unused_buf: Some(buf),
            }
        }
    }
}

struct PreviewTarget {
    width: u32,
    height: u32,
    rgba_tex: ID3D11Texture2D,
    rgba_uav: ID3D11UnorderedAccessView,
    staging_ring: [PreviewStagingSlot; PREVIEW_RING_LEN],
    free_slots: VecDeque<usize>,
    pending_slots: VecDeque<usize>,
    #[cfg(test)]
    rgba_scratch: Vec<u8>,
    async_buf: Option<Vec<u8>>,
    _vram_lease: Option<BudgetLease>,
    _ram_lease: Option<BudgetLease>,
}

impl PreviewTarget {
    fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        budget: Option<&Arc<MemoryBudget>>,
    ) -> Result<Self> {
        let gpu_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut rgba_tex = None;
        // SAFETY: descritor válido para textura RGBA UAV.
        unsafe {
            device
                .CreateTexture2D(&gpu_desc, None, Some(&mut rgba_tex))
                .context("CreateTexture2D (preview UAV)")?;
        }
        let rgba_tex = rgba_tex.ok_or_else(|| anyhow!("textura preview UAV vazia"))?;
        let mut rgba_uav = None;
        // SAFETY: `rgba_tex` possui `D3D11_BIND_UNORDERED_ACCESS`.
        unsafe {
            device
                .CreateUnorderedAccessView(&rgba_tex, None, Some(&mut rgba_uav))
                .context("CreateUnorderedAccessView (preview)")?;
        }
        let rgba_uav = rgba_uav.ok_or_else(|| anyhow!("UAV preview vazia"))?;
        let make_slot = || -> Result<PreviewStagingSlot> {
            Ok(PreviewStagingSlot {
                tex: create_staging_read(device, width, height, DXGI_FORMAT_R8G8B8A8_UNORM)?,
                event_query: create_event_query(device).ok(),
            })
        };
        let staging_ring = [make_slot()?, make_slot()?];
        let mut free_slots = VecDeque::with_capacity(PREVIEW_RING_LEN);
        for idx in 0..PREVIEW_RING_LEN {
            free_slots.push_back(idx);
        }
        let byte_len = width as usize * height as usize * 4;
        let _vram_lease = budget.map(|b| {
            b.reserve(
                MemoryKind::GpuVram,
                MemoryPool::Preview,
                (byte_len as u64).saturating_mul((PREVIEW_RING_LEN + 1) as u64),
            )
        });
        let _ram_lease =
            budget.map(|b| b.reserve(MemoryKind::CpuRam, MemoryPool::Preview, byte_len as u64));
        Ok(Self {
            width,
            height,
            rgba_tex,
            rgba_uav,
            staging_ring,
            free_slots,
            pending_slots: VecDeque::with_capacity(PREVIEW_RING_LEN),
            #[cfg(test)]
            rgba_scratch: vec![0u8; byte_len],
            async_buf: Some(vec![0u8; byte_len]),
            _vram_lease,
            _ram_lease,
        })
    }

    fn checkout_pending(
        &mut self,
    ) -> (
        [Option<(usize, PreviewStagingSlot)>; PREVIEW_RING_LEN],
        usize,
    ) {
        let mut out: [Option<(usize, PreviewStagingSlot)>; PREVIEW_RING_LEN] = [None, None];
        let mut len = 0usize;
        while let Some(slot_idx) = self.pending_slots.pop_front() {
            if len < PREVIEW_RING_LEN {
                out[len] = Some((slot_idx, self.staging_ring[slot_idx].clone()));
                len += 1;
            }
        }
        (out, len)
    }

    fn recycle_buf(&mut self, mut buf: Vec<u8>) {
        let byte_len = self.width as usize * self.height as usize * 4;
        buf.resize(byte_len, 0);
        self.async_buf = Some(buf);
    }

    fn commit_harvest(&mut self, harvested: HarvestedPreview) {
        if self.width != harvested.width || self.height != harvested.height {
            return;
        }
        for slot_idx in &harvested.freed_slots[..harvested.freed_len] {
            self.free_slots.push_back(*slot_idx);
        }
        for &slot_idx in harvested.still_drawing[..harvested.still_drawing_len]
            .iter()
            .rev()
        {
            self.pending_slots.push_front(slot_idx);
        }
        if let Some(buf) = harvested.unused_buf {
            self.async_buf = Some(buf);
        }
    }
}

fn create_staging_read(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: descritor válido para staging de leitura em CPU.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .context("CreateTexture2D (staging)")?;
    }
    tex.ok_or_else(|| anyhow!("staging texture retornou None"))
}

fn create_uav_srv_pair(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<(
    ID3D11Texture2D,
    ID3D11UnorderedAccessView,
    ID3D11ShaderResourceView,
)> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: descritor válido para textura UAV+SRV.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .context("CreateTexture2D (NV12 plane)")?;
    }
    let tex = tex.ok_or_else(|| anyhow!("textura de plano NV12 retornou None"))?;

    let mut uav = None;
    // SAFETY: `tex` possui `D3D11_BIND_UNORDERED_ACCESS`.
    unsafe {
        device
            .CreateUnorderedAccessView(&tex, None, Some(&mut uav))
            .context("CreateUnorderedAccessView (NV12 plane)")?;
    }
    let uav = uav.ok_or_else(|| anyhow!("UAV de plano NV12 retornou None"))?;

    let mut srv = None;
    // SAFETY: `tex` possui `D3D11_BIND_SHADER_RESOURCE`.
    unsafe {
        device
            .CreateShaderResourceView(&tex, None, Some(&mut srv))
            .context("CreateShaderResourceView (NV12 plane)")?;
    }
    let srv = srv.ok_or_else(|| anyhow!("SRV de plano NV12 retornou None"))?;

    Ok((tex, uav, srv))
}

fn create_uav_srv_only(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    budget: Option<&Arc<MemoryBudget>>,
) -> Result<GpuTexture2dUavSrv> {
    let (tex, uav, srv) = create_uav_srv_pair(device, width, height, format)?;
    let vram_bytes = texture_bytes_estimate(width, height, format);
    let _vram_lease =
        budget.map(|b| b.reserve(MemoryKind::GpuVram, MemoryPool::Compositor, vram_bytes));
    Ok(GpuTexture2dUavSrv {
        width,
        height,
        _tex: tex,
        uav,
        srv,
        _vram_lease,
    })
}

fn create_constant_buffer<T>(device: &ID3D11Device) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<T>() as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buf = None;
    // SAFETY: `ByteWidth` é validado por assert de alinhamento a 16 bytes.
    unsafe {
        device
            .CreateBuffer(&desc, None, Some(&mut buf))
            .context("CreateBuffer (constant buffer)")?;
    }
    buf.ok_or_else(|| anyhow!("constant buffer retornou None"))
}

fn update_constant_buffer<T>(context: &ID3D11DeviceContext, buf: &ID3D11Buffer, value: &T) {
    // SAFETY: `value` tem exatamente `size_of::<T>()` bytes, igual a `ByteWidth` do buffer.
    unsafe {
        context.UpdateSubresource(buf, 0, None, (value as *const T).cast::<c_void>(), 0, 0);
    }
}

fn unbind_cs_views(context: &ID3D11DeviceContext) {
    let null_srvs: [Option<ID3D11ShaderResourceView>; 3] = [None, None, None];
    let null_uavs: [Option<ID3D11UnorderedAccessView>; 2] = [None, None];
    // SAFETY: desvincular SRVs e UAVs evita hazards SRV/UAV entre passes D3D11.
    unsafe {
        context.CSSetShaderResources(0, Some(&null_srvs));
        context.CSSetUnorderedAccessViews(0, 2, Some(null_uavs.as_ptr()), None);
    }
}

/// Especificação de saída vertical entregue ao shader GPU a cada quadro.
pub(crate) struct GpuVerticalSpec<'a> {
    pub(crate) crop: CropRectF,
    pub(crate) settings: &'a VerticalSettings,
    pub(crate) overlay: &'a CameraOverlay,
    pub(crate) camera: Option<&'a CameraFrame>,
    pub(crate) split_image: Option<(u64, &'a StaticImage)>,
}

/// Qual plano NV12 deve ser lido para gerar a pré-visualização RGBA.
#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Construído em `#[cfg(test)]`; em produção o preview usa NV12->RAM (N4).
pub(crate) enum PreviewBranch {
    Horizontal,
    Vertical,
}

/// Especificação completa de um tick assíncrono do compositor GPU (submissão sob
/// lock curto → `harvest` fora do lock → `commit` sob lock curto).
pub(crate) struct GpuAsyncTickSpec<'a> {
    pub(crate) horizontal: Option<(u32, u32)>,
    pub(crate) vertical: Option<(u32, u32, GpuVerticalSpec<'a>)>,
    pub(crate) overlay: &'a CameraOverlay,
    pub(crate) camera: Option<&'a CameraFrame>,
    pub(crate) dispatch_preview: Option<(PreviewBranch, u32, u32)>,
    pub(crate) harvest_preview: bool,
}

/// Trabalho pendente destacado do compositor para leitura (`Map` + `memcpy`)
/// fora do `Mutex` compartilhado com o callback WGC.
pub(crate) struct GpuAsyncSubmission {
    context: ID3D11DeviceContext,
    horizontal: Option<CheckedOutNv12>,
    vertical: Option<CheckedOutNv12>,
    preview: Option<CheckedOutPreview>,
    h_overflowed: bool,
    v_overflowed: bool,
    gpu_compose_h_dur: Option<Duration>,
    gpu_compose_v_dur: Option<Duration>,
    staging_copy_h_dur: Option<Duration>,
    staging_copy_v_dur: Option<Duration>,
}

impl GpuAsyncSubmission {
    /// Executa `Map(DO_NOT_WAIT)` e cópia para `Vec<u8>` fora do lock da sessão.
    pub(crate) fn harvest(self) -> GpuAsyncHarvest {
        let horizontal = self.horizontal.map(|c| c.harvest(&self.context));
        let vertical = self.vertical.map(|c| c.harvest(&self.context));
        let preview = self.preview.map(|c| c.harvest(&self.context));
        GpuAsyncHarvest {
            horizontal,
            vertical,
            preview,
            h_overflowed: self.h_overflowed,
            v_overflowed: self.v_overflowed,
            gpu_compose_h_dur: self.gpu_compose_h_dur,
            gpu_compose_v_dur: self.gpu_compose_v_dur,
            staging_copy_h_dur: self.staging_copy_h_dur,
            staging_copy_v_dur: self.staging_copy_v_dur,
        }
    }
}

/// Resultado coletado fora do lock pronto para devolução dos slots ao anel.
pub(crate) struct GpuAsyncHarvest {
    horizontal: Option<HarvestedNv12>,
    vertical: Option<HarvestedNv12>,
    preview: Option<HarvestedPreview>,
    h_overflowed: bool,
    v_overflowed: bool,
    gpu_compose_h_dur: Option<Duration>,
    gpu_compose_v_dur: Option<Duration>,
    staging_copy_h_dur: Option<Duration>,
    staging_copy_v_dur: Option<Duration>,
}

/// Resultado final de um tick assíncrono após `commit_async_tick`.
pub(crate) struct GpuAsyncTickOutput {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) horizontal: Option<(u64, Arc<Vec<u8>>)>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) vertical: Option<(u64, Arc<Vec<u8>>)>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) preview: Option<(u32, u32, Vec<u8>)>,
    pub(crate) h_frame: Option<HarvestedNv12Frame>,
    pub(crate) h_fresh_frame: Option<HarvestedNv12Frame>,
    pub(crate) v_frame: Option<HarvestedNv12Frame>,
    pub(crate) v_fresh_frame: Option<HarvestedNv12Frame>,
    pub(crate) h_still_drawing: bool,
    pub(crate) v_still_drawing: bool,
    pub(crate) h_pending_count: usize,
    pub(crate) v_pending_count: usize,
    pub(crate) h_occupied: usize,
    pub(crate) v_occupied: usize,
    pub(crate) h_overflowed: bool,
    pub(crate) v_overflowed: bool,
    pub(crate) h_superseded: u64,
    pub(crate) v_superseded: u64,
    pub(crate) do_not_wait_unsupported: bool,
    pub(crate) buffer_allocs: u64,
    pub(crate) gpu_compose_h_dur: Option<Duration>,
    pub(crate) gpu_compose_v_dur: Option<Duration>,
    pub(crate) staging_copy_h_dur: Option<Duration>,
    pub(crate) staging_copy_v_dur: Option<Duration>,
    pub(crate) readback_wait_h_dur: Option<Duration>,
    pub(crate) readback_wait_v_dur: Option<Duration>,
}

/// Resultado da drenagem de quadros pendentes no encerramento da sessão (N1).
pub(crate) struct GpuDrainResult {
    pub(crate) h_frames: Vec<HarvestedNv12Frame>,
    pub(crate) v_frames: Vec<HarvestedNv12Frame>,
    pub(crate) undrained_h: usize,
    pub(crate) undrained_v: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DispatchOutcome {
    Dispatched,
    Unchanged,
    Overflowed,
}

/// Compositor D3D11 persistente ligado ao device/context da sessão WGC.
pub(crate) struct D3D11GpuCompositor {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    cs_downscale_2x: ID3D11ComputeShader,
    cs_horizontal: ID3D11ComputeShader,
    cs_vertical: ID3D11ComputeShader,
    cs_preview: ID3D11ComputeShader,
    linear_sampler: ID3D11SamplerState,
    cb_downscale_2x: ID3D11Buffer,
    cb_horizontal: ID3D11Buffer,
    cb_vertical: ID3D11Buffer,
    cb_preview: ID3D11Buffer,
    dummy_tex: GpuTexture2dSrv,
    source_ingestor: Arc<GpuSourceIngestor>,
    memory_budget: Option<Arc<MemoryBudget>>,
    downscale_2x_cache: Option<(u64, GpuTexture2dUavSrv)>,
    filter_mode: DownscaleFilterMode,
    cam_tex: Option<(u64, GpuTexture2dSrv)>,
    img_tex: Option<(u64, GpuTexture2dSrv)>,
    h_target: Option<Nv12OutputTarget>,
    h_last_key: Option<HorizontalRenderKey>,
    v_target: Option<Nv12OutputTarget>,
    v_last_key: Option<VerticalRenderKey>,
    preview_target: Option<PreviewTarget>,
}

impl D3D11GpuCompositor {
    pub(crate) fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self> {
        Self::new_with_ingestor_and_budget(
            device,
            context,
            Arc::new(GpuSourceIngestor::new(1)),
            None,
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new_with_ingestor(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        source_ingestor: Arc<GpuSourceIngestor>,
    ) -> Result<Self> {
        Self::new_with_ingestor_and_budget(device, context, source_ingestor, None)
    }

    pub(crate) fn new_with_ingestor_and_budget(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        source_ingestor: Arc<GpuSourceIngestor>,
        memory_budget: Option<Arc<MemoryBudget>>,
    ) -> Result<Self> {
        let bytecode = compiled_shaders().map_err(|msg| anyhow!("{msg}"))?;

        let mt = context
            .cast::<ID3D11Multithread>()
            .or_else(|_| device.cast::<ID3D11Multithread>())
            .context("ID3D11Multithread indisponível no device/context D3D11")?;
        // SAFETY: habilita proteção multithread nativa no immediate context
        // compartilhado entre callback WGC (`CopyResource`) e thread pacer (`Map`/`Unmap`).
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }

        probe_do_not_wait_support(&device, &context)?;

        let mut cs_downscale_2x = None;
        let mut cs_horizontal = None;
        let mut cs_vertical = None;
        let mut cs_preview = None;
        // SAFETY: bytecodes DXBC foram validados por `D3DCompile`.
        unsafe {
            device
                .CreateComputeShader(&bytecode.downscale_2x, None, Some(&mut cs_downscale_2x))
                .context("CreateComputeShader (downscale_2x)")?;
            device
                .CreateComputeShader(&bytecode.horizontal, None, Some(&mut cs_horizontal))
                .context("CreateComputeShader (horizontal)")?;
            device
                .CreateComputeShader(&bytecode.vertical, None, Some(&mut cs_vertical))
                .context("CreateComputeShader (vertical)")?;
            device
                .CreateComputeShader(&bytecode.preview, None, Some(&mut cs_preview))
                .context("CreateComputeShader (preview)")?;
        }
        let cs_downscale_2x = cs_downscale_2x.ok_or_else(|| anyhow!("shader downscale_2x nulo"))?;
        let cs_horizontal = cs_horizontal.ok_or_else(|| anyhow!("shader horizontal nulo"))?;
        let cs_vertical = cs_vertical.ok_or_else(|| anyhow!("shader vertical nulo"))?;
        let cs_preview = cs_preview.ok_or_else(|| anyhow!("shader preview nulo"))?;

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut linear_sampler = None;
        // SAFETY: descritor de sampler bilinear clamp válido.
        unsafe {
            device
                .CreateSamplerState(&sampler_desc, Some(&mut linear_sampler))
                .context("CreateSamplerState")?;
        }
        let linear_sampler = linear_sampler.ok_or_else(|| anyhow!("sampler retornou None"))?;

        let cb_downscale_2x = create_constant_buffer::<Downscale2xParams>(&device)?;
        let cb_horizontal = create_constant_buffer::<HorizontalParams>(&device)?;
        let cb_vertical = create_constant_buffer::<VerticalParams>(&device)?;
        let cb_preview = create_constant_buffer::<PreviewParams>(&device)?;
        let dummy_tex = GpuTexture2dSrv::new(
            &device,
            1,
            1,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            Some(&[0, 0, 0, 0]),
        )?;

        Ok(Self {
            device,
            context,
            cs_downscale_2x,
            cs_horizontal,
            cs_vertical,
            cs_preview,
            linear_sampler,
            cb_downscale_2x,
            cb_horizontal,
            cb_vertical,
            cb_preview,
            dummy_tex,
            source_ingestor,
            memory_budget,
            downscale_2x_cache: None,
            filter_mode: DownscaleFilterMode::from_env(),
            cam_tex: None,
            img_tex: None,
            h_target: None,
            h_last_key: None,
            v_target: None,
            v_last_key: None,
            preview_target: None,
        })
    }

    #[allow(dead_code)] // Consumido por windows.rs no M5.
    pub(crate) fn source_ingestor(&self) -> &Arc<GpuSourceIngestor> {
        &self.source_ingestor
    }

    #[allow(dead_code)] // Consumido por windows.rs / testes no M5+.
    pub(crate) fn set_downscale_filter(&mut self, mode: DownscaleFilterMode) {
        if self.filter_mode != mode {
            self.filter_mode = mode;
            self.h_last_key = None;
            self.v_last_key = None;
        }
    }

    #[allow(dead_code)] // Consumido por windows.rs / testes no M5+.
    pub(crate) fn downscale_filter(&self) -> DownscaleFilterMode {
        self.filter_mode
    }

    pub(crate) fn source_size(&self) -> Option<(u32, u32)> {
        self.source_ingestor.source_size()
    }

    /// Envia um frame BGRA em RAM para a textura de origem (usado em testes ou
    /// retomada rara a partir de cache de janela minimizada).
    #[allow(dead_code)]
    pub(crate) fn upload_src_bgra(&mut self, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
        self.source_ingestor.upload_src_bgra(
            &self.device,
            &self.context,
            width,
            height,
            bgra,
            Instant::now(),
            0,
        )
    }

    /// Extrai um snapshot BGRA da textura residente (somente em transição rara
    /// de minimização/encerramento de janela para o `WINDOW_FRAME_CACHE`).
    pub(crate) fn snapshot_src_bgra(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.source_ingestor
            .snapshot_src_bgra(&self.device, &self.context)
    }

    fn ensure_downscale_2x_srv(
        &mut self,
        pinned: &PinnedSourceFrame,
    ) -> Result<(u32, u32, ID3D11ShaderResourceView)> {
        let half_w = (pinned.width / 2).max(1);
        let half_h = (pinned.height / 2).max(1);
        if let Some((cached_gen, cached_tex)) = &self.downscale_2x_cache
            && *cached_gen == pinned.src_gen
            && cached_tex.width == half_w
            && cached_tex.height == half_h
        {
            return Ok((half_w, half_h, cached_tex.srv.clone()));
        }

        let needs_recreate = self
            .downscale_2x_cache
            .as_ref()
            .is_none_or(|(_, t)| t.width != half_w || t.height != half_h);
        let half_tex = if needs_recreate {
            create_uav_srv_only(
                &self.device,
                half_w,
                half_h,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                self.memory_budget.as_ref(),
            )?
        } else {
            let (_, existing) = self
                .downscale_2x_cache
                .take()
                .ok_or_else(|| anyhow!("cache downscale 2x ausente"))?;
            existing
        };

        let params = Downscale2xParams {
            src_w: pinned.width,
            src_h: pinned.height,
            dst_w: half_w,
            dst_h: half_h,
        };
        update_constant_buffer(&self.context, &self.cb_downscale_2x, &params);

        let srvs = [Some(pinned.srv.clone()), None, None];
        let uavs = [Some(half_tex.uav.clone()), None];
        let cbs = [Some(self.cb_downscale_2x.clone())];
        let samplers = [Some(self.linear_sampler.clone())];
        let gx = half_w.div_ceil(8);
        let gy = half_h.div_ceil(8);

        // SAFETY: shader, SRV de origem pinado, UAV half-res, cbuffer e sampler válidos.
        unsafe {
            self.context.CSSetShader(&self.cs_downscale_2x, None);
            self.context.CSSetConstantBuffers(0, Some(&cbs));
            self.context.CSSetSamplers(0, Some(&samplers));
            self.context.CSSetShaderResources(0, Some(&srvs));
            self.context
                .CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);
            self.context.Dispatch(gx, gy, 1);
        }
        unbind_cs_views(&self.context);

        let srv = half_tex.srv.clone();
        self.downscale_2x_cache = Some((pinned.src_gen, half_tex));
        Ok((half_w, half_h, srv))
    }

    fn ensure_camera_texture(&mut self, cam: Option<&CameraFrame>) -> Result<()> {
        let Some(cam) = cam else {
            return Ok(());
        };
        let needed = Frame::frame_bytes(cam.width, cam.height);
        if cam.width == 0 || cam.height == 0 || cam.data.len() < needed {
            return Ok(());
        }
        if let Some((cached_gen, tex)) = &self.cam_tex
            && *cached_gen == cam.generation
            && tex.width == cam.width
            && tex.height == cam.height
        {
            return Ok(());
        }
        let needs_recreate = self
            .cam_tex
            .as_ref()
            .is_none_or(|(_, t)| t.width != cam.width || t.height != cam.height);
        if needs_recreate {
            let tex = GpuTexture2dSrv::new_with_budget(
                &self.device,
                cam.width,
                cam.height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                Some(&cam.data[..needed]),
                self.memory_budget.as_ref(),
                MemoryPool::Cache,
            )?;
            self.cam_tex = Some((cam.generation, tex));
        } else if let Some((cached_gen, tex)) = &mut self.cam_tex {
            // SAFETY: dimensões e formato conferem com `cam.data[..needed]`.
            unsafe {
                self.context.UpdateSubresource(
                    &tex.tex,
                    0,
                    None,
                    cam.data.as_ptr().cast::<c_void>(),
                    cam.width * 4,
                    0,
                );
            }
            *cached_gen = cam.generation;
        }
        Ok(())
    }

    fn ensure_image_texture(&mut self, split_image: Option<(u64, &StaticImage)>) -> Result<()> {
        let Some((img_gen, img)) = split_image else {
            return Ok(());
        };
        let needed = Frame::frame_bytes(img.width, img.height);
        if img.width == 0 || img.height == 0 || img.data.len() < needed {
            return Ok(());
        }
        if let Some((cached_gen, tex)) = &self.img_tex
            && *cached_gen == img_gen
            && tex.width == img.width
            && tex.height == img.height
        {
            return Ok(());
        }
        let needs_recreate = self
            .img_tex
            .as_ref()
            .is_none_or(|(_, t)| t.width != img.width || t.height != img.height);
        if needs_recreate {
            let tex = GpuTexture2dSrv::new_with_budget(
                &self.device,
                img.width,
                img.height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                Some(&img.data[..needed]),
                self.memory_budget.as_ref(),
                MemoryPool::Cache,
            )?;
            self.img_tex = Some((img_gen, tex));
        } else if let Some((cached_gen, tex)) = &mut self.img_tex {
            // SAFETY: dimensões e formato conferem com `img.data[..needed]`.
            unsafe {
                self.context.UpdateSubresource(
                    &tex.tex,
                    0,
                    None,
                    img.data.as_ptr().cast::<c_void>(),
                    img.width * 4,
                    0,
                );
            }
            *cached_gen = img_gen;
        }
        Ok(())
    }

    fn ensure_h_target(&mut self, out_w: u32, out_h: u32) -> Result<()> {
        if out_w < 2 || out_h < 2 || !out_w.is_multiple_of(2) || !out_h.is_multiple_of(2) {
            bail!("saída horizontal GPU requer dimensões pares: {out_w}x{out_h}");
        }
        let needs_target = self
            .h_target
            .as_ref()
            .is_none_or(|t| t.width != out_w || t.height != out_h);
        if needs_target {
            self.h_target = Some(Nv12OutputTarget::new(
                &self.device,
                out_w,
                out_h,
                self.memory_budget.as_ref(),
            )?);
            self.h_last_key = None;
        }
        Ok(())
    }

    fn ensure_v_target(&mut self, out_w: u32, out_h: u32) -> Result<()> {
        if out_w < 2 || out_h < 2 || !out_w.is_multiple_of(2) || !out_h.is_multiple_of(2) {
            bail!("saída vertical GPU requer dimensões pares: {out_w}x{out_h}");
        }
        let needs_target = self
            .v_target
            .as_ref()
            .is_none_or(|t| t.width != out_w || t.height != out_h);
        if needs_target {
            self.v_target = Some(Nv12OutputTarget::new(
                &self.device,
                out_w,
                out_h,
                self.memory_budget.as_ref(),
            )?);
            self.v_last_key = None;
        }
        Ok(())
    }

    /// Despacha o shader horizontal caso a chave tenha mudado e haja slot livre
    /// no anel de staging.
    fn dispatch_horizontal_if_needed(
        &mut self,
        pinned: &PinnedSourceFrame,
        out_w: u32,
        out_h: u32,
        overlay: &CameraOverlay,
        camera: Option<&CameraFrame>,
    ) -> Result<(DispatchOutcome, Option<Duration>)> {
        self.ensure_h_target(out_w, out_h)?;
        let (src_w, src_h) = (pinned.width, pinned.height);

        let pip_rect = if overlay.enabled {
            camera.and_then(|cam| {
                OverlayRect::calculate(out_w, out_h, cam.width, cam.height, overlay)
            })
        } else {
            None
        };
        let pip_radius = pip_rect.map_or(0.0, |r| {
            corner_radius(
                r.width,
                r.height,
                overlay.rounded_corners,
                overlay.roundness_percent,
            )
        });
        let cam_gen = if pip_rect.is_some() {
            camera.map_or(0, |c| c.generation)
        } else {
            0
        };
        let key = HorizontalRenderKey {
            src_gen: pinned.src_gen,
            src_w,
            src_h,
            out_w,
            out_h,
            filter_mode: self.filter_mode,
            cam_gen,
            pip_enabled: pip_rect.is_some(),
            pip_rect,
            pip_radius_bits: pip_radius.to_bits(),
        };

        if self.h_last_key == Some(key) {
            return Ok((DispatchOutcome::Unchanged, None));
        }
        let has_free_slot = self
            .h_target
            .as_ref()
            .is_some_and(|t| !t.free_slots.is_empty());
        if !has_free_slot {
            return Ok((DispatchOutcome::Overflowed, None));
        }

        let compose_t0 = Instant::now();
        if pip_rect.is_some() {
            self.ensure_camera_texture(camera)?;
        }

        let plan = resolve_downscale_plan(
            self.filter_mode,
            src_w,
            src_h,
            src_w as f32,
            src_h as f32,
            out_w,
            out_h,
        );
        let (eff_src_w, eff_src_h, src_srv) = if plan.use_two_pass {
            self.ensure_downscale_2x_srv(pinned)?
        } else {
            (src_w, src_h, pinned.srv.clone())
        };

        let params = HorizontalParams {
            out_w,
            out_h,
            src_w: eff_src_w,
            src_h: eff_src_h,
            pip_enabled: u32::from(pip_rect.is_some()),
            pip_x: pip_rect.map_or(0, |r| r.x),
            pip_y: pip_rect.map_or(0, |r| r.y),
            pip_w: pip_rect.map_or(0, |r| r.width),
            pip_h: pip_rect.map_or(0, |r| r.height),
            cam_w: camera.map_or(0, |c| c.width),
            cam_h: camera.map_or(0, |c| c.height),
            filter_taps_x: plan.taps_x,
            pip_radius,
            filter_taps_y: plan.taps_y,
            _pad1: [0.0; 2],
        };
        update_constant_buffer(&self.context, &self.cb_horizontal, &params);

        let cam_srv = if pip_rect.is_some() {
            self.cam_tex
                .as_ref()
                .map(|(_, t)| t.srv.clone())
                .unwrap_or_else(|| self.dummy_tex.srv.clone())
        } else {
            self.dummy_tex.srv.clone()
        };

        let target = self
            .h_target
            .as_mut()
            .ok_or_else(|| anyhow!("alvo horizontal GPU ausente"))?;

        let srvs = [Some(src_srv), Some(cam_srv), None];
        let uavs = [Some(target.y_uav.clone()), Some(target.uv_uav.clone())];
        let cbs = [Some(self.cb_horizontal.clone())];
        let samplers = [Some(self.linear_sampler.clone())];
        let gx = (out_w / 2).div_ceil(8);
        let gy = (out_h / 2).div_ceil(8);

        // SAFETY: shader, SRVs, UAVs, constant buffer e sampler válidos e compatíveis.
        unsafe {
            self.context.CSSetShader(&self.cs_horizontal, None);
            self.context.CSSetConstantBuffers(0, Some(&cbs));
            self.context.CSSetSamplers(0, Some(&samplers));
            self.context.CSSetShaderResources(0, Some(&srvs));
            self.context
                .CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);
            self.context.Dispatch(gx, gy, 1);
        }
        unbind_cs_views(&self.context);
        self.h_last_key = Some(key);
        Ok((DispatchOutcome::Dispatched, Some(compose_t0.elapsed())))
    }

    /// Renderiza o quadro horizontal em `NV12` diretamente na GPU (modo síncrono).
    /// Retorna `(generation, arc_nv12, re_rendered)`.
    #[cfg(test)]
    pub(crate) fn render_horizontal_nv12(
        &mut self,
        out_w: u32,
        out_h: u32,
        overlay: &CameraOverlay,
        camera: Option<&CameraFrame>,
    ) -> Result<(u64, Arc<Vec<u8>>, bool)> {
        let pinned = self
            .source_ingestor
            .pin_latest()
            .ok_or_else(|| anyhow!("sem textura de origem carregada na GPU"))?;
        let slot_idx = pinned.slot_idx;
        let dispatch_res =
            self.dispatch_horizontal_if_needed(&pinned, out_w, out_h, overlay, camera);
        self.source_ingestor.unpin(Some(slot_idx));
        let (outcome, _) = dispatch_res?;
        let dispatched = outcome == DispatchOutcome::Dispatched;
        let target = self
            .h_target
            .as_mut()
            .ok_or_else(|| anyhow!("alvo horizontal GPU ausente"))?;
        if !dispatched
            && target.pending_slots.is_empty()
            && let Some(frame) = &target.last_frame
        {
            return Ok((frame.gen_id, frame.data.clone(), false));
        }
        let (gen_id, arc) = target.readback_nv12_sync(&self.context)?;
        Ok((gen_id, arc, dispatched))
    }

    /// Despacha o shader vertical (9:16) caso a chave tenha mudado e haja slot
    /// livre no anel de staging.
    fn dispatch_vertical_if_needed(
        &mut self,
        pinned: &PinnedSourceFrame,
        out_w: u32,
        out_h: u32,
        spec: GpuVerticalSpec<'_>,
    ) -> Result<(DispatchOutcome, Option<Duration>)> {
        self.ensure_v_target(out_w, out_h)?;
        let (src_w, src_h) = (pinned.width, pinned.height);

        let is_split_style = matches!(
            spec.settings.pip_style,
            VerticalPipStyle::SplitScreenTop | VerticalPipStyle::SplitCameraTop
        );
        let use_split_image = is_split_style
            && spec.settings.split_source == crate::settings::VerticalSplitSource::Image;
        let split_mode = if use_split_image {
            spec.split_image.is_some()
        } else {
            is_split_style && spec.overlay.enabled
        };

        let (screen_y, screen_h, panel_y, panel_h, divider_y) = if split_mode {
            let (sh, ph) = split_heights(out_h, spec.settings.split_camera_percent);
            let (sy, py, dy) = match spec.settings.pip_style {
                VerticalPipStyle::SplitScreenTop => (0, sh, sh),
                VerticalPipStyle::SplitCameraTop => (ph, 0, ph),
                VerticalPipStyle::Floating => (0, out_h, 0),
            };
            (sy, sh, py, ph, dy)
        } else {
            (0, out_h, 0, 0, 0)
        };

        let (panel_kind, panel_src_w, panel_src_h, panel_crop, panel_dst, img_gen, cam_gen) =
            if split_mode {
                if use_split_image && let Some((ig, img)) = spec.split_image {
                    let (dst_x, dst_y, dst_w, dst_h, crop) = match spec.settings.split_image_fit {
                        VerticalSplitImageFit::Cover => (
                            0,
                            0,
                            out_w,
                            panel_h,
                            center_cover_crop(img.width, img.height, out_w, panel_h),
                        ),
                        VerticalSplitImageFit::Contain => {
                            let (fx, fy, fw, fh) =
                                contain_fit_rect(img.width, img.height, out_w, panel_h);
                            (
                                fx,
                                fy,
                                fw,
                                fh,
                                CropRectF {
                                    x: 0.0,
                                    y: 0.0,
                                    width: img.width as f32,
                                    height: img.height as f32,
                                },
                            )
                        }
                    };
                    (
                        2u32,
                        img.width as f32,
                        img.height as f32,
                        crop,
                        (dst_x, dst_y, dst_w, dst_h),
                        ig,
                        0u64,
                    )
                } else if let Some(cam) = spec.camera {
                    let crop = center_cover_crop(cam.width, cam.height, out_w, panel_h);
                    (
                        1u32,
                        cam.width as f32,
                        cam.height as f32,
                        crop,
                        (0, 0, out_w, panel_h),
                        0u64,
                        cam.generation,
                    )
                } else {
                    (
                        0u32,
                        1.0,
                        1.0,
                        CropRectF {
                            x: 0.0,
                            y: 0.0,
                            width: 1.0,
                            height: 1.0,
                        },
                        (0, 0, 0, 0),
                        0u64,
                        0u64,
                    )
                }
            } else {
                (
                    0u32,
                    1.0,
                    1.0,
                    CropRectF {
                        x: 0.0,
                        y: 0.0,
                        width: 1.0,
                        height: 1.0,
                    },
                    (0, 0, 0, 0),
                    0u64,
                    if !use_split_image && spec.overlay.enabled {
                        spec.camera.map_or(0, |c| c.generation)
                    } else {
                        0
                    },
                )
            };

        let pip_rect = if !split_mode && !use_split_image && spec.overlay.enabled {
            spec.camera.and_then(|cam| {
                OverlayRect::calculate(out_w, out_h, cam.width, cam.height, spec.overlay)
            })
        } else {
            None
        };
        let pip_radius = pip_rect.map_or(0.0, |r| {
            corner_radius(
                r.width,
                r.height,
                spec.overlay.rounded_corners,
                spec.overlay.roundness_percent,
            )
        });

        let key = VerticalRenderKey {
            src_gen: pinned.src_gen,
            src_w,
            src_h,
            out_w,
            out_h,
            filter_mode: self.filter_mode,
            crop_x_bits: spec.crop.x.to_bits(),
            crop_y_bits: spec.crop.y.to_bits(),
            crop_w_bits: spec.crop.width.to_bits(),
            crop_h_bits: spec.crop.height.to_bits(),
            split_mode,
            screen_y,
            screen_h,
            panel_y,
            panel_h,
            divider_y,
            panel_kind,
            cam_gen,
            img_gen,
            image_fit: spec.settings.split_image_fit,
            pip_rect,
            pip_radius_bits: pip_radius.to_bits(),
        };

        if self.v_last_key == Some(key) {
            return Ok((DispatchOutcome::Unchanged, None));
        }
        let has_free_slot = self
            .v_target
            .as_ref()
            .is_some_and(|t| !t.free_slots.is_empty());
        if !has_free_slot {
            return Ok((DispatchOutcome::Overflowed, None));
        }

        let compose_t0 = Instant::now();
        if panel_kind == 1 || pip_rect.is_some() {
            self.ensure_camera_texture(spec.camera)?;
        }
        if panel_kind == 2 {
            self.ensure_image_texture(spec.split_image)?;
        }

        let dst_screen_h = if split_mode { screen_h } else { out_h };
        let plan = resolve_downscale_plan(
            self.filter_mode,
            src_w,
            src_h,
            spec.crop.width,
            spec.crop.height,
            out_w,
            dst_screen_h,
        );
        let (eff_src_w, eff_src_h, eff_crop, src_srv) = if plan.use_two_pass {
            let (half_w, half_h, srv) = self.ensure_downscale_2x_srv(pinned)?;
            let scale_x = half_w as f32 / src_w.max(1) as f32;
            let scale_y = half_h as f32 / src_h.max(1) as f32;
            let scaled_crop = CropRectF {
                x: spec.crop.x * scale_x,
                y: spec.crop.y * scale_y,
                width: spec.crop.width * scale_x,
                height: spec.crop.height * scale_y,
            };
            (half_w, half_h, scaled_crop, srv)
        } else {
            (src_w, src_h, spec.crop, pinned.srv.clone())
        };

        let params = VerticalParams {
            out_w,
            out_h,
            src_w: eff_src_w,
            src_h: eff_src_h,
            crop_x: eff_crop.x,
            crop_y: eff_crop.y,
            crop_w: eff_crop.width,
            crop_h: eff_crop.height,
            split_mode: u32::from(split_mode),
            screen_y,
            screen_h,
            panel_y,
            panel_h,
            divider_y,
            panel_kind,
            _pad0: 0,
            panel_src_w,
            panel_src_h,
            _pad1: 0.0,
            _pad2: 0.0,
            panel_crop_x: panel_crop.x,
            panel_crop_y: panel_crop.y,
            panel_crop_w: panel_crop.width,
            panel_crop_h: panel_crop.height,
            panel_dst_x: panel_dst.0,
            panel_dst_y: panel_dst.1,
            panel_dst_w: panel_dst.2,
            panel_dst_h: panel_dst.3,
            pip_enabled: u32::from(pip_rect.is_some()),
            pip_x: pip_rect.map_or(0, |r| r.x),
            pip_y: pip_rect.map_or(0, |r| r.y),
            pip_w: pip_rect.map_or(0, |r| r.width),
            pip_h: pip_rect.map_or(0, |r| r.height),
            pip_radius,
            empty_r: f32::from(EMPTY_BG_BGRA[2]) / 255.0,
            empty_g: f32::from(EMPTY_BG_BGRA[1]) / 255.0,
            empty_b: f32::from(EMPTY_BG_BGRA[0]) / 255.0,
            div_r: f32::from(SPLIT_DIVIDER_BGRA[2]) / 255.0,
            div_g: f32::from(SPLIT_DIVIDER_BGRA[1]) / 255.0,
            div_b: f32::from(SPLIT_DIVIDER_BGRA[0]) / 255.0,
            filter_taps_x: plan.taps_x,
            filter_taps_y: plan.taps_y,
            _pad5: 0,
            _pad6: 0,
        };
        update_constant_buffer(&self.context, &self.cb_vertical, &params);

        let cam_srv = if panel_kind == 1 || pip_rect.is_some() {
            self.cam_tex
                .as_ref()
                .map(|(_, t)| t.srv.clone())
                .unwrap_or_else(|| self.dummy_tex.srv.clone())
        } else {
            self.dummy_tex.srv.clone()
        };
        let img_srv = if panel_kind == 2 {
            self.img_tex
                .as_ref()
                .map(|(_, t)| t.srv.clone())
                .unwrap_or_else(|| self.dummy_tex.srv.clone())
        } else {
            self.dummy_tex.srv.clone()
        };

        let target = self
            .v_target
            .as_mut()
            .ok_or_else(|| anyhow!("alvo vertical GPU ausente"))?;

        let srvs = [Some(src_srv), Some(cam_srv), Some(img_srv)];
        let uavs = [Some(target.y_uav.clone()), Some(target.uv_uav.clone())];
        let cbs = [Some(self.cb_vertical.clone())];
        let samplers = [Some(self.linear_sampler.clone())];
        let gx = (out_w / 2).div_ceil(8);
        let gy = (out_h / 2).div_ceil(8);

        // SAFETY: shader, SRVs, UAVs, constant buffer e sampler válidos e compatíveis.
        unsafe {
            self.context.CSSetShader(&self.cs_vertical, None);
            self.context.CSSetConstantBuffers(0, Some(&cbs));
            self.context.CSSetSamplers(0, Some(&samplers));
            self.context.CSSetShaderResources(0, Some(&srvs));
            self.context
                .CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);
            self.context.Dispatch(gx, gy, 1);
        }
        unbind_cs_views(&self.context);
        self.v_last_key = Some(key);
        Ok((DispatchOutcome::Dispatched, Some(compose_t0.elapsed())))
    }

    /// Renderiza o quadro vertical (9:16) em `NV12` diretamente na GPU (modo síncrono).
    /// Retorna `(generation, arc_nv12, re_rendered)`.
    #[cfg(test)]
    pub(crate) fn render_vertical_nv12(
        &mut self,
        out_w: u32,
        out_h: u32,
        spec: GpuVerticalSpec<'_>,
    ) -> Result<(u64, Arc<Vec<u8>>, bool)> {
        let pinned = self
            .source_ingestor
            .pin_latest()
            .ok_or_else(|| anyhow!("sem textura de origem carregada na GPU"))?;
        let slot_idx = pinned.slot_idx;
        let dispatch_res = self.dispatch_vertical_if_needed(&pinned, out_w, out_h, spec);
        self.source_ingestor.unpin(Some(slot_idx));
        let (outcome, _) = dispatch_res?;
        let dispatched = outcome == DispatchOutcome::Dispatched;
        let target = self
            .v_target
            .as_mut()
            .ok_or_else(|| anyhow!("alvo vertical GPU ausente"))?;
        if !dispatched
            && target.pending_slots.is_empty()
            && let Some(frame) = &target.last_frame
        {
            return Ok((frame.gen_id, frame.data.clone(), false));
        }
        let (gen_id, arc) = target.readback_nv12_sync(&self.context)?;
        Ok((gen_id, arc, dispatched))
    }

    fn dispatch_preview_pass(
        &mut self,
        branch: PreviewBranch,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<()> {
        if dst_w == 0 || dst_h == 0 {
            bail!("dimensão de preview inválida: {dst_w}x{dst_h}");
        }
        let (src_w, src_h, y_srv, uv_srv) = match branch {
            PreviewBranch::Horizontal => {
                let target = self
                    .h_target
                    .as_ref()
                    .ok_or_else(|| anyhow!("alvo horizontal GPU ausente para preview"))?;
                (
                    target.width,
                    target.height,
                    target.y_srv.clone(),
                    target.uv_srv.clone(),
                )
            }
            PreviewBranch::Vertical => {
                let target = self
                    .v_target
                    .as_ref()
                    .ok_or_else(|| anyhow!("alvo vertical GPU ausente para preview"))?;
                (
                    target.width,
                    target.height,
                    target.y_srv.clone(),
                    target.uv_srv.clone(),
                )
            }
        };

        let needs_preview = self
            .preview_target
            .as_ref()
            .is_none_or(|t| t.width != dst_w || t.height != dst_h);
        if needs_preview {
            self.preview_target = Some(PreviewTarget::new(
                &self.device,
                dst_w,
                dst_h,
                self.memory_budget.as_ref(),
            )?);
        }

        let params = PreviewParams {
            src_w,
            src_h,
            dst_w,
            dst_h,
        };
        update_constant_buffer(&self.context, &self.cb_preview, &params);

        let ptarget = self
            .preview_target
            .as_mut()
            .ok_or_else(|| anyhow!("alvo preview GPU ausente"))?;
        let srvs = [Some(y_srv), Some(uv_srv), None];
        let uavs = [Some(ptarget.rgba_uav.clone()), None];
        let cbs = [Some(self.cb_preview.clone())];
        let gx = dst_w.div_ceil(8);
        let gy = dst_h.div_ceil(8);

        // SAFETY: shader, SRVs (NV12 já desvinculados como UAV), UAV RGBA e constant buffer válidos.
        unsafe {
            self.context.CSSetShader(&self.cs_preview, None);
            self.context.CSSetConstantBuffers(0, Some(&cbs));
            self.context.CSSetShaderResources(0, Some(&srvs));
            self.context
                .CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);
            self.context.Dispatch(gx, gy, 1);
        }
        unbind_cs_views(&self.context);
        Ok(())
    }

    /// Converte o último alvo NV12 da GPU diretamente para RGBA reduzido para a UI (modo síncrono).
    #[cfg(test)]
    pub(crate) fn render_preview_rgba(
        &mut self,
        branch: PreviewBranch,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<&[u8]> {
        self.dispatch_preview_pass(branch, dst_w, dst_h)?;
        let ptarget = self
            .preview_target
            .as_mut()
            .ok_or_else(|| anyhow!("alvo preview GPU ausente"))?;
        ptarget.pending_slots.clear();
        ptarget.free_slots.clear();
        for idx in 0..PREVIEW_RING_LEN {
            ptarget.free_slots.push_back(idx);
        }
        let staging = ptarget.staging_ring[0].tex.clone();
        // SAFETY: `staging` tem mesmo formato e dimensão que `rgba_tex`.
        unsafe {
            self.context.CopyResource(&staging, &ptarget.rgba_tex);
        }
        let mapped = MappedRead::map(&self.context, &staging)?;
        mapped.copy_rows_into(
            dst_w as usize * 4,
            dst_h as usize,
            &mut ptarget.rgba_scratch,
        )?;
        Ok(&ptarget.rgba_scratch)
    }

    /// Fase 1 (sob lock curto): destaca slots de staging pendentes de ticks
    /// anteriores, despacha os shaders H/V/Preview em lote para slots livres do
    /// anel e chama `Flush()` uma única vez antes da liberação do lock.
    ///
    /// Nunca bloqueia no cold start: o primeiro quadro apenas enfileira a cópia
    /// assíncrona em `pending_slots` e é coletado via `DO_NOT_WAIT` em um tick
    /// subsequente.
    pub(crate) fn begin_async_tick(&mut self, spec: GpuAsyncTickSpec<'_>) -> GpuAsyncSubmission {
        let mut gpu_enqueued = false;
        let pinned = self.source_ingestor.pin_latest();
        let pinned_slot_idx = pinned.as_ref().map(|p| p.slot_idx);

        let mut h_overflowed = false;
        let mut gpu_compose_h_dur = None;
        let mut staging_copy_h_dur = None;

        let horizontal = spec.horizontal.and_then(|(hw, hh)| {
            if let Err(err) = self.ensure_h_target(hw, hh) {
                log::debug!("erro ao preparar alvo horizontal GPU: {err:#}");
                return None;
            }
            let (candidates, candidate_len) = self.h_target.as_mut().map_or(
                ([None, None, None, None], 0),
                Nv12OutputTarget::checkout_pending,
            );

            let (outcome, compose_dur) = if let Some(ref p) = pinned {
                match self.dispatch_horizontal_if_needed(p, hw, hh, spec.overlay, spec.camera) {
                    Ok(res) => res,
                    Err(err) => {
                        log::debug!("erro no dispatch GPU horizontal: {err:#}");
                        (DispatchOutcome::Unchanged, None)
                    }
                }
            } else {
                (DispatchOutcome::Unchanged, None)
            };
            gpu_compose_h_dur = compose_dur;
            if outcome == DispatchOutcome::Overflowed {
                h_overflowed = true;
            }

            let target = self.h_target.as_mut()?;
            if outcome == DispatchOutcome::Dispatched
                && let Some(ref p) = pinned
                && let Some((meta, copy_dur)) =
                    target.enqueue_copy_to_slot(&self.context, p.captured_at)
            {
                gpu_enqueued = true;
                staging_copy_h_dur = Some(copy_dur);
                target.pending_slots.push_back(meta);
            }
            let (buf, allocs) = if candidate_len > 0 {
                let (b, a) = target.take_nv12_buf();
                (Some(b), a)
            } else {
                (None, 0)
            };
            Some(CheckedOutNv12 {
                width: hw,
                height: hh,
                candidates,
                candidate_len,
                buf,
                allocs,
                fallback: target.last_frame.clone(),
            })
        });

        let mut v_overflowed = false;
        let mut gpu_compose_v_dur = None;
        let mut staging_copy_v_dur = None;

        let vertical = spec.vertical.and_then(|(vw, vh, vspec)| {
            if let Err(err) = self.ensure_v_target(vw, vh) {
                log::debug!("erro ao preparar alvo vertical GPU: {err:#}");
                return None;
            }
            let (candidates, candidate_len) = self.v_target.as_mut().map_or(
                ([None, None, None, None], 0),
                Nv12OutputTarget::checkout_pending,
            );

            let (outcome, compose_dur) = if let Some(ref p) = pinned {
                match self.dispatch_vertical_if_needed(p, vw, vh, vspec) {
                    Ok(res) => res,
                    Err(err) => {
                        log::debug!("erro no dispatch GPU vertical: {err:#}");
                        (DispatchOutcome::Unchanged, None)
                    }
                }
            } else {
                (DispatchOutcome::Unchanged, None)
            };
            gpu_compose_v_dur = compose_dur;
            if outcome == DispatchOutcome::Overflowed {
                v_overflowed = true;
            }

            let target = self.v_target.as_mut()?;
            if outcome == DispatchOutcome::Dispatched
                && let Some(ref p) = pinned
                && let Some((meta, copy_dur)) =
                    target.enqueue_copy_to_slot(&self.context, p.captured_at)
            {
                gpu_enqueued = true;
                staging_copy_v_dur = Some(copy_dur);
                target.pending_slots.push_back(meta);
            }
            let (buf, allocs) = if candidate_len > 0 {
                let (b, a) = target.take_nv12_buf();
                (Some(b), a)
            } else {
                (None, 0)
            };
            Some(CheckedOutNv12 {
                width: vw,
                height: vh,
                candidates,
                candidate_len,
                buf,
                allocs,
                fallback: target.last_frame.clone(),
            })
        });

        self.source_ingestor.unpin(pinned_slot_idx);

        if let Some((_, pw, ph)) = spec.dispatch_preview
            && pw > 0
            && ph > 0
        {
            let needs_preview = self
                .preview_target
                .as_ref()
                .is_none_or(|t| t.width != pw || t.height != ph);
            if needs_preview {
                match PreviewTarget::new(&self.device, pw, ph, self.memory_budget.as_ref()) {
                    Ok(pt) => self.preview_target = Some(pt),
                    Err(err) => log::debug!("erro ao criar alvo preview GPU: {err:#}"),
                }
            }
        }

        let (preview_candidates, preview_candidate_len) =
            if spec.harvest_preview || spec.dispatch_preview.is_some() {
                self.preview_target
                    .as_mut()
                    .map_or(([None, None], 0), PreviewTarget::checkout_pending)
            } else {
                ([None, None], 0)
            };

        if let Some((branch, pw, ph)) = spec.dispatch_preview
            && pw > 0
            && ph > 0
            && self
                .preview_target
                .as_ref()
                .is_some_and(|pt| !pt.free_slots.is_empty())
        {
            match self.dispatch_preview_pass(branch, pw, ph) {
                Ok(()) => {
                    if let Some(ptarget) = self.preview_target.as_mut()
                        && let Some(slot_idx) = ptarget.free_slots.pop_front()
                    {
                        let staging = &ptarget.staging_ring[slot_idx];
                        // SAFETY: `staging` tem mesmo formato e dimensão que `rgba_tex`.
                        unsafe {
                            self.context.CopyResource(&staging.tex, &ptarget.rgba_tex);
                            if let Some(ref query) = staging.event_query {
                                self.context.End(query);
                            }
                        }
                        ptarget.pending_slots.push_back(slot_idx);
                        gpu_enqueued = true;
                    }
                }
                Err(err) => log::debug!("erro no dispatch de preview GPU: {err:#}"),
            }
        }

        let preview = if preview_candidate_len > 0
            && let Some(ptarget) = self.preview_target.as_mut()
        {
            Some(CheckedOutPreview {
                width: ptarget.width,
                height: ptarget.height,
                candidates: preview_candidates,
                candidate_len: preview_candidate_len,
                buf: ptarget.async_buf.take(),
            })
        } else {
            None
        };

        if gpu_enqueued {
            // SAFETY: força submissão imediata do command buffer ao escalonador
            // da GPU para que as cópias DMA rodem enquanto o lock está solto.
            unsafe {
                self.context.Flush();
            }
        }

        GpuAsyncSubmission {
            context: self.context.clone(),
            horizontal,
            vertical,
            preview,
            h_overflowed,
            v_overflowed,
            gpu_compose_h_dur,
            gpu_compose_v_dur,
            staging_copy_h_dur,
            staging_copy_v_dur,
        }
    }

    /// Fase 3 (sob lock curto): devolve os slots lidos ao anel de staging e
    /// atualiza `last_frame`.
    pub(crate) fn commit_async_tick(&mut self, harvest: GpuAsyncHarvest) -> GpuAsyncTickOutput {
        let mut h_still_drawing = false;
        let mut h_superseded = 0u64;
        let mut do_not_wait_unsupported = false;
        let mut buffer_allocs = 0u64;
        let mut readback_wait_h_dur = None;
        let mut h_fresh_frame = None;
        let mut h_frame = None;

        if let Some(h) = harvest.horizontal {
            h_still_drawing = h.had_still_drawing;
            h_superseded = h.superseded;
            do_not_wait_unsupported |= h.do_not_wait_unsupported;
            buffer_allocs += h.buffer_allocs;
            readback_wait_h_dur = h.readback_wait_dur;
            h_fresh_frame = h.fresh_frame.clone();
            h_frame = h.frame.clone();
            if let Some(target) = self.h_target.as_mut() {
                target.commit_harvest(h);
                debug_assert_eq!(
                    target.free_slots.len() + target.pending_slots.len(),
                    STAGING_RING_LEN
                );
            }
        }

        let mut v_still_drawing = false;
        let mut v_superseded = 0u64;
        let mut readback_wait_v_dur = None;
        let mut v_fresh_frame = None;
        let mut v_frame = None;

        if let Some(v) = harvest.vertical {
            v_still_drawing = v.had_still_drawing;
            v_superseded = v.superseded;
            do_not_wait_unsupported |= v.do_not_wait_unsupported;
            buffer_allocs += v.buffer_allocs;
            readback_wait_v_dur = v.readback_wait_dur;
            v_fresh_frame = v.fresh_frame.clone();
            v_frame = v.frame.clone();
            if let Some(target) = self.v_target.as_mut() {
                target.commit_harvest(v);
                debug_assert_eq!(
                    target.free_slots.len() + target.pending_slots.len(),
                    STAGING_RING_LEN
                );
            }
        }

        let preview = harvest.preview.and_then(|mut p| {
            let rgba = p.rgba.take();
            if let Some(ptarget) = self.preview_target.as_mut() {
                ptarget.commit_harvest(p);
                debug_assert_eq!(
                    ptarget.free_slots.len() + ptarget.pending_slots.len(),
                    PREVIEW_RING_LEN
                );
            }
            rgba
        });

        let (h_pending_count, h_occupied) = self
            .h_target
            .as_ref()
            .map_or((0, 0), |t| (t.pending_slots.len(), t.occupied_slots()));
        let (v_pending_count, v_occupied) = self
            .v_target
            .as_ref()
            .map_or((0, 0), |t| (t.pending_slots.len(), t.occupied_slots()));

        let horizontal = h_frame.as_ref().map(|f| (f.gen_id, f.data.clone()));
        let vertical = v_frame.as_ref().map(|f| (f.gen_id, f.data.clone()));

        GpuAsyncTickOutput {
            horizontal,
            vertical,
            preview,
            h_frame,
            h_fresh_frame,
            v_frame,
            v_fresh_frame,
            h_still_drawing,
            v_still_drawing,
            h_pending_count,
            v_pending_count,
            h_occupied,
            v_occupied,
            h_overflowed: harvest.h_overflowed,
            v_overflowed: harvest.v_overflowed,
            h_superseded,
            v_superseded,
            do_not_wait_unsupported,
            buffer_allocs,
            gpu_compose_h_dur: harvest.gpu_compose_h_dur,
            gpu_compose_v_dur: harvest.gpu_compose_v_dur,
            staging_copy_h_dur: harvest.staging_copy_h_dur,
            staging_copy_v_dur: harvest.staging_copy_v_dur,
            readback_wait_h_dur,
            readback_wait_v_dur,
        }
    }

    /// Devolve o buffer RGBA consumido do preview GPU para reuso sem alocar.
    #[allow(dead_code)]
    pub(crate) fn recycle_preview_buf(&mut self, buf: Vec<u8>) {
        if let Some(ptarget) = self.preview_target.as_mut() {
            ptarget.recycle_buf(buf);
        }
    }

    /// Drena slots de staging ainda pendentes no encerramento da sessão até
    /// `timeout`, preservando `captured_at` e `sequence` originais (N1).
    pub(crate) fn drain_pending(&mut self, timeout: Duration) -> GpuDrainResult {
        let deadline = Instant::now() + timeout;
        let mut h_frames = Vec::new();
        let mut v_frames = Vec::new();

        // SAFETY: garante que todas as cópias já enfileiradas foram submetidas.
        unsafe {
            self.context.Flush();
        }

        loop {
            if let Some(target) = self.h_target.as_mut() {
                drain_target_once(target, &self.context, &mut h_frames);
            }
            if let Some(target) = self.v_target.as_mut() {
                drain_target_once(target, &self.context, &mut v_frames);
            }

            let h_rem = self.h_target.as_ref().map_or(0, |t| t.pending_slots.len());
            let v_rem = self.v_target.as_ref().map_or(0, |t| t.pending_slots.len());
            if (h_rem == 0 && v_rem == 0) || Instant::now() >= deadline {
                return GpuDrainResult {
                    h_frames,
                    v_frames,
                    undrained_h: h_rem,
                    undrained_v: v_rem,
                };
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn drain_target_once(
    target: &mut Nv12OutputTarget,
    context: &ID3D11DeviceContext,
    out: &mut Vec<HarvestedNv12Frame>,
) {
    let total = nv12_frame_bytes(target.width, target.height);
    let y_len = target.width as usize * target.height as usize;
    let uv_h = target.height as usize / 2;
    let uv_row_bytes = (target.width as usize / 2) * 2;

    while let Some(meta) = target.pending_slots.front().copied() {
        let slot = &target.staging_ring[meta.slot_idx];
        let query_ref = slot.event_query.as_ref();
        match (
            MappedRead::try_map_nonblocking(context, &slot.y_staging, query_ref),
            MappedRead::try_map_nonblocking(context, &slot.uv_staging, query_ref),
        ) {
            (Ok(MapOutcome::Ready(mapped_y)), Ok(MapOutcome::Ready(mapped_uv))) => {
                let (mut buf, _) = target.take_nv12_buf();
                let ok_y = mapped_y.copy_rows_into(
                    meta.y_stride,
                    target.height as usize,
                    &mut buf[..y_len],
                );
                drop(mapped_y);
                let ok_uv = mapped_uv.copy_rows_into(
                    meta.uv_stride.min(uv_row_bytes),
                    uv_h,
                    &mut buf[y_len..total],
                );
                drop(mapped_uv);
                let _ = target.pending_slots.pop_front();
                target.free_slots.push_back(meta.slot_idx);
                if ok_y.is_ok() && ok_uv.is_ok() {
                    let arc = Arc::new(buf);
                    let frame = HarvestedNv12Frame {
                        gen_id: meta.gen_id,
                        sequence: meta.sequence,
                        captured_at: meta.captured_at,
                        submitted_at: meta.submitted_at,
                        data: arc.clone(),
                    };
                    target.in_flight.push(arc);
                    target.last_frame = Some(frame.clone());
                    out.push(frame);
                    target.reclaim_in_flight();
                } else {
                    target.free_vecs.push(buf);
                }
            }
            (Ok(MapOutcome::StillDrawing), _) | (_, Ok(MapOutcome::StillDrawing)) => {
                break;
            }
            (Ok(MapOutcome::Unsupported), _)
            | (_, Ok(MapOutcome::Unsupported))
            | (Err(_), _)
            | (_, Err(_)) => {
                let _ = target.pending_slots.pop_front();
                target.free_slots.push_back(meta.slot_idx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::bgra_to_nv12;
    use crate::settings::{CameraCorner, VerticalSplitSource};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

    fn create_test_device() -> (ID3D11Device, ID3D11DeviceContext) {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut device = None;
            let mut context = None;
            // SAFETY: tentativa segura de criação de device D3D11 (HW ou fallback WARP).
            let ok = unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .is_ok()
            };
            if ok && let (Some(d), Some(c)) = (device, context) {
                return (d, c);
            }
        }
        panic!("nenhum device D3D11 (hardware ou WARP) disponível no host");
    }

    #[test]
    fn d3d11_shaders_compile_and_create() {
        assert!(shaders_available(), "shaders HLSL devem compilar");
        let (device, context) = create_test_device();
        let comp = D3D11GpuCompositor::new(device, context);
        assert!(
            comp.is_ok(),
            "criação do compositor falhou: {:?}",
            comp.err()
        );
    }

    #[test]
    fn d3d11_horizontal_vertical_and_preview_match_expected_colors() {
        let (device, context) = create_test_device();
        let mut comp = D3D11GpuCompositor::new(device, context).expect("compositor");

        // Origem 64×36 BGRA: metade esquerda azul puro [255,0,0,255], direita vermelho puro [0,0,255,255].
        let (src_w, src_h) = (64u32, 36u32);
        let mut src = vec![0u8; Frame::frame_bytes(src_w, src_h)];
        for y in 0..src_h as usize {
            for x in 0..src_w as usize {
                let idx = (y * src_w as usize + x) * 4;
                src[idx..idx + 4].copy_from_slice(if x < (src_w / 2) as usize {
                    &[255, 0, 0, 255]
                } else {
                    &[0, 0, 255, 255]
                });
            }
        }
        comp.upload_src_bgra(src_w, src_h, &src)
            .expect("upload src");

        // Câmera verde 16×16 e imagem estática branca 16×16.
        let cam_frame = CameraFrame {
            width: 16,
            height: 16,
            generation: Frame::next_generation(),
            data: [0u8, 255, 0, 255].repeat(16 * 16),
        };
        let static_img = StaticImage {
            original_width: 16,
            original_height: 16,
            width: 16,
            height: 16,
            data: [255u8, 255, 255, 255].repeat(16 * 16),
        };

        // 1. Horizontal sem PiP: compara Y/U/V contra conversão CPU BT.709 (±2).
        let disabled_overlay = CameraOverlay {
            enabled: false,
            ..CameraOverlay::default()
        };
        let (_, h_nv12, rerendered) = comp
            .render_horizontal_nv12(src_w, src_h, &disabled_overlay, None)
            .expect("horizontal nv12");
        assert!(rerendered);

        let mut expected_nv12 = vec![0u8; nv12_frame_bytes(src_w, src_h)];
        assert!(bgra_to_nv12(src_w, src_h, &src, &mut expected_nv12));
        for (idx, (&got, &exp)) in h_nv12.iter().zip(expected_nv12.iter()).enumerate() {
            let diff = got.abs_diff(exp);
            assert!(
                diff <= 2,
                "divergência NV12 em byte {idx}: gpu={got}, cpu={exp} (diff={diff})"
            );
        }

        // Verifica preview RGBA do horizontal (esquerda azul R≈0,B≈255; direita vermelho R≈255,B≈0).
        let h_prev = comp
            .render_preview_rgba(PreviewBranch::Horizontal, 16, 9)
            .expect("preview horizontal");
        let left_px = &h_prev[(4 * 16 + 2) * 4..(4 * 16 + 2) * 4 + 4];
        let right_px = &h_prev[(4 * 16 + 13) * 4..(4 * 16 + 13) * 4 + 4];
        assert!(
            left_px[2] > 230 && left_px[0] < 25 && left_px[3] == 255,
            "lado esquerdo deveria ser azul RGBA, obtido {left_px:?}"
        );
        assert!(
            right_px[0] > 230 && right_px[2] < 25 && right_px[3] == 255,
            "lado direito deveria ser vermelho RGBA, obtido {right_px:?}"
        );

        // 2. Horizontal com PiP verde no canto inferior direito.
        let pip_overlay = CameraOverlay {
            enabled: true,
            size_percent: 25,
            corner: CameraCorner::BottomRight,
            margin_percent: 0,
            rounded_corners: false,
            roundness_percent: 0,
            ..CameraOverlay::default()
        };
        comp.render_horizontal_nv12(src_w, src_h, &pip_overlay, Some(&cam_frame))
            .expect("horizontal pip");
        let h_pip_prev = comp
            .render_preview_rgba(PreviewBranch::Horizontal, src_w, src_h)
            .expect("preview pip");
        let pip_px = &h_pip_prev[((src_h - 4) * src_w + (src_w - 4)) as usize * 4
            ..((src_h - 4) * src_w + (src_w - 4)) as usize * 4 + 4];
        assert!(
            pip_px[1] > 220 && pip_px[0] < 35 && pip_px[2] < 35,
            "PiP deveria ser verde no canto inferior direito, obtido {pip_px:?}"
        );

        // 3. Vertical dividido com imagem estática branca embaixo (Cover e Contain).
        for fit in [VerticalSplitImageFit::Cover, VerticalSplitImageFit::Contain] {
            let v_settings = VerticalSettings {
                enabled: true,
                pip_style: VerticalPipStyle::SplitScreenTop,
                split_source: VerticalSplitSource::Image,
                split_image_fit: fit,
                split_camera_percent: 50,
                ..VerticalSettings::default()
            };
            let v_crop = CropRectF {
                x: 0.0,
                y: 0.0,
                width: src_w as f32,
                height: src_h as f32,
            };
            comp.render_vertical_nv12(
                36,
                64,
                GpuVerticalSpec {
                    crop: v_crop,
                    settings: &v_settings,
                    overlay: &pip_overlay,
                    camera: None,
                    split_image: Some((Frame::next_generation(), &static_img)),
                },
            )
            .expect("vertical split image");
            let v_prev = comp
                .render_preview_rgba(PreviewBranch::Vertical, 36, 64)
                .expect("preview vertical");
            let bottom_center = &v_prev[(48 * 36 + 18) * 4..(48 * 36 + 18) * 4 + 4];
            assert!(
                bottom_center[0] > 235 && bottom_center[1] > 235 && bottom_center[2] > 235,
                "painel inferior ({fit:?}) deveria exibir imagem branca, obtido {bottom_center:?}"
            );
        }
    }

    #[test]
    fn d3d11_static_frame_dedup_reuses_same_nv12_arc() {
        let (device, context) = create_test_device();
        let mut comp = D3D11GpuCompositor::new(device, context).expect("compositor");
        let src = [40u8, 120, 200, 255].repeat(32 * 18);
        comp.upload_src_bgra(32, 18, &src).expect("upload");
        let overlay = CameraOverlay {
            enabled: false,
            ..CameraOverlay::default()
        };

        let (g1, a1, r1) = comp
            .render_horizontal_nv12(32, 18, &overlay, None)
            .expect("render 1");
        let (g2, a2, r2) = comp
            .render_horizontal_nv12(32, 18, &overlay, None)
            .expect("render 2");

        assert!(r1, "primeira chamada deve renderizar");
        assert!(!r2, "segunda chamada idêntica deve reusar cache GPU");
        assert_eq!(g1, g2);
        assert!(Arc::ptr_eq(&a1, &a2));
    }

    #[test]
    fn d3d11_async_staging_ring_pipelines_and_converges_on_latest_frame() {
        let (device, context) = create_test_device();
        let mut comp = D3D11GpuCompositor::new(device, context).expect("compositor");
        let (w, h) = (32u32, 18u32);
        let overlay = CameraOverlay {
            enabled: false,
            ..CameraOverlay::default()
        };
        let v_settings = VerticalSettings::default();
        let v_crop = CropRectF {
            x: 0.0,
            y: 0.0,
            width: w as f32,
            height: h as f32,
        };

        let run_tick = |comp: &mut D3D11GpuCompositor, dispatch_prev: bool| {
            let sub = comp.begin_async_tick(GpuAsyncTickSpec {
                horizontal: Some((w, h)),
                vertical: Some((
                    18,
                    32,
                    GpuVerticalSpec {
                        crop: v_crop,
                        settings: &v_settings,
                        overlay: &overlay,
                        camera: None,
                        split_image: None,
                    },
                )),
                overlay: &overlay,
                camera: None,
                dispatch_preview: dispatch_prev.then_some((PreviewBranch::Horizontal, 16, 9)),
                harvest_preview: true,
            });
            // Simula execução de `harvest()` fora do lock do compositor.
            let harvest = sub.harvest();
            comp.commit_async_tick(harvest)
        };

        // Tick 0 (cold start não-bloqueante): apenas enfileira azul [255, 0, 0, 255] e retorna `None`.
        let blue = [255u8, 0, 0, 255].repeat((w * h) as usize);
        comp.upload_src_bgra(w, h, &blue).expect("upload blue");
        let out0 = run_tick(&mut comp, true);
        assert!(
            out0.horizontal.is_none() && out0.h_fresh_frame.is_none(),
            "cold start assíncrono não deve bloquear para retornar quadro no tick 0"
        );
        assert!(
            out0.vertical.is_none() && out0.v_fresh_frame.is_none(),
            "cold start vertical não deve bloquear no tick 0"
        );
        assert_eq!(out0.h_occupied, 1);
        assert_eq!(out0.v_occupied, 1);

        // Aguarda conclusão do tick 0 e colhe o quadro azul no tick subsequente.
        std::thread::sleep(std::time::Duration::from_millis(15));
        let red = [0u8, 0, 255, 255].repeat((w * h) as usize);
        comp.upload_src_bgra(w, h, &red).expect("upload red");
        let out1 = run_tick(&mut comp, false);
        let (_, h1) = out1
            .horizontal
            .expect("tick 1 deve colher quadro azul enfileirado no tick 0");
        let (_, v1) = out1
            .vertical
            .expect("tick 1 vertical deve colher quadro azul");
        assert!(
            h1[0].abs_diff(32) <= 2,
            "Y azul esperado ~32, obtido {}",
            h1[0]
        );
        assert!(
            v1[0].abs_diff(32) <= 2,
            "Y vertical azul esperado ~32, obtido {}",
            v1[0]
        );

        // Tick 2: verde puro BGRA [0, 255, 0, 255] → enfileira verde no anel.
        let green = [0u8, 255, 0, 255].repeat((w * h) as usize);
        comp.upload_src_bgra(w, h, &green).expect("upload green");
        let _out2 = run_tick(&mut comp, true);

        // Aguarda brevemente conclusão assíncrona na GPU para garantir coleta `DO_NOT_WAIT`.
        std::thread::sleep(std::time::Duration::from_millis(15));

        // Tick 3 (tela parada em verde): não redespacha, mas drena o último slot pendente (verde: Y≈172).
        let out3 = run_tick(&mut comp, false);
        let (g3, h3) = out3.horizontal.expect("tick 3 horizontal");
        let (_, v3) = out3.vertical.expect("tick 3 vertical");
        assert!(
            h3[0].abs_diff(172) <= 2,
            "após estabilizar em verde, Y horizontal deveria ser ~172, obtido {}",
            h3[0]
        );
        assert!(
            v3[0].abs_diff(172) <= 2,
            "após estabilizar em verde, Y vertical deveria ser ~172, obtido {}",
            v3[0]
        );
        if let Some((_, _, rgba)) = out3.preview {
            assert!(
                rgba[1] > 220 && rgba[0] < 35 && rgba[2] < 35,
                "preview assíncrono deveria refletir verde, obtido {:?}",
                &rgba[..4]
            );
        }

        // Tick 4 (continua parado): zero slots pendentes e reuso exato do mesmo `Arc`.
        let out4 = run_tick(&mut comp, false);
        let (g4, h4) = out4.horizontal.expect("tick 4 horizontal");
        assert_eq!(g3, g4);
        assert!(Arc::ptr_eq(&h3, &h4));

        let h_target = comp.h_target.as_ref().expect("h_target");
        assert_eq!(h_target.free_slots.len(), STAGING_RING_LEN);
        assert!(h_target.pending_slots.is_empty());
    }

    fn create_bgra_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        bgra: [u8; 4],
    ) -> ID3D11Texture2D {
        let data = bgra.repeat((width * height) as usize);
        GpuTexture2dSrv::new(
            device,
            width,
            height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            Some(&data),
        )
        .expect("create_bgra_texture")
        .tex
    }

    #[test]
    fn d3d11_source_ingestor_three_slots_pinning_prevents_overwrite() {
        let (device, context) = create_test_device();
        let ingestor = GpuSourceIngestor::new(1);
        let (w, h) = (16u32, 16u32);

        let tex_blue = create_bgra_texture(&device, w, h, [255, 0, 0, 255]);
        let tex_red = create_bgra_texture(&device, w, h, [0, 0, 255, 255]);
        let tex_green = create_bgra_texture(&device, w, h, [0, 255, 0, 255]);
        let tex_white = create_bgra_texture(&device, w, h, [255, 255, 255, 255]);

        assert!(
            ingestor
                .ingest_wgc_texture(&device, &context, &tex_blue, w, h, Instant::now(), 1)
                .expect("ingest blue")
        );
        let pinned = ingestor.pin_latest().expect("pin blue");
        let pinned_idx = pinned.slot_idx;

        // Ingestões rápidas enquanto o pacer segura `pinned_idx` não podem sobrescrevê-lo.
        for tex in [&tex_red, &tex_green, &tex_white, &tex_red] {
            assert!(
                ingestor
                    .ingest_wgc_texture(&device, &context, tex, w, h, Instant::now(), 1)
                    .expect("fast ingest")
            );
            let (latest_idx, cur_pinned, _free_idx) = ingestor.debug_indices();
            assert_eq!(cur_pinned, Some(pinned_idx));
            assert_ne!(
                latest_idx,
                Some(pinned_idx),
                "ingest nunca deve sobrescrever o slot pinado pelo pacer"
            );
        }

        // Snapshot deve refletir a fonte mais recente (vermelho), enquanto `unpin` libera o slot.
        let (_, _, snap) = ingestor
            .snapshot_src_bgra(&device, &context)
            .expect("snapshot");
        assert_eq!(&snap[..4], &[0, 0, 255, 255]);
        ingestor.unpin(Some(pinned_idx));
        let (_, cur_pinned, _) = ingestor.debug_indices();
        assert_eq!(cur_pinned, None);

        // Reset com nova `session_gen` deve rejeitar callbacks da geração antiga.
        ingestor.reset(2);
        assert!(!ingestor.has_source());
        assert!(
            !ingestor
                .ingest_wgc_texture(&device, &context, &tex_blue, w, h, Instant::now(), 1)
                .expect("stale session_gen")
        );
        assert!(!ingestor.has_source());
    }

    #[test]
    fn d3d11_nv12_pool_reuses_free_vecs_zero_alloc() {
        let (device, context) = create_test_device();
        let mut target = Nv12OutputTarget::new(&device, 64, 36, None).expect("nv12 target");
        assert_eq!(target.free_vecs.len(), NV12_POOL_LEN);
        assert!(target.in_flight.is_empty());

        let (meta, _) = target
            .enqueue_copy_to_slot(&context, Instant::now())
            .expect("enqueue");
        target.pending_slots.push_back(meta);

        // Simula retorno StillDrawing sem chamar `Arc::new` e mantendo 8 buffers em `free_vecs`.
        let (candidates, candidate_len) = target.checkout_pending();
        let (buf, allocs) = target.take_nv12_buf();
        assert_eq!(allocs, 0);
        assert_eq!(target.free_vecs.len(), NV12_POOL_LEN - 1);
        let checked = CheckedOutNv12 {
            width: 64,
            height: 36,
            candidates,
            candidate_len,
            buf: Some(buf),
            allocs,
            fallback: None,
        };
        let mut harvested = checked.harvest(&context);
        // Força o caminho `StillDrawing` para validar que `unused_buf` volta sem `Arc::new`.
        if harvested.fresh_frame.is_some() {
            let taken = harvested.fresh_frame.take().expect("fresh");
            let reclaimed = Arc::try_unwrap(taken.data).expect("unique arc");
            harvested.unused_buf = Some(reclaimed);
            harvested.frame = None;
        }
        target.commit_harvest(harvested);
        assert_eq!(target.free_vecs.len(), NV12_POOL_LEN);
        assert!(target.in_flight.is_empty());

        // Agora valida múltiplos quadros completos sem exceder `NV12_POOL_LEN` nem alocar fallback.
        for _ in 0..12 {
            let (_, arc) = target.readback_nv12_sync(&context).expect("sync readback");
            drop(arc);
            assert!(
                target.free_vecs.len() + target.in_flight.len() == NV12_POOL_LEN,
                "pool deve manter tamanho estável"
            );
        }
        let (_, extra_allocs) = target.take_nv12_buf();
        assert_eq!(extra_allocs, 0);
        // Valida devolução de bytes ao MemoryBudget quando `Nv12OutputTarget` é descartado.
        let budget = MemoryBudget::new(64 * 1024 * 1024, 64 * 1024 * 1024);
        {
            let _scoped = Nv12OutputTarget::new(&device, 64, 36, Some(&budget)).expect("budgeted");
            let snap = budget.snapshot();
            assert!(snap.ram_used_bytes > 0);
            assert!(snap.vram_used_bytes > 0);
            assert!(snap.pool(MemoryPool::Nv12Pool).ram_used_bytes > 0);
            assert!(snap.pool(MemoryPool::Staging).vram_used_bytes > 0);
            assert!(snap.pool(MemoryPool::Compositor).vram_used_bytes > 0);
        }
        assert_eq!(budget.ram_used_bytes(), 0);
        assert_eq!(budget.vram_used_bytes(), 0);
    }

    #[test]
    fn d3d11_drain_pending_collects_frames_and_reports_undrained() {
        let (device, context) = create_test_device();
        let mut comp = D3D11GpuCompositor::new(device, context).expect("compositor");
        let (w, h) = (32u32, 18u32);
        let overlay = CameraOverlay {
            enabled: false,
            ..CameraOverlay::default()
        };
        let v_settings = VerticalSettings::default();
        let v_crop = CropRectF {
            x: 0.0,
            y: 0.0,
            width: w as f32,
            height: h as f32,
        };

        let colors = [[255u8, 0, 0, 255], [0u8, 255, 0, 255], [0u8, 0, 255, 255]];
        for c in colors {
            let data = c.repeat((w * h) as usize);
            comp.upload_src_bgra(w, h, &data).expect("upload");
            let sub = comp.begin_async_tick(GpuAsyncTickSpec {
                horizontal: Some((w, h)),
                vertical: Some((
                    18,
                    32,
                    GpuVerticalSpec {
                        crop: v_crop,
                        settings: &v_settings,
                        overlay: &overlay,
                        camera: None,
                        split_image: None,
                    },
                )),
                overlay: &overlay,
                camera: None,
                dispatch_preview: None,
                harvest_preview: false,
            });
            let harvest = sub.harvest();
            let _ = comp.commit_async_tick(harvest);
        }

        let drained = comp.drain_pending(Duration::from_millis(200));
        assert_eq!(drained.undrained_h, 0);
        assert_eq!(drained.undrained_v, 0);
        assert!(
            !drained.h_frames.is_empty(),
            "drain_pending deve coletar os slots pendentes no shutdown"
        );
        assert!(
            !drained.v_frames.is_empty(),
            "drain_pending vertical deve coletar os slots pendentes"
        );
        for win in drained.h_frames.windows(2) {
            assert!(win[0].sequence < win[1].sequence);
        }
    }

    #[test]
    fn d3d11_downscale_filter_mode_selection_and_1440p_4k_regression() {
        // 1. Valida seleção independente de plano conforme razão.
        let p_1080 = resolve_downscale_plan(
            DownscaleFilterMode::Auto,
            1920,
            1080,
            1920.0,
            1080.0,
            1920,
            1080,
        );
        assert!(!p_1080.use_two_pass);
        assert_eq!((p_1080.taps_x, p_1080.taps_y), (1, 1));

        let p_1440_to_1080 = resolve_downscale_plan(
            DownscaleFilterMode::Auto,
            2560,
            1440,
            2560.0,
            1440.0,
            1920,
            1080,
        );
        assert!(!p_1440_to_1080.use_two_pass);
        assert_eq!((p_1440_to_1080.taps_x, p_1440_to_1080.taps_y), (1, 1));

        let p_4k_to_1080 = resolve_downscale_plan(
            DownscaleFilterMode::Auto,
            3840,
            2160,
            3840.0,
            2160.0,
            1920,
            1080,
        );
        assert!(!p_4k_to_1080.use_two_pass);
        assert_eq!((p_4k_to_1080.taps_x, p_4k_to_1080.taps_y), (2, 2));

        let p_4k_to_split = resolve_downscale_plan(
            DownscaleFilterMode::Auto,
            3840,
            2160,
            3840.0,
            2160.0,
            1080,
            960,
        );
        assert!(p_4k_to_split.use_two_pass);
        assert_eq!((p_4k_to_split.taps_x, p_4k_to_split.taps_y), (2, 1));

        // 2. Regressão GPU 4K (3840×2160) -> 1080p horizontal + 1080×1920 split vertical:
        // Padrão de linhas finas verticais de 1px alternando preto/branco (pior caso de aliasing).
        let (device, context) = create_test_device();
        let mut comp = D3D11GpuCompositor::new(device, context).expect("compositor");
        let (src_w, src_h) = (3840u32, 2160u32);
        let mut pattern = vec![0u8; Frame::frame_bytes(src_w, src_h)];
        for y in 0..src_h as usize {
            for x in 0..src_w as usize {
                let idx = (y * src_w as usize + x) * 4;
                // Linhas finas de 1px a cada 4 pixels: (x % 4 == 0) branco, restante preto.
                let px = if x % 4 == 0 {
                    [255u8, 255, 255, 255]
                } else {
                    [0u8, 0, 0, 255]
                };
                pattern[idx..idx + 4].copy_from_slice(&px);
            }
        }
        comp.upload_src_bgra(src_w, src_h, &pattern)
            .expect("upload 4K");

        let overlay = CameraOverlay {
            enabled: false,
            ..CameraOverlay::default()
        };

        // Em 4K -> 1080×960 split (razão 3.55x), single-tap bilinear perde energia/colunas
        // enquanto `Auto` (TwoPass) preserva média fiel da grade de linhas finas.
        let v_settings = VerticalSettings {
            enabled: true,
            pip_style: VerticalPipStyle::SplitScreenTop,
            split_source: VerticalSplitSource::Image,
            split_camera_percent: 50,
            ..VerticalSettings::default()
        };
        let static_img = StaticImage {
            original_width: 16,
            original_height: 16,
            width: 16,
            height: 16,
            data: [128u8, 128, 128, 255].repeat(16 * 16),
        };
        let v_crop = CropRectF {
            x: 0.0,
            y: 0.0,
            width: src_w as f32,
            height: src_h as f32,
        };

        comp.set_downscale_filter(DownscaleFilterMode::Bilinear);
        let (_, v_bilinear, _) = comp
            .render_vertical_nv12(
                1080,
                1920,
                GpuVerticalSpec {
                    crop: v_crop,
                    settings: &v_settings,
                    overlay: &overlay,
                    camera: None,
                    split_image: Some((1, &static_img)),
                },
            )
            .expect("vertical bilinear");

        comp.set_downscale_filter(DownscaleFilterMode::Auto);
        let (_, v_auto, _) = comp
            .render_vertical_nv12(
                1080,
                1920,
                GpuVerticalSpec {
                    crop: v_crop,
                    settings: &v_settings,
                    overlay: &overlay,
                    camera: None,
                    split_image: Some((1, &static_img)),
                },
            )
            .expect("vertical auto twopass");

        // Também valida 4K -> 1080p horizontal e 1440p -> 1080p horizontal em BoxArea/Auto.
        let (_, h_4k_auto, _) = comp
            .render_horizontal_nv12(1920, 1080, &overlay, None)
            .expect("4K -> 1080p auto");
        assert_eq!(h_4k_auto.len(), nv12_frame_bytes(1920, 1080));

        // Média esperada de Y para 25% branco (Y=235) + 75% preto (Y=16) = 70.75.
        let screen_rows = 960usize;
        let mean_y = |nv12: &[u8]| -> f64 {
            let sum: u64 = nv12[..1080 * screen_rows]
                .iter()
                .map(|&b| u64::from(b))
                .sum();
            sum as f64 / (1080 * screen_rows) as f64
        };
        let mean_auto = mean_y(&v_auto);
        let mean_bilinear = mean_y(&v_bilinear);
        assert!(
            (mean_auto - 70.75).abs() < 6.0,
            "Auto (TwoPass) em 4K->1080x960 deveria preservar energia média ~70.75, obtido {mean_auto:.2} (bilinear={mean_bilinear:.2})"
        );
        // Valida faixa BT.709 limitada válida em toda a saída NV12.
        assert!(
            v_auto[..1080 * 1920]
                .iter()
                .all(|&y| (16..=235).contains(&y))
        );
        assert!(
            h_4k_auto[..1920 * 1080]
                .iter()
                .all(|&y| (16..=235).contains(&y))
        );

        // Valida 1440p -> 1080p (BoxArea).
        let (w_1440, h_1440) = (2560u32, 1440u32);
        let solid_1440 = [0u8, 255, 0, 255].repeat((w_1440 * h_1440) as usize);
        comp.upload_src_bgra(w_1440, h_1440, &solid_1440)
            .expect("upload 1440p");
        comp.set_downscale_filter(DownscaleFilterMode::BoxArea);
        let (_, h_1440_nv12, _) = comp
            .render_horizontal_nv12(1920, 1080, &overlay, None)
            .expect("1440p -> 1080p box");
        assert!(
            h_1440_nv12[0].abs_diff(172) <= 2,
            "Y verde BT.709 1440p->1080p esperado ~172, obtido {}",
            h_1440_nv12[0]
        );
    }
}

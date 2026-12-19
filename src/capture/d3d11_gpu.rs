//! Compositor e conversor `BGRA → NV12` direto na GPU (D3D11 + HLSL `cs_5_0`).
//!
//! Mantém a textura capturada pelo WGC residente na VRAM e executa composição
//! horizontal (com PiP arredondado), composição vertical 9:16 (crop seguindo o
//! cursor, PiP flutuante ou modo dividido com câmera/imagem estática), conversão
//! BT.601 para `NV12` e downscale de preview diretamente em Compute Shaders.
//!
//! Tipos Win32/D3D11/COM permanecem estritamente confinados a este módulo e a
//! `src/capture/windows.rs`.

use std::ffi::c_void;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SAMPLER_DESC,
    D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Buffer, ID3D11ComputeShader,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::core::{Interface, s};

use super::Frame;
use crate::encoder::nv12_frame_bytes;
use crate::overlay::{CameraFrame, OverlayRect, corner_radius};
use crate::settings::{CameraOverlay, VerticalPipStyle, VerticalSettings, VerticalSplitImageFit};
use crate::vertical::{
    CropRectF, EMPTY_BG_BGRA, SPLIT_DIVIDER_BGRA, StaticImage, center_cover_crop, contain_fit_rect,
    split_heights,
};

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
    uint _pad0;
    float pip_radius;
    float3 _pad1;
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
    float2 uv = (float2(px, py) + 0.5) / float2(out_w, out_h);
    float3 col = src_tex.SampleLevel(linear_clamp, uv, 0.0).rgb;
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
    float y = 16.0 + (66.0 * c.r + 129.0 * c.g + 25.0 * c.b + 128.0) / 256.0;
    return saturate(y / 255.0);
}

float2 rgb_to_uv(float3 avg_rgb) {
    float3 c = saturate(avg_rgb) * 255.0;
    float u = 128.0 + (-38.0 * c.r - 74.0 * c.g + 112.0 * c.b + 128.0) / 256.0;
    float v = 128.0 + (112.0 * c.r - 94.0 * c.g - 18.0 * c.b + 128.0) / 256.0;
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
    uint _pad3;
    uint _pad4;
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
            float2 uv = crop_uv(lx, ly, float(out_w), float(screen_h), crop_x, crop_y, crop_w, crop_h, float(src_w), float(src_h));
            return src_tex.SampleLevel(linear_clamp, uv, 0.0).rgb;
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

    float2 uv = crop_uv(float(px) + 0.5, float(py) + 0.5, float(out_w), float(out_h), crop_x, crop_y, crop_w, crop_h, float(src_w), float(src_h));
    float3 col = src_tex.SampleLevel(linear_clamp, uv, 0.0).rgb;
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
    float y = 16.0 + (66.0 * c.r + 129.0 * c.g + 25.0 * c.b + 128.0) / 256.0;
    return saturate(y / 255.0);
}

float2 rgb_to_uv(float3 avg_rgb) {
    float3 c = saturate(avg_rgb) * 255.0;
    float u = 128.0 + (-38.0 * c.r - 74.0 * c.g + 112.0 * c.b + 128.0) / 256.0;
    float v = 128.0 + (112.0 * c.r - 94.0 * c.g - 18.0 * c.b + 128.0) / 256.0;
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
    float r = saturate((1.164383 * y + 1.596027 * uv.y) / 255.0);
    float g = saturate((1.164383 * y - 0.391762 * uv.x - 0.812968 * uv.y) / 255.0);
    float b = saturate((1.164383 * y + 2.017232 * uv.x) / 255.0);
    out_rgba[tid.xy] = float4(r, g, b, 1.0);
}
"#;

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
    _pad0: u32,
    pip_radius: f32,
    _pad1: [f32; 3],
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
    _pad3: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct PreviewParams {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

const _: () = assert!(std::mem::size_of::<HorizontalParams>().is_multiple_of(16));
const _: () = assert!(std::mem::size_of::<VerticalParams>().is_multiple_of(16));
const _: () = assert!(std::mem::size_of::<PreviewParams>().is_multiple_of(16));

struct CompiledShaders {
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

/// Pré-valida suporte real de hardware D3D11 + compilação/criação dos shaders
/// antes de abrir a captura WGC, evitando falhas tardias no 1º quadro.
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

/// Cria um frame `NV12` preto (BT.601 limited range: `Y = 16`, `UV = 128`).
pub(crate) fn make_black_nv12(width: u32, height: u32) -> Arc<Vec<u8>> {
    let y_len = width as usize * height as usize;
    let total = nv12_frame_bytes(width, height);
    let mut data = vec![128u8; total];
    data[..y_len].fill(16);
    Arc::new(data)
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
}

impl GpuTexture2dSrv {
    fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        initial: Option<&[u8]>,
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
        Ok(Self {
            width,
            height,
            tex,
            srv,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HorizontalRenderKey {
    src_gen: u64,
    src_w: u32,
    src_h: u32,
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

struct Nv12OutputTarget {
    width: u32,
    height: u32,
    y_tex: ID3D11Texture2D,
    y_uav: ID3D11UnorderedAccessView,
    y_srv: ID3D11ShaderResourceView,
    y_staging: ID3D11Texture2D,
    uv_tex: ID3D11Texture2D,
    uv_uav: ID3D11UnorderedAccessView,
    uv_srv: ID3D11ShaderResourceView,
    uv_staging: ID3D11Texture2D,
    nv12_ring: Vec<Arc<Vec<u8>>>,
    last_frame: Option<(u64, Arc<Vec<u8>>)>,
}

impl Nv12OutputTarget {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let uv_w = width / 2;
        let uv_h = height / 2;
        let (y_tex, y_uav, y_srv, y_staging) =
            create_uav_srv_staging_pair(device, width, height, DXGI_FORMAT_R8_UNORM)?;
        let (uv_tex, uv_uav, uv_srv, uv_staging) =
            create_uav_srv_staging_pair(device, uv_w, uv_h, DXGI_FORMAT_R8G8_UNORM)?;
        Ok(Self {
            width,
            height,
            y_tex,
            y_uav,
            y_srv,
            y_staging,
            uv_tex,
            uv_uav,
            uv_srv,
            uv_staging,
            nv12_ring: Vec::with_capacity(4),
            last_frame: None,
        })
    }

    fn take_nv12_buf(&mut self) -> Vec<u8> {
        let total = nv12_frame_bytes(self.width, self.height);
        for idx in 0..self.nv12_ring.len() {
            if Arc::strong_count(&self.nv12_ring[idx]) == 1 {
                let slot = self.nv12_ring.swap_remove(idx);
                if let Ok(mut vec) = Arc::try_unwrap(slot) {
                    vec.resize(total, 0);
                    return vec;
                }
            }
        }
        vec![0u8; total]
    }

    fn readback_nv12(&mut self, context: &ID3D11DeviceContext) -> Result<(u64, Arc<Vec<u8>>)> {
        let y_len = self.width as usize * self.height as usize;
        let uv_w = self.width as usize / 2;
        let uv_h = self.height as usize / 2;
        let uv_row_bytes = uv_w * 2;
        let total = nv12_frame_bytes(self.width, self.height);

        // SAFETY: texturas compatíveis em formato e dimensão.
        unsafe {
            context.CopyResource(&self.y_staging, &self.y_tex);
            context.CopyResource(&self.uv_staging, &self.uv_tex);
        }

        let mut buf = self.take_nv12_buf();
        buf.resize(total, 0);

        {
            let mapped_y = MappedRead::map(context, &self.y_staging)?;
            mapped_y.copy_rows_into(
                self.width as usize,
                self.height as usize,
                &mut buf[..y_len],
            )?;
        }
        {
            let mapped_uv = MappedRead::map(context, &self.uv_staging)?;
            mapped_uv.copy_rows_into(uv_row_bytes, uv_h, &mut buf[y_len..total])?;
        }

        let arc = Arc::new(buf);
        if self.nv12_ring.len() < 4 {
            self.nv12_ring.push(arc.clone());
        }
        let gen_id = Frame::next_generation();
        self.last_frame = Some((gen_id, arc.clone()));
        Ok((gen_id, arc))
    }
}

struct PreviewTarget {
    width: u32,
    height: u32,
    rgba_tex: ID3D11Texture2D,
    rgba_uav: ID3D11UnorderedAccessView,
    rgba_staging: ID3D11Texture2D,
    rgba_scratch: Vec<u8>,
}

impl PreviewTarget {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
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
        let rgba_staging = create_staging_read(device, width, height, DXGI_FORMAT_R8G8B8A8_UNORM)?;
        Ok(Self {
            width,
            height,
            rgba_tex,
            rgba_uav,
            rgba_staging,
            rgba_scratch: vec![0u8; width as usize * height as usize * 4],
        })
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

fn create_uav_srv_staging_pair(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<(
    ID3D11Texture2D,
    ID3D11UnorderedAccessView,
    ID3D11ShaderResourceView,
    ID3D11Texture2D,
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

    let staging = create_staging_read(device, width, height, format)?;
    Ok((tex, uav, srv, staging))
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
pub(crate) enum PreviewBranch {
    Horizontal,
    Vertical,
}

/// Compositor D3D11 persistente ligado ao device/context da sessão WGC.
pub(crate) struct D3D11GpuCompositor {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    cs_horizontal: ID3D11ComputeShader,
    cs_vertical: ID3D11ComputeShader,
    cs_preview: ID3D11ComputeShader,
    linear_sampler: ID3D11SamplerState,
    cb_horizontal: ID3D11Buffer,
    cb_vertical: ID3D11Buffer,
    cb_preview: ID3D11Buffer,
    dummy_tex: GpuTexture2dSrv,
    src_tex: Option<GpuTexture2dSrv>,
    src_gen: u64,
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
        let bytecode = compiled_shaders().map_err(|msg| anyhow!("{msg}"))?;

        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            // SAFETY: habilita proteção multithread nativa no immediate context
            // compartilhado entre WGC e thread pacer.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let mut cs_horizontal = None;
        let mut cs_vertical = None;
        let mut cs_preview = None;
        // SAFETY: bytecodes DXBC foram validados por `D3DCompile`.
        unsafe {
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
            cs_horizontal,
            cs_vertical,
            cs_preview,
            linear_sampler,
            cb_horizontal,
            cb_vertical,
            cb_preview,
            dummy_tex,
            src_tex: None,
            src_gen: 0,
            cam_tex: None,
            img_tex: None,
            h_target: None,
            h_last_key: None,
            v_target: None,
            v_last_key: None,
            preview_target: None,
        })
    }

    pub(crate) fn source_size(&self) -> Option<(u32, u32)> {
        self.src_tex.as_ref().map(|t| (t.width, t.height))
    }

    /// Copia diretamente a textura BGRA capturada pelo WGC dentro da VRAM.
    pub(crate) fn ingest_wgc_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> Result<()> {
        if width == 0 || height == 0 {
            bail!("dimensão de textura WGC inválida: {width}x{height}");
        }
        let needs_recreate = self
            .src_tex
            .as_ref()
            .is_none_or(|t| t.width != width || t.height != height);
        if needs_recreate {
            self.src_tex = Some(GpuTexture2dSrv::new(
                &self.device,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                None,
            )?);
        }
        if let Some(src) = &self.src_tex {
            // SAFETY: ambas as texturas são `BGRA8` com exatamente `width × height`.
            unsafe {
                self.context.CopyResource(&src.tex, texture);
            }
            self.src_gen = Frame::next_generation();
        }
        Ok(())
    }

    /// Envia um frame BGRA em RAM para a textura de origem (usado em testes ou
    /// retomada rara a partir de cache de janela minimizada).
    #[allow(dead_code)]
    pub(crate) fn upload_src_bgra(&mut self, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
        let needed = Frame::frame_bytes(width, height);
        if width == 0 || height == 0 || bgra.len() < needed {
            bail!("buffer BGRA inválido para upload GPU");
        }
        let needs_recreate = self
            .src_tex
            .as_ref()
            .is_none_or(|t| t.width != width || t.height != height);
        if needs_recreate {
            self.src_tex = Some(GpuTexture2dSrv::new(
                &self.device,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                Some(&bgra[..needed]),
            )?);
        } else if let Some(src) = &self.src_tex {
            // SAFETY: dimensões e formato conferem com `bgra[..needed]`.
            unsafe {
                self.context.UpdateSubresource(
                    &src.tex,
                    0,
                    None,
                    bgra.as_ptr().cast::<c_void>(),
                    width * 4,
                    0,
                );
            }
        }
        self.src_gen = Frame::next_generation();
        Ok(())
    }

    /// Extrai um snapshot BGRA da textura residente (somente em transição rara
    /// de minimização/encerramento de janela para o `WINDOW_FRAME_CACHE`).
    pub(crate) fn snapshot_src_bgra(&self) -> Option<(u32, u32, Vec<u8>)> {
        let src = self.src_tex.as_ref()?;
        let staging = create_staging_read(
            &self.device,
            src.width,
            src.height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        )
        .ok()?;
        // SAFETY: dimensões e formato idênticos a `src.tex`.
        unsafe {
            self.context.CopyResource(&staging, &src.tex);
        }
        let mut out = vec![0u8; Frame::frame_bytes(src.width, src.height)];
        let mapped = MappedRead::map(&self.context, &staging).ok()?;
        mapped
            .copy_rows_into(src.width as usize * 4, src.height as usize, &mut out)
            .ok()?;
        Some((src.width, src.height, out))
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
            let tex = GpuTexture2dSrv::new(
                &self.device,
                cam.width,
                cam.height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                Some(&cam.data[..needed]),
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
            let tex = GpuTexture2dSrv::new(
                &self.device,
                img.width,
                img.height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                Some(&img.data[..needed]),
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

    /// Renderiza o quadro horizontal em `NV12` diretamente na GPU.
    /// Retorna `(generation, arc_nv12, re_rendered)`.
    pub(crate) fn render_horizontal_nv12(
        &mut self,
        out_w: u32,
        out_h: u32,
        overlay: &CameraOverlay,
        camera: Option<&CameraFrame>,
    ) -> Result<(u64, Arc<Vec<u8>>, bool)> {
        if out_w < 2 || out_h < 2 || !out_w.is_multiple_of(2) || !out_h.is_multiple_of(2) {
            bail!("saída horizontal GPU requer dimensões pares: {out_w}x{out_h}");
        }
        let (src_w, src_h) = self
            .source_size()
            .ok_or_else(|| anyhow!("sem textura de origem carregada na GPU"))?;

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
            src_gen: self.src_gen,
            src_w,
            src_h,
            cam_gen,
            pip_enabled: pip_rect.is_some(),
            pip_rect,
            pip_radius_bits: pip_radius.to_bits(),
        };

        if self.h_last_key == Some(key)
            && let Some(target) = &self.h_target
            && target.width == out_w
            && target.height == out_h
            && let Some((gen_id, arc)) = &target.last_frame
        {
            return Ok((*gen_id, arc.clone(), false));
        }

        if pip_rect.is_some() {
            self.ensure_camera_texture(camera)?;
        }
        let needs_target = self
            .h_target
            .as_ref()
            .is_none_or(|t| t.width != out_w || t.height != out_h);
        if needs_target {
            self.h_target = Some(Nv12OutputTarget::new(&self.device, out_w, out_h)?);
        }

        let params = HorizontalParams {
            out_w,
            out_h,
            src_w,
            src_h,
            pip_enabled: u32::from(pip_rect.is_some()),
            pip_x: pip_rect.map_or(0, |r| r.x),
            pip_y: pip_rect.map_or(0, |r| r.y),
            pip_w: pip_rect.map_or(0, |r| r.width),
            pip_h: pip_rect.map_or(0, |r| r.height),
            cam_w: camera.map_or(0, |c| c.width),
            cam_h: camera.map_or(0, |c| c.height),
            _pad0: 0,
            pip_radius,
            _pad1: [0.0; 3],
        };
        update_constant_buffer(&self.context, &self.cb_horizontal, &params);

        let src_srv = self
            .src_tex
            .as_ref()
            .map(|t| t.srv.clone())
            .ok_or_else(|| anyhow!("SRV de origem ausente"))?;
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

        let (gen_id, arc) = target.readback_nv12(&self.context)?;
        self.h_last_key = Some(key);
        Ok((gen_id, arc, true))
    }

    /// Renderiza o quadro vertical (9:16) em `NV12` diretamente na GPU.
    /// Retorna `(generation, arc_nv12, re_rendered)`.
    pub(crate) fn render_vertical_nv12(
        &mut self,
        out_w: u32,
        out_h: u32,
        spec: GpuVerticalSpec<'_>,
    ) -> Result<(u64, Arc<Vec<u8>>, bool)> {
        if out_w < 2 || out_h < 2 || !out_w.is_multiple_of(2) || !out_h.is_multiple_of(2) {
            bail!("saída vertical GPU requer dimensões pares: {out_w}x{out_h}");
        }
        let (src_w, src_h) = self
            .source_size()
            .ok_or_else(|| anyhow!("sem textura de origem carregada na GPU"))?;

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
                VerticalPipStyle::Floating => unreachable!(),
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
            src_gen: self.src_gen,
            src_w,
            src_h,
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

        if self.v_last_key == Some(key)
            && let Some(target) = &self.v_target
            && target.width == out_w
            && target.height == out_h
            && let Some((gen_id, arc)) = &target.last_frame
        {
            return Ok((*gen_id, arc.clone(), false));
        }

        if panel_kind == 1 || pip_rect.is_some() {
            self.ensure_camera_texture(spec.camera)?;
        }
        if panel_kind == 2 {
            self.ensure_image_texture(spec.split_image)?;
        }

        let needs_target = self
            .v_target
            .as_ref()
            .is_none_or(|t| t.width != out_w || t.height != out_h);
        if needs_target {
            self.v_target = Some(Nv12OutputTarget::new(&self.device, out_w, out_h)?);
        }

        let params = VerticalParams {
            out_w,
            out_h,
            src_w,
            src_h,
            crop_x: spec.crop.x,
            crop_y: spec.crop.y,
            crop_w: spec.crop.width,
            crop_h: spec.crop.height,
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
            _pad3: [0; 4],
        };
        update_constant_buffer(&self.context, &self.cb_vertical, &params);

        let src_srv = self
            .src_tex
            .as_ref()
            .map(|t| t.srv.clone())
            .ok_or_else(|| anyhow!("SRV de origem ausente"))?;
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

        let (gen_id, arc) = target.readback_nv12(&self.context)?;
        self.v_last_key = Some(key);
        Ok((gen_id, arc, true))
    }

    /// Converte o último alvo NV12 da GPU diretamente para RGBA reduzido para a UI.
    pub(crate) fn render_preview_rgba(
        &mut self,
        branch: PreviewBranch,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<&[u8]> {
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
            self.preview_target = Some(PreviewTarget::new(&self.device, dst_w, dst_h)?);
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

        // SAFETY: `rgba_staging` tem mesmo formato e dimensão que `rgba_tex`.
        unsafe {
            self.context
                .CopyResource(&ptarget.rgba_staging, &ptarget.rgba_tex);
        }
        let mapped = MappedRead::map(&self.context, &ptarget.rgba_staging)?;
        mapped.copy_rows_into(
            dst_w as usize * 4,
            dst_h as usize,
            &mut ptarget.rgba_scratch,
        )?;
        Ok(&ptarget.rgba_scratch)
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

        // 1. Horizontal sem PiP: compara Y/U/V contra conversão CPU BT.601 (±2).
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
}

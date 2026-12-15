//! Operações de imagem em planos `f32` (`0.0..=1.0`) para segmentação sem
//! alocações por quadro.
//!
//! Baseado na arquitetura de `Mumcord/bgmatte` (`src/ops.rs`), adaptado para
//! frames BGRA nativos do DeskRec.

/// Divisão exata por 255 com arredondamento ao inteiro mais próximo sem instrução `DIV`.
///
/// Válida para qualquer `value <= 65_535` (cobre todos os produtos `0..=255 × 0..=255`).
#[inline(always)]
pub(crate) fn div_255(value: u32) -> u8 {
    let rounded = value + 128;
    ((rounded + (rounded >> 8)) >> 8) as u8
}

/// Multiplica um canal `0..=255` por um alpha `0..=255` dividindo por 255 sem `DIV`.
#[inline(always)]
pub(crate) fn mul_div_255(channel: u32, alpha: u32) -> u8 {
    div_255(channel * alpha)
}

/// Reduz um quadro BGRA `src_w × src_h` para `dst_w × dst_h` (usado no modo PiP).
///
/// Quando a redução é exata de 2× em ambos os eixos (ex.: `1280×720 → 640×360`),
/// aplica média de bloco 2×2 sem alocações; nos demais casos usa vizinhança mais próxima.
pub fn downscale_bgra(
    (src_w, src_h): (u32, u32),
    src: &[u8],
    (dst_w, dst_h): (u32, u32),
    dst: &mut [u8],
) {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return;
    }
    let src_stride = sw * 4;
    let dst_stride = dw * 4;
    if src.len() < src_stride * sh || dst.len() < dst_stride * dh {
        return;
    }

    if sw == dw * 2 && sh == dh * 2 {
        for y in 0..dh {
            let r0 = &src[(y * 2) * src_stride..][..src_stride];
            let r1 = &src[(y * 2 + 1) * src_stride..][..src_stride];
            let (p0, _) = r0.as_chunks::<4>();
            let (p1, _) = r1.as_chunks::<4>();
            let (out_px, _) = dst[y * dst_stride..][..dst_stride].as_chunks_mut::<4>();
            for (x, out) in out_px.iter_mut().enumerate() {
                let sx = x * 2;
                let a = p0[sx];
                let b = p0[sx + 1];
                let c = p1[sx];
                let d = p1[sx + 1];
                *out = [
                    ((u16::from(a[0]) + u16::from(b[0]) + u16::from(c[0]) + u16::from(d[0]) + 2)
                        >> 2) as u8,
                    ((u16::from(a[1]) + u16::from(b[1]) + u16::from(c[1]) + u16::from(d[1]) + 2)
                        >> 2) as u8,
                    ((u16::from(a[2]) + u16::from(b[2]) + u16::from(c[2]) + u16::from(d[2]) + 2)
                        >> 2) as u8,
                    255,
                ];
            }
        }
        return;
    }

    for y in 0..dh {
        let sy = y * sh / dh;
        let (src_px, _) = src[sy * src_stride..][..src_stride].as_chunks::<4>();
        let (out_px, _) = dst[y * dst_stride..][..dst_stride].as_chunks_mut::<4>();
        for (x, out) in out_px.iter_mut().enumerate() {
            let sx = x * sw / dw;
            *out = src_px[sx];
        }
    }
}

/// Plano em resolução reduzida a ser ampliado por `factor` (2, 4 ou 8).
#[derive(Debug, Clone, Copy)]
pub struct Grid {
    pub w: usize,
    pub h: usize,
    pub factor: usize,
}

/// Reduz blocos 4×4 do frame BGRA para planos em 1/4 da resolução: luminância
/// BT.601 (`y4`) e canais RGB (`r4`, `g4`, `b4`), todos em `0.0..=1.0`.
#[allow(clippy::too_many_arguments)]
pub fn downsample_bgra4(
    bgra: &[u8],
    width: usize,
    height: usize,
    y4: &mut [f32],
    r4: &mut [f32],
    g4: &mut [f32],
    b4: &mut [f32],
) {
    let (ow, oh) = (width / 4, height / 4);
    if ow == 0 || oh == 0 {
        return;
    }
    let stride = width * 4;
    if bgra.len() < stride * height
        || y4.len() < ow * oh
        || r4.len() < ow * oh
        || g4.len() < ow * oh
        || b4.len() < ow * oh
    {
        return;
    }

    const INV_BLOCK: f32 = 1.0 / (16.0 * 255.0);

    for oy in 0..oh {
        let rows = [
            &bgra[(oy * 4) * stride..][..stride],
            &bgra[(oy * 4 + 1) * stride..][..stride],
            &bgra[(oy * 4 + 2) * stride..][..stride],
            &bgra[(oy * 4 + 3) * stride..][..stride],
        ];
        let row_offset = oy * ow;
        for ox in 0..ow {
            let x_byte = ox * 16;
            let mut sum_b = 0u32;
            let mut sum_g = 0u32;
            let mut sum_r = 0u32;
            for row in rows {
                let block = &row[x_byte..x_byte + 16];
                let (px, _) = block.as_chunks::<4>();
                for p in px {
                    sum_b += u32::from(p[0]);
                    sum_g += u32::from(p[1]);
                    sum_r += u32::from(p[2]);
                }
            }
            let r = sum_r as f32 * INV_BLOCK;
            let g = sum_g as f32 * INV_BLOCK;
            let b = sum_b as f32 * INV_BLOCK;
            let idx = row_offset + ox;
            r4[idx] = r;
            g4[idx] = g;
            b4[idx] = b;
            y4[idx] = 0.299 * r + 0.587 * g + 0.114 * b;
        }
    }
}

/// Reduz um plano `width × height` pela metade (média de blocos 2×2).
pub fn downsample2(src: &[f32], width: usize, height: usize, out: &mut [f32]) {
    let (ow, oh) = (width / 2, height / 2);
    if ow == 0 || oh == 0 || src.len() < width * height || out.len() < ow * oh {
        return;
    }
    for oy in 0..oh {
        let r0 = &src[(oy * 2) * width..][..width];
        let r1 = &src[(oy * 2 + 1) * width..][..width];
        for ox in 0..ow {
            let x = ox * 2;
            out[oy * ow + ox] = (r0[x] + r0[x + 1] + r1[x] + r1[x + 1]) * 0.25;
        }
    }
}

/// Pré-computa os índices e pesos horizontais `(x0, x1, fx)` para reamostragem bilinear.
pub fn build_resize_table(src_len: usize, dst_len: usize) -> Vec<(usize, usize, f32)> {
    if src_len == 0 || dst_len == 0 {
        return Vec::new();
    }
    let step = src_len as f32 / dst_len as f32;
    (0..dst_len).map(|o| sample_pos(o, step, src_len)).collect()
}

/// Redimensionamento bilinear alinhado ao centro dos pixels.
pub fn resize_bilinear(src: &[f32], sw: usize, sh: usize, out: &mut [f32], dw: usize, dh: usize) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return;
    }
    let x_table = build_resize_table(sw, dw);
    resize_bilinear_with_table(src, (sw, sh), out, (dw, dh), &x_table);
}

/// Redimensionamento bilinear com tabela horizontal pré-computada.
pub fn resize_bilinear_with_table(
    src: &[f32],
    (sw, sh): (usize, usize),
    out: &mut [f32],
    (dw, dh): (usize, usize),
    x_table: &[(usize, usize, f32)],
) {
    if sw == 0
        || sh == 0
        || dw == 0
        || dh == 0
        || x_table.len() < dw
        || src.len() < sw * sh
        || out.len() < dw * dh
    {
        return;
    }
    let x_table = &x_table[..dw];
    let sy = sh as f32 / dh as f32;
    for oy in 0..dh {
        let (y0, y1, fy) = sample_pos(oy, sy, sh);
        let r0 = &src[y0 * sw..][..sw];
        let r1 = &src[y1 * sw..][..sw];
        let dst = &mut out[oy * dw..][..dw];
        for (d, &(x0, x1, fx)) in dst.iter_mut().zip(x_table) {
            let top = r0[x0] + (r0[x1] - r0[x0]) * fx;
            let bottom = r1[x0] + (r1[x1] - r1[x0]) * fx;
            *d = top + (bottom - top) * fy;
        }
    }
}

/// Reamostra 3 planos `(R, G, B)` para saída planar contígua (`3 × dw × dh`)
/// compartilhando o cálculo de coordenadas horizontais e verticais.
pub fn resize_rgb_bilinear(
    (r_src, g_src, b_src): (&[f32], &[f32], &[f32]),
    (sw, sh): (usize, usize),
    rgb_out: &mut [f32],
    (dw, dh): (usize, usize),
    x_table: &[(usize, usize, f32)],
) {
    let src_n = sw * sh;
    let dst_n = dw * dh;
    if sw == 0
        || sh == 0
        || dw == 0
        || dh == 0
        || x_table.len() < dw
        || r_src.len() < src_n
        || g_src.len() < src_n
        || b_src.len() < src_n
        || rgb_out.len() < 3 * dst_n
    {
        return;
    }
    let x_table = &x_table[..dw];
    let (r_out, rest) = rgb_out.split_at_mut(dst_n);
    let (g_out, b_out) = rest.split_at_mut(dst_n);
    let b_out = &mut b_out[..dst_n];
    let sy = sh as f32 / dh as f32;

    for oy in 0..dh {
        let (y0, y1, fy) = sample_pos(oy, sy, sh);
        let y0_off = y0 * sw;
        let y1_off = y1 * sw;
        let (r0, r1) = (&r_src[y0_off..][..sw], &r_src[y1_off..][..sw]);
        let (g0, g1) = (&g_src[y0_off..][..sw], &g_src[y1_off..][..sw]);
        let (b0, b1) = (&b_src[y0_off..][..sw], &b_src[y1_off..][..sw]);
        let row_off = oy * dw;
        let r_dst = &mut r_out[row_off..][..dw];
        let g_dst = &mut g_out[row_off..][..dw];
        let b_dst = &mut b_out[row_off..][..dw];

        for (ox, &(x0, x1, fx)) in x_table.iter().enumerate() {
            let rt = r0[x0] + (r0[x1] - r0[x0]) * fx;
            let rb = r1[x0] + (r1[x1] - r1[x0]) * fx;
            r_dst[ox] = rt + (rb - rt) * fy;

            let gt = g0[x0] + (g0[x1] - g0[x0]) * fx;
            let gb = g1[x0] + (g1[x1] - g1[x0]) * fx;
            g_dst[ox] = gt + (gb - gt) * fy;

            let bt = b0[x0] + (b0[x1] - b0[x0]) * fx;
            let bb = b1[x0] + (b1[x1] - b1[x0]) * fx;
            b_dst[ox] = bt + (bb - bt) * fy;
        }
    }
}

#[inline]
fn sample_pos(o: usize, step: f32, len: usize) -> (usize, usize, f32) {
    let pos = ((o as f32 + 0.5) * step - 0.5).max(0.0);
    let i0 = (pos as usize).min(len - 1);
    let i1 = (i0 + 1).min(len - 1);
    (i0, i1, pos - i0 as f32)
}

/// Média em janela `(2r + 1)²` com somas deslizantes O(1) por pixel.
pub fn box_filter(src: &[f32], w: usize, h: usize, r: usize, tmp: &mut [f32], out: &mut [f32]) {
    if w == 0 || h == 0 || src.len() < w * h || tmp.len() < w * h || out.len() < w * h {
        return;
    }
    let full_window = w > 2 * r + 1;
    let inv_full = 1.0 / (2 * r + 1) as f32;
    for y in 0..h {
        let row = &src[y * w..][..w];
        let dst = &mut tmp[y * w..][..w];
        let mut sum: f32 = row[..r.min(w - 1) + 1].iter().sum();
        if full_window {
            for x in 0..r {
                let count = x + r + 1;
                dst[x] = sum / count as f32;
                sum += row[x + r + 1];
            }
            for x in r..w - r - 1 {
                dst[x] = sum * inv_full;
                sum += row[x + r + 1] - row[x - r];
            }
            for x in w - r - 1..w {
                let count = (x + r + 1).min(w) - (x - r);
                dst[x] = sum / count as f32;
                if x + r + 1 < w {
                    sum += row[x + r + 1];
                }
                sum -= row[x - r];
            }
        } else {
            for x in 0..w {
                let count = (x + r + 1).min(w) - x.saturating_sub(r);
                dst[x] = sum / count as f32;
                if x + r + 1 < w {
                    sum += row[x + r + 1];
                }
                if x >= r {
                    sum -= row[x - r];
                }
            }
        }
    }

    let first = &mut out[..w];
    first.fill(0.0);
    for y in 0..=r.min(h - 1) {
        for (s, t) in first.iter_mut().zip(&tmp[y * w..][..w]) {
            *s += t;
        }
    }
    for y in 1..h {
        let (done, todo) = out.split_at_mut(y * w);
        let prev = &done[(y - 1) * w..];
        let cur = &mut todo[..w];
        cur.copy_from_slice(prev);
        if y + r < h {
            for (c, t) in cur.iter_mut().zip(&tmp[(y + r) * w..][..w]) {
                *c += t;
            }
        }
        if y > r {
            for (c, t) in cur.iter_mut().zip(&tmp[(y - r - 1) * w..][..w]) {
                *c -= t;
            }
        }
    }
    for y in 0..h {
        let inv = 1.0 / ((y + r + 1).min(h) - y.saturating_sub(r)) as f32;
        for v in &mut out[y * w..][..w] {
            *v *= inv;
        }
    }
}

/// Mínimo e máximo em vizinhança 3×3 com bordas estendidas.
pub fn min_max_3x3(
    lo_in: &[f32],
    hi_in: &[f32],
    (w, h): (usize, usize),
    (tmp_lo, tmp_hi): (&mut [f32], &mut [f32]),
    (lo_out, hi_out): (&mut [f32], &mut [f32]),
) {
    if w == 0 || h == 0 {
        return;
    }
    for y in 0..h {
        let i = y * w;
        for x in 0..w {
            let (a, b) = (x.saturating_sub(1), (x + 1).min(w - 1));
            tmp_lo[i + x] = lo_in[i + a].min(lo_in[i + x]).min(lo_in[i + b]);
            tmp_hi[i + x] = hi_in[i + a].max(hi_in[i + x]).max(hi_in[i + b]);
        }
    }
    for y in 0..h {
        let (a, b) = (y.saturating_sub(1) * w, (y + 1).min(h - 1) * w);
        let c = y * w;
        for x in 0..w {
            lo_out[c + x] = tmp_lo[a + x].min(tmp_lo[c + x]).min(tmp_lo[b + x]);
            hi_out[c + x] = tmp_hi[a + x].max(tmp_hi[c + x]).max(tmp_hi[b + x]);
        }
    }
}

/// Kernel gaussiano normalizado de raio `ceil(3σ)`.
pub fn gaussian_kernel(sigma: f32, kernel: &mut [f32]) -> usize {
    if kernel.is_empty() {
        return 0;
    }
    let radius = ((sigma * 3.0).ceil() as usize).min((kernel.len() - 1) / 2);
    let mut sum = 0.0;
    for (i, k) in kernel[..2 * radius + 1].iter_mut().enumerate() {
        let d = i as f32 - radius as f32;
        *k = (-(d * d) / (2.0 * sigma * sigma)).exp();
        sum += *k;
    }
    if sum > 0.0 {
        for k in &mut kernel[..2 * radius + 1] {
            *k /= sum;
        }
    }
    radius
}

/// Desfoque gaussiano separável com bordas estendidas.
pub fn gaussian_blur(
    src: &[f32],
    w: usize,
    h: usize,
    kernel: &[f32],
    radius: usize,
    tmp: &mut [f32],
    out: &mut [f32],
) {
    if w == 0
        || h == 0
        || kernel.len() < 2 * radius + 1
        || src.len() < w * h
        || tmp.len() < w * h
        || out.len() < w * h
    {
        return;
    }
    let kernel = &kernel[..2 * radius + 1];
    for y in 0..h {
        let row = &src[y * w..][..w];
        let dst = &mut tmp[y * w..][..w];
        if w > 2 * radius {
            let inner = &mut dst[radius..w - radius];
            inner.fill(0.0);
            for (k, &weight) in kernel.iter().enumerate() {
                for (d, s) in inner.iter_mut().zip(&row[k..k + w - 2 * radius]) {
                    *d += s * weight;
                }
            }
        }
        for x in (0..radius.min(w)).chain(w.saturating_sub(radius).max(radius.min(w))..w) {
            let mut acc = 0.0;
            for (k, weight) in kernel.iter().enumerate() {
                let sx = (x + k).saturating_sub(radius).min(w - 1);
                acc += row[sx] * weight;
            }
            dst[x] = acc;
        }
    }
    for y in 0..h {
        let dst = &mut out[y * w..][..w];
        dst.fill(0.0);
        for (k, &weight) in kernel.iter().enumerate() {
            let sy = (y + k).saturating_sub(radius).min(h - 1);
            for (d, s) in dst.iter_mut().zip(&tmp[sy * w..][..w]) {
                *d += s * weight;
            }
        }
    }
}

/// Reamostra o intervalo `x0..x1` da linha `y` de um plano reduzido usando a
/// mesma interpolação bilinear alinhada ao centro de [`resize_bilinear`].
pub fn upsample_row(
    plane: &[f32],
    grid: Grid,
    y: usize,
    (x0, x1): (usize, usize),
    line: &mut [f32],
    out: &mut [f32],
) {
    match grid.factor {
        2 => upsample_row_by::<2>(plane, grid, y, (x0, x1), line, out),
        4 => upsample_row_by::<4>(plane, grid, y, (x0, x1), line, out),
        _ => upsample_row_by::<8>(plane, grid, y, (x0, x1), line, out),
    }
}

const fn upsample_weights<const F: usize>() -> ([usize; F], [f32; F]) {
    let mut first = [0usize; F];
    let mut weight = [0.0f32; F];
    let mut k = 0;
    while k < F {
        let d = (k as f32 + 0.5) / F as f32 - 0.5;
        if d < 0.0 {
            first[k] = 0;
            weight[k] = 1.0 + d;
        } else {
            first[k] = 1;
            weight[k] = d;
        }
        k += 1;
    }
    (first, weight)
}

fn upsample_row_by<const F: usize>(
    plane: &[f32],
    grid: Grid,
    y: usize,
    (x0, x1): (usize, usize),
    line: &mut [f32],
    out: &mut [f32],
) {
    if x0 >= x1 || grid.w == 0 || grid.h == 0 || x1 > out.len() {
        return;
    }
    let lw = grid.w;
    let (r0, r1, fy) = sample_pos(y, 1.0 / F as f32, grid.h);
    let i0 = x0 / F;
    let i1 = (x1 - 1) / F;
    let needed = i1 + 3;
    if line.len() < needed || plane.len() < lw * grid.h {
        return;
    }
    let top = &plane[r0 * lw..][..lw];
    let bottom = &plane[r1 * lw..][..lw];
    for (j, l) in line.iter_mut().enumerate().take(needed).skip(i0) {
        let i = j.saturating_sub(1).min(lw - 1);
        *l = top[i] + (bottom[i] - top[i]) * fy;
    }

    let (first, weight) = const { upsample_weights::<F>() };
    let sample = |x: usize| {
        let j = x / F + first[x % F];
        let a = line[j];
        a + (line[j + 1] - a) * weight[x % F]
    };

    let head_end = x0.next_multiple_of(F).min(x1);
    let tail_start = (x1 / F * F).max(head_end);
    for (o, x) in out[x0..head_end].iter_mut().zip(x0..) {
        *o = sample(x);
    }
    let (blocks, _) = out[head_end..tail_start].as_chunks_mut::<F>();
    for (block, i) in blocks.iter_mut().zip(head_end / F..) {
        let (prev, own, next) = (line[i], line[i + 1], line[i + 2]);
        for (k, o) in block.iter_mut().enumerate() {
            *o = if first[k] == 0 {
                prev + (own - prev) * weight[k]
            } else {
                own + (next - own) * weight[k]
            };
        }
    }
    for (o, x) in out[tail_start..x1].iter_mut().zip(tail_start..) {
        *o = sample(x);
    }
}

/// Amplia um plano empacotado `[B, G, R]` (já escalado em `0.0..=255.0`) direto
/// para pixels BGRA opacos no intervalo `x0..x1` em uma única passada.
pub fn upsample_bgr_row_to_bgra(
    plane: &[[f32; 3]],
    grid: Grid,
    y: usize,
    (x0, x1): (usize, usize),
    line: &mut [[f32; 3]],
    out: &mut [[u8; 4]],
) {
    match grid.factor {
        2 => upsample_bgr_to_bgra_by::<2>(plane, grid, y, (x0, x1), line, out),
        4 => upsample_bgr_to_bgra_by::<4>(plane, grid, y, (x0, x1), line, out),
        _ => upsample_bgr_to_bgra_by::<8>(plane, grid, y, (x0, x1), line, out),
    }
}

/// Amplia um plano empacotado `[B, G, R]` (escalado em `0.0..=255.0`) para um
/// buffer de linha `[f32; 3]` em uma única passada (para pixels `MIXED` no `Blur`).
pub fn upsample_bgr_row(
    plane: &[[f32; 3]],
    grid: Grid,
    y: usize,
    (x0, x1): (usize, usize),
    line: &mut [[f32; 3]],
    out: &mut [[f32; 3]],
) {
    match grid.factor {
        2 => upsample_bgr_row_by::<2>(plane, grid, y, (x0, x1), line, out),
        4 => upsample_bgr_row_by::<4>(plane, grid, y, (x0, x1), line, out),
        _ => upsample_bgr_row_by::<8>(plane, grid, y, (x0, x1), line, out),
    }
}

#[inline(always)]
fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

#[inline(always)]
fn bgr_to_bgra_u8(c: [f32; 3]) -> [u8; 4] {
    [
        (c[0] + 0.5).clamp(0.0, 255.0) as u8,
        (c[1] + 0.5).clamp(0.0, 255.0) as u8,
        (c[2] + 0.5).clamp(0.0, 255.0) as u8,
        255,
    ]
}

fn fill_bgr_vertical_line<const F: usize>(
    plane: &[[f32; 3]],
    grid: Grid,
    y: usize,
    (x0, x1): (usize, usize),
    line: &mut [[f32; 3]],
) -> bool {
    if x0 >= x1 || grid.w == 0 || grid.h == 0 {
        return false;
    }
    let lw = grid.w;
    let (r0, r1, fy) = sample_pos(y, 1.0 / F as f32, grid.h);
    let i0 = x0 / F;
    let i1 = (x1 - 1) / F;
    let needed = i1 + 3;
    if line.len() < needed || plane.len() < lw * grid.h {
        return false;
    }
    let top = &plane[r0 * lw..][..lw];
    let bottom = &plane[r1 * lw..][..lw];
    for (j, l) in line.iter_mut().enumerate().take(needed).skip(i0) {
        let i = j.saturating_sub(1).min(lw - 1);
        *l = lerp3(top[i], bottom[i], fy);
    }
    true
}

fn upsample_bgr_to_bgra_by<const F: usize>(
    plane: &[[f32; 3]],
    grid: Grid,
    y: usize,
    (x0, x1): (usize, usize),
    line: &mut [[f32; 3]],
    out: &mut [[u8; 4]],
) {
    if x1 > out.len() || !fill_bgr_vertical_line::<F>(plane, grid, y, (x0, x1), line) {
        return;
    }
    let (first, weight) = const { upsample_weights::<F>() };
    let sample = |x: usize| {
        let j = x / F + first[x % F];
        bgr_to_bgra_u8(lerp3(line[j], line[j + 1], weight[x % F]))
    };

    let head_end = x0.next_multiple_of(F).min(x1);
    let tail_start = (x1 / F * F).max(head_end);
    for (o, x) in out[x0..head_end].iter_mut().zip(x0..) {
        *o = sample(x);
    }
    let (blocks, _) = out[head_end..tail_start].as_chunks_mut::<F>();
    for (block, i) in blocks.iter_mut().zip(head_end / F..) {
        let (prev, own, next) = (line[i], line[i + 1], line[i + 2]);
        for (k, o) in block.iter_mut().enumerate() {
            let c = if first[k] == 0 {
                lerp3(prev, own, weight[k])
            } else {
                lerp3(own, next, weight[k])
            };
            *o = bgr_to_bgra_u8(c);
        }
    }
    for (o, x) in out[tail_start..x1].iter_mut().zip(tail_start..) {
        *o = sample(x);
    }
}

fn upsample_bgr_row_by<const F: usize>(
    plane: &[[f32; 3]],
    grid: Grid,
    y: usize,
    (x0, x1): (usize, usize),
    line: &mut [[f32; 3]],
    out: &mut [[f32; 3]],
) {
    if x1 > out.len() || !fill_bgr_vertical_line::<F>(plane, grid, y, (x0, x1), line) {
        return;
    }
    let (first, weight) = const { upsample_weights::<F>() };
    let sample = |x: usize| {
        let j = x / F + first[x % F];
        lerp3(line[j], line[j + 1], weight[x % F])
    };

    let head_end = x0.next_multiple_of(F).min(x1);
    let tail_start = (x1 / F * F).max(head_end);
    for (o, x) in out[x0..head_end].iter_mut().zip(x0..) {
        *o = sample(x);
    }
    let (blocks, _) = out[head_end..tail_start].as_chunks_mut::<F>();
    for (block, i) in blocks.iter_mut().zip(head_end / F..) {
        let (prev, own, next) = (line[i], line[i + 1], line[i + 2]);
        for (k, o) in block.iter_mut().enumerate() {
            *o = if first[k] == 0 {
                lerp3(prev, own, weight[k])
            } else {
                lerp3(own, next, weight[k])
            };
        }
    }
    for (o, x) in out[tail_start..x1].iter_mut().zip(tail_start..) {
        *o = sample(x);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_filter_of_a_constant_is_the_constant() {
        let (w, h) = (9, 7);
        let src = vec![0.25f32; w * h];
        let mut tmp = vec![0.0; w * h];
        let mut out = vec![0.0; w * h];
        box_filter(&src, w, h, 3, &mut tmp, &mut out);
        assert!(out.iter().all(|v| (v - 0.25).abs() < 1e-6));
    }

    #[test]
    fn box_filter_averages_the_window() {
        let (w, h) = (5, 1);
        let src = [0.0, 0.0, 1.0, 0.0, 0.0];
        let mut tmp = [0.0; 5];
        let mut out = [0.0; 5];
        box_filter(&src, w, h, 1, &mut tmp, &mut out);
        let expected = [0.0, 1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0, 0.0];
        for (o, e) in out.iter().zip(expected) {
            assert!((o - e).abs() < 1e-6, "{out:?}");
        }
    }

    #[test]
    fn gaussian_blur_keeps_the_mean_and_spreads_a_spike() {
        let (w, h) = (21, 21);
        let mut src = vec![0.0f32; w * h];
        src[10 * w + 10] = 1.0;
        let mut kernel = [0.0; 33];
        let radius = gaussian_kernel(2.0, &mut kernel);
        let mut tmp = vec![0.0; w * h];
        let mut out = vec![0.0; w * h];
        gaussian_blur(&src, w, h, &kernel, radius, &mut tmp, &mut out);
        let sum: f32 = out.iter().sum();
        assert!((sum - 1.0).abs() < 1e-4);
        assert!(out[10 * w + 10] < 0.1 && out[10 * w + 12] > 0.0);
    }

    #[test]
    fn downsample_bgra4_averages_channels_and_computes_luma() {
        let (w, h) = (8, 4);
        let mut bgra = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                if x >= 4 {
                    bgra[idx] = 255; // B
                    bgra[idx + 1] = 255; // G
                    bgra[idx + 2] = 255; // R
                    bgra[idx + 3] = 255;
                } else {
                    bgra[idx + 2] = 255; // vermelho puro à esquerda
                    bgra[idx + 3] = 255;
                }
            }
        }
        let (mut y4, mut r4, mut g4, mut b4) = ([0.0; 2], [0.0; 2], [0.0; 2], [0.0; 2]);
        downsample_bgra4(&bgra, w, h, &mut y4, &mut r4, &mut g4, &mut b4);
        assert!((r4[0] - 1.0).abs() < 1e-6);
        assert!((g4[0] - 0.0).abs() < 1e-6);
        assert!((b4[0] - 0.0).abs() < 1e-6);
        assert!((y4[0] - 0.299).abs() < 1e-5);
        assert!((y4[1] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn upsampling_matches_bilinear_resize() {
        let (lw, lh) = (5, 3);
        let plane: Vec<f32> = (0..lw * lh).map(|i| (i * 7 % 11) as f32 / 10.0).collect();
        for factor in [2, 4, 8] {
            let (w, h) = (lw * factor, lh * factor);
            let mut expected = vec![0.0; w * h];
            resize_bilinear(&plane, lw, lh, &mut expected, w, h);
            let grid = Grid {
                w: lw,
                h: lh,
                factor,
            };
            let mut line = vec![0.0; lw + 3];
            for y in 0..h {
                let mut row = vec![0.0; w];
                upsample_row(&plane, grid, y, (0, w / 2 + 1), &mut line, &mut row);
                upsample_row(&plane, grid, y, (w / 2 + 1, w), &mut line, &mut row);
                for x in 0..w {
                    assert!(
                        (row[x] - expected[y * w + x]).abs() < 1e-5,
                        "{factor} {x},{y}"
                    );
                }
            }
        }
    }

    #[test]
    fn min_max_3x3_finds_extremes_with_clamped_borders() {
        let lo_in = [1.0, 2.0, 3.0, 0.5, 5.0, 6.0, 7.0, 8.0, 9.0];
        let hi_in = lo_in;
        let mut tmp_lo = [0.0; 9];
        let mut tmp_hi = [0.0; 9];
        let mut lo_out = [0.0; 9];
        let mut hi_out = [0.0; 9];
        min_max_3x3(
            &lo_in,
            &hi_in,
            (3, 3),
            (&mut tmp_lo, &mut tmp_hi),
            (&mut lo_out, &mut hi_out),
        );
        assert!((lo_out[4] - 0.5).abs() < 1e-6);
        assert!((hi_out[4] - 9.0).abs() < 1e-6);
        assert!((lo_out[0] - 0.5).abs() < 1e-6);
        assert!((hi_out[0] - 5.0).abs() < 1e-6);
    }

    #[test]
    fn resize_rgb_bilinear_matches_individual_channel_resizes() {
        let (sw, sh) = (10, 7);
        let (dw, dh) = (16, 12);
        let r: Vec<f32> = (0..sw * sh).map(|i| (i * 3 % 13) as f32 / 12.0).collect();
        let g: Vec<f32> = (0..sw * sh).map(|i| (i * 5 % 17) as f32 / 16.0).collect();
        let b: Vec<f32> = (0..sw * sh).map(|i| (i * 7 % 19) as f32 / 18.0).collect();

        let mut expected = vec![0.0; 3 * dw * dh];
        let (er, rest) = expected.split_at_mut(dw * dh);
        let (eg, eb) = rest.split_at_mut(dw * dh);
        resize_bilinear(&r, sw, sh, er, dw, dh);
        resize_bilinear(&g, sw, sh, eg, dw, dh);
        resize_bilinear(&b, sw, sh, eb, dw, dh);

        let table = build_resize_table(sw, dw);
        let mut fused = vec![0.0; 3 * dw * dh];
        resize_rgb_bilinear((&r, &g, &b), (sw, sh), &mut fused, (dw, dh), &table);

        for (i, (a, c)) in fused.iter().zip(&expected).enumerate() {
            assert!((a - c).abs() < 1e-6, "diferença no índice {i}: {a} != {c}");
        }
    }

    #[test]
    fn mul_div_255_is_exact_for_all_byte_pairs() {
        for v in 0..=255u32 {
            for a in 0..=255u32 {
                let exact = ((v * a + 127) / 255) as u8;
                assert_eq!(mul_div_255(v, a), exact, "v={v} a={a}");
            }
        }
    }

    #[test]
    fn packed_bgr_upsample_matches_scalar_channels() {
        let (lw, lh) = (6, 4);
        let r: Vec<f32> = (0..lw * lh).map(|i| (i * 11 % 17) as f32 / 16.0).collect();
        let g: Vec<f32> = (0..lw * lh).map(|i| (i * 7 % 13) as f32 / 12.0).collect();
        let b: Vec<f32> = (0..lw * lh).map(|i| (i * 5 % 19) as f32 / 18.0).collect();
        let packed: Vec<[f32; 3]> = (0..lw * lh)
            .map(|i| [b[i] * 255.0, g[i] * 255.0, r[i] * 255.0])
            .collect();
        let grid = Grid {
            w: lw,
            h: lh,
            factor: 8,
        };
        let (w, h) = (lw * 8, lh * 8);
        let mut line_s = vec![0.0; lw + 3];
        let mut line_p = vec![[0.0; 3]; lw + 3];
        let mut rb = vec![0.0; w];
        let mut rg = vec![0.0; w];
        let mut rr = vec![0.0; w];
        let mut bgra = vec![[0u8; 4]; w];
        for y in 0..h {
            upsample_row(&b, grid, y, (0, w), &mut line_s, &mut rb);
            upsample_row(&g, grid, y, (0, w), &mut line_s, &mut rg);
            upsample_row(&r, grid, y, (0, w), &mut line_s, &mut rr);
            upsample_bgr_row_to_bgra(&packed, grid, y, (0, w), &mut line_p, &mut bgra);
            for x in 0..w {
                assert!(bgra[x][0].abs_diff((rb[x] * 255.0 + 0.5).clamp(0.0, 255.0) as u8) <= 1);
                assert!(bgra[x][1].abs_diff((rg[x] * 255.0 + 0.5).clamp(0.0, 255.0) as u8) <= 1);
                assert!(bgra[x][2].abs_diff((rr[x] * 255.0 + 0.5).clamp(0.0, 255.0) as u8) <= 1);
                assert_eq!(bgra[x][3], 255);
            }
        }
    }

    #[test]
    fn downscale_bgra_handles_exact_half_and_arbitrary_ratio() {
        let mut src = vec![0u8; 4 * 2 * 4];
        let (pixels, _) = src.as_chunks_mut::<4>();
        for (i, px) in pixels.iter_mut().enumerate() {
            let v = if i % 4 < 2 { 40 } else { 200 };
            *px = [v, v, v, 255];
        }
        let mut half = vec![0u8; 2 * 4];
        downscale_bgra((4, 2), &src, (2, 1), &mut half);
        assert_eq!(&half[0..4], &[40, 40, 40, 255]);
        assert_eq!(&half[4..8], &[200, 200, 200, 255]);
    }
}

//! Conversão `BGRA8 → NV12` (BT.709 limited range) compatível com `swscale`.
//!
//! Reduz o tráfego no pipe do FFmpeg em 62,5% (`7,91 MiB → 2,97 MiB` em 1080p)
//! e elimina a conversão `BGRA → YUV420p/NV12` duplicada em CPU nos processos
//! FFmpeg durante a gravação simultânea.

/// Tamanho exato de um frame `NV12` empacotado (`width` e `height` pares).
#[inline]
pub const fn nv12_frame_bytes(width: u32, height: u32) -> usize {
    let pixels = width as usize * height as usize;
    pixels + pixels / 2
}

/// Converte um frame `BGRA` empacotado (`width × height`, dimensões pares) em
/// `NV12` (plano `Y` seguido por plano `UV` intercalado, BT.709 limited range).
///
/// Retorna `false` se as dimensões forem inválidas/ímpares ou os buffers curtos.
pub fn bgra_to_nv12(width: u32, height: u32, src_bgra: &[u8], dst_nv12: &mut [u8]) -> bool {
    if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return false;
    }
    let w = width as usize;
    let h = height as usize;
    let src_bytes = w * h * 4;
    let dst_bytes = w * h + (w * h) / 2;
    if src_bgra.len() < src_bytes || dst_nv12.len() < dst_bytes {
        return false;
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: guarda `is_x86_feature_detected!("avx2")` garante suporte
            // e os tamanhos mínimos de `src_bgra` e `dst_nv12` foram validados acima.
            unsafe {
                bgra_to_nv12_avx2(w, h, &src_bgra[..src_bytes], &mut dst_nv12[..dst_bytes]);
            }
            return true;
        }
    }

    bgra_to_nv12_scalar(w, h, &src_bgra[..src_bytes], &mut dst_nv12[..dst_bytes]);
    true
}

#[inline(always)]
fn rgb_to_y(b: i32, g: i32, r: i32) -> u8 {
    (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(0, 255) as u8
}

#[inline(always)]
fn rgb_to_uv(b: i32, g: i32, r: i32) -> (u8, u8) {
    let u = (((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
    let v = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
    (u, v)
}

#[inline]
fn y_row_scalar(src_row: &[u8], dst_y: &mut [u8]) {
    let (pixels, _) = src_row.as_chunks::<4>();
    for (out_y, px) in dst_y.iter_mut().zip(pixels) {
        *out_y = rgb_to_y(i32::from(px[0]), i32::from(px[1]), i32::from(px[2]));
    }
}

#[inline]
fn uv_pair_row_scalar(src_row0: &[u8], src_row1: &[u8], dst_uv: &mut [u8]) {
    let (p0, _) = src_row0.as_chunks::<4>();
    let (p1, _) = src_row1.as_chunks::<4>();
    let (uv_out, _) = dst_uv.as_chunks_mut::<2>();
    for (idx, uv) in uv_out.iter_mut().enumerate() {
        let x = idx * 2;
        let a = p0[x];
        let b = p0[x + 1];
        let c = p1[x];
        let d = p1[x + 1];
        let avg_b =
            (i32::from(a[0]) + i32::from(b[0]) + i32::from(c[0]) + i32::from(d[0]) + 2) >> 2;
        let avg_g =
            (i32::from(a[1]) + i32::from(b[1]) + i32::from(c[1]) + i32::from(d[1]) + 2) >> 2;
        let avg_r =
            (i32::from(a[2]) + i32::from(b[2]) + i32::from(c[2]) + i32::from(d[2]) + 2) >> 2;
        let (u, v) = rgb_to_uv(avg_b, avg_g, avg_r);
        *uv = [u, v];
    }
}

fn bgra_to_nv12_scalar(w: usize, h: usize, src: &[u8], dst: &mut [u8]) {
    let src_stride = w * 4;
    let y_len = w * h;
    let (y_plane, uv_plane) = dst.split_at_mut(y_len);

    for pair in 0..(h / 2) {
        let y0 = pair * 2;
        let row0 = &src[y0 * src_stride..(y0 + 1) * src_stride];
        let row1 = &src[(y0 + 1) * src_stride..(y0 + 2) * src_stride];

        y_row_scalar(row0, &mut y_plane[y0 * w..(y0 + 1) * w]);
        y_row_scalar(row1, &mut y_plane[(y0 + 1) * w..(y0 + 2) * w]);
        uv_pair_row_scalar(row0, row1, &mut uv_plane[pair * w..(pair + 1) * w]);
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn bgra_to_nv12_avx2(w: usize, h: usize, src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let src_stride = w * 4;
    let y_len = w * h;
    let (y_plane, uv_plane) = dst.split_at_mut(y_len);
    let simd_w = w & !7;

    let mask_b = _mm256_set1_epi32(0xFF);
    let c_y_b = _mm256_set1_epi32(16);
    let c_y_g = _mm256_set1_epi32(157);
    let c_y_r = _mm256_set1_epi32(47);
    let c_128 = _mm256_set1_epi32(128);
    let c_16 = _mm256_set1_epi32(16);

    // Pesos BT.709 para U e V (em 128-bit: 4 blocos 2×2 por iteração).
    let c_u_r = _mm_set1_epi32(-26);
    let c_u_g = _mm_set1_epi32(-86);
    let c_u_b = _mm_set1_epi32(112);
    let c_v_r = _mm_set1_epi32(112);
    let c_v_g = _mm_set1_epi32(-102);
    let c_v_b = _mm_set1_epi32(-10);
    let c_128_128 = _mm_set1_epi32(128);
    let c_2_128 = _mm_set1_epi32(2);
    let mask_ff_128 = _mm_set1_epi32(0xFF);

    let y_row_avx2 = |row: &[u8], out_y: &mut [u8]| {
        let mut x = 0;
        while x < simd_w {
            // SAFETY: `x + 8 <= simd_w <= w`, então `row[x*4..x*4+32]` está dentro do slice.
            let px = unsafe { _mm256_loadu_si256(row.as_ptr().add(x * 4).cast::<__m256i>()) };
            let b = _mm256_and_si256(px, mask_b);
            let g = _mm256_and_si256(_mm256_srli_epi32(px, 8), mask_b);
            let r = _mm256_and_si256(_mm256_srli_epi32(px, 16), mask_b);
            let y = _mm256_add_epi32(
                _mm256_srli_epi32(
                    _mm256_add_epi32(
                        _mm256_add_epi32(
                            _mm256_mullo_epi32(r, c_y_r),
                            _mm256_mullo_epi32(g, c_y_g),
                        ),
                        _mm256_add_epi32(_mm256_mullo_epi32(b, c_y_b), c_128),
                    ),
                    8,
                ),
                c_16,
            );
            let packed16 = _mm256_packs_epi32(y, y);
            let packed8 = _mm256_packus_epi16(packed16, packed16);
            let lo = _mm256_castsi256_si128(packed8);
            let hi = _mm256_extracti128_si256(packed8, 1);
            let low4 = _mm_cvtsi128_si32(lo);
            let high4 = _mm_cvtsi128_si32(hi);
            // SAFETY: `x + 8 <= simd_w <= w`, então há 8 bytes disponíveis em `out_y`.
            unsafe {
                std::ptr::write_unaligned(out_y.as_mut_ptr().add(x).cast::<i32>(), low4);
                std::ptr::write_unaligned(out_y.as_mut_ptr().add(x + 4).cast::<i32>(), high4);
            }
            x += 8;
        }
        if x < w {
            y_row_scalar(&row[x * 4..], &mut out_y[x..]);
        }
    };

    for pair in 0..(h / 2) {
        let y0 = pair * 2;
        let row0 = &src[y0 * src_stride..(y0 + 1) * src_stride];
        let row1 = &src[(y0 + 1) * src_stride..(y0 + 2) * src_stride];

        y_row_avx2(row0, &mut y_plane[y0 * w..(y0 + 1) * w]);
        y_row_avx2(row1, &mut y_plane[(y0 + 1) * w..(y0 + 2) * w]);

        let uv_out = &mut uv_plane[pair * w..(pair + 1) * w];
        let mut x = 0;
        while x < simd_w {
            // 8 pixels por linha = 4 pares horizontais → 4 pares (U, V) = 8 bytes.
            // SAFETY: `x + 8 <= simd_w <= w` garante leitura segura de 32 bytes em cada linha.
            let p0 = unsafe { _mm256_loadu_si256(row0.as_ptr().add(x * 4).cast::<__m256i>()) };
            let p1 = unsafe { _mm256_loadu_si256(row1.as_ptr().add(x * 4).cast::<__m256i>()) };

            let p0_lo = _mm256_castsi256_si128(p0);
            let p0_hi = _mm256_extracti128_si256(p0, 1);
            let p1_lo = _mm256_castsi256_si128(p1);
            let p1_hi = _mm256_extracti128_si256(p1, 1);

            let pair_avg_channel = |shift: i32| -> __m128i {
                let c0_lo = match shift {
                    0 => _mm_and_si128(p0_lo, mask_ff_128),
                    8 => _mm_and_si128(_mm_srli_epi32(p0_lo, 8), mask_ff_128),
                    _ => _mm_and_si128(_mm_srli_epi32(p0_lo, 16), mask_ff_128),
                };
                let c0_hi = match shift {
                    0 => _mm_and_si128(p0_hi, mask_ff_128),
                    8 => _mm_and_si128(_mm_srli_epi32(p0_hi, 8), mask_ff_128),
                    _ => _mm_and_si128(_mm_srli_epi32(p0_hi, 16), mask_ff_128),
                };
                let c1_lo = match shift {
                    0 => _mm_and_si128(p1_lo, mask_ff_128),
                    8 => _mm_and_si128(_mm_srli_epi32(p1_lo, 8), mask_ff_128),
                    _ => _mm_and_si128(_mm_srli_epi32(p1_lo, 16), mask_ff_128),
                };
                let c1_hi = match shift {
                    0 => _mm_and_si128(p1_hi, mask_ff_128),
                    8 => _mm_and_si128(_mm_srli_epi32(p1_hi, 8), mask_ff_128),
                    _ => _mm_and_si128(_mm_srli_epi32(p1_hi, 16), mask_ff_128),
                };
                let s_lo = _mm_add_epi32(c0_lo, c1_lo);
                let s_hi = _mm_add_epi32(c0_hi, c1_hi);
                // Soma pares adjacentes (0+1, 2+3, 4+5, 6+7) -> 4 lanes `i32`.
                let sum4 = _mm_hadd_epi32(s_lo, s_hi);
                _mm_srli_epi32(_mm_add_epi32(sum4, c_2_128), 2)
            };

            let avg_b = pair_avg_channel(0);
            let avg_g = pair_avg_channel(8);
            let avg_r = pair_avg_channel(16);

            let u = _mm_add_epi32(
                _mm_srai_epi32(
                    _mm_add_epi32(
                        _mm_add_epi32(_mm_mullo_epi32(avg_r, c_u_r), _mm_mullo_epi32(avg_g, c_u_g)),
                        _mm_add_epi32(_mm_mullo_epi32(avg_b, c_u_b), c_128_128),
                    ),
                    8,
                ),
                c_128_128,
            );
            let v = _mm_add_epi32(
                _mm_srai_epi32(
                    _mm_add_epi32(
                        _mm_add_epi32(_mm_mullo_epi32(avg_r, c_v_r), _mm_mullo_epi32(avg_g, c_v_g)),
                        _mm_add_epi32(_mm_mullo_epi32(avg_b, c_v_b), c_128_128),
                    ),
                    8,
                ),
                c_128_128,
            );

            // Pack 4×i32 -> 4×u8 saturado em [0..=255] e intercala [u0,v0,u1,v1,u2,v2,u3,v3].
            let u16 = _mm_packs_epi32(u, u);
            let v16 = _mm_packs_epi32(v, v);
            let u8v = _mm_packus_epi16(u16, u16);
            let v8v = _mm_packus_epi16(v16, v16);
            let uv8 = _mm_unpacklo_epi8(u8v, v8v);
            // SAFETY: `x + 8 <= simd_w <= w`, então há 8 bytes disponíveis em `uv_out`.
            unsafe {
                _mm_storel_epi64(uv_out.as_mut_ptr().add(x).cast::<__m128i>(), uv8);
            }
            x += 8;
        }
        if x < w {
            uv_pair_row_scalar(&row0[x * 4..], &row1[x * 4..], &mut uv_out[x..]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_nv12_rejects_odd_and_short_buffers() {
        let mut dst = vec![0u8; 64];
        assert!(!bgra_to_nv12(3, 2, &[0u8; 24], &mut dst));
        assert!(!bgra_to_nv12(2, 3, &[0u8; 24], &mut dst));
        assert!(!bgra_to_nv12(4, 4, &[0u8; 8], &mut dst));
        assert!(!bgra_to_nv12(4, 4, &[0u8; 64], &mut dst[..4]));
    }

    #[test]
    fn bgra_to_nv12_maps_known_colors_in_bt709_limited_range() {
        let mut dst = vec![0u8; nv12_frame_bytes(2, 2)];

        // 2x2 preto: Y=16, U=128, V=128.
        let black = [0u8, 0, 0, 255].repeat(4);
        assert!(bgra_to_nv12(2, 2, &black, &mut dst));
        assert_eq!(&dst[..4], &[16, 16, 16, 16]);
        assert_eq!(&dst[4..6], &[128, 128]);

        // 2x2 branco: Y=235, U=128, V=128.
        let white = [255u8, 255, 255, 255].repeat(4);
        assert!(bgra_to_nv12(2, 2, &white, &mut dst));
        assert_eq!(&dst[..4], &[235, 235, 235, 235]);
        assert_eq!(&dst[4..6], &[128, 128]);

        // 2x2 cinza neutro: croma exato em 128 sem desvio de matiz.
        let gray = [128u8, 128, 128, 255].repeat(4);
        assert!(bgra_to_nv12(2, 2, &gray, &mut dst));
        assert_eq!(&dst[4..6], &[128, 128]);

        // 2x2 vermelho puro BGRA [0, 0, 255, 255] em BT.709 limited: Y=63, U=102, V=240.
        let red = [0u8, 0, 255, 255].repeat(4);
        assert!(bgra_to_nv12(2, 2, &red, &mut dst));
        assert_eq!(&dst[..4], &[63, 63, 63, 63]);
        assert_eq!(&dst[4..6], &[102, 240]);

        // 2x2 verde puro BGRA [0, 255, 0, 255] em BT.709 limited: Y=172, U=42, V=26.
        let green = [0u8, 255, 0, 255].repeat(4);
        assert!(bgra_to_nv12(2, 2, &green, &mut dst));
        assert_eq!(&dst[..4], &[172, 172, 172, 172]);
        assert_eq!(&dst[4..6], &[42, 26]);

        // 2x2 azul puro BGRA [255, 0, 0, 255] em BT.709 limited: Y=32, U=240, V=118.
        let blue = [255u8, 0, 0, 255].repeat(4);
        assert!(bgra_to_nv12(2, 2, &blue, &mut dst));
        assert_eq!(&dst[..4], &[32, 32, 32, 32]);
        assert_eq!(&dst[4..6], &[240, 118]);
    }

    #[test]
    fn bgra_to_nv12_avx2_matches_scalar_bit_exact() {
        let (w, h) = (18usize, 6usize); // múltiplo de 8 + tail escalar (16 + 2)
        let mut src = vec![0u8; w * h * 4];
        for (i, px) in src.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *px = [
                (i.wrapping_mul(37) % 256) as u8,
                (i.wrapping_mul(73) % 256) as u8,
                (i.wrapping_mul(131) % 256) as u8,
                255,
            ];
        }
        let mut scalar = vec![0u8; nv12_frame_bytes(w as u32, h as u32)];
        let mut auto = vec![0u8; nv12_frame_bytes(w as u32, h as u32)];
        // Inclui cores extremas nos primeiros pixels para validar saturação SIMD.
        let extremes = [
            [0u8, 0, 0, 255],
            [255, 255, 255, 255],
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
        ];
        for (px, val) in src.as_chunks_mut::<4>().0.iter_mut().zip(extremes) {
            *px = val;
        }
        bgra_to_nv12_scalar(w, h, &src, &mut scalar);
        assert!(bgra_to_nv12(w as u32, h as u32, &src, &mut auto));
        assert_eq!(auto, scalar);
    }
}

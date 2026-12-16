//! Frame maths done directly on NV12 planes.
//!
//! The measurements in AGENTS.md say colour conversion costs six times what the
//! model does, so nothing here ever materialises an RGB frame. The only pixels
//! that become RGB are the few the model needs -- 65k to 147k of them instead
//! of 2M -- and the composite runs on the Y and UV planes as they arrive.

/// Side of the square segmentation model's input, and of the mask it returns.
pub const NET: usize = 256;

/// A model's input grid, which is also the grid of the mask it hands back.
///
/// Not a constant, because the two models differ: segmentation is 256x256, and
/// matting is 512x288 -- the frame's own 16:9, at a size where fingers survive.
/// At 256x256 a 1080p frame was squashed to a square and a finger came out two
/// or three pixels wide inside RVM's encoder, which is what blurred waving hands.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MaskSize {
    pub w: usize,
    pub h: usize,
}

impl MaskSize {
    pub const SQUARE: Self = Self { w: NET, h: NET };

    pub fn len(self) -> usize {
        self.w * self.h
    }
}

// `dispatch!` lives in `crate` so `nv12`, `fill`, and `mask` share it.

/// BT.601 limited-range YUV -> RGB, the range v4l2 webcams actually emit.
#[inline(always)]
fn yuv_to_rgb(y: u8, u: u8, v: u8) -> (f32, f32, f32) {
    let y = (f32::from(y) - 16.0) * 1.164_383;
    let u = f32::from(u) - 128.0;
    let v = f32::from(v) - 128.0;
    (
        (y + 1.596_027 * v).clamp(0.0, 255.0),
        (y - 0.391_762 * u - 0.812_968 * v).clamp(0.0, 255.0),
        (y + 2.017_232 * u).clamp(0.0, 255.0),
    )
}

dispatch! {
/// Fill a planar NCHW float tensor with the frame scaled to the model's grid.
///
/// Nearest-neighbour on purpose: the model's output is a soft mask that gets
/// bilinearly upscaled anyway, so a costlier sample here buys nothing a viewer
/// could see. Checked at 512x288 on a waving hand: box-averaging the input gave
/// the same mask as this.
///
/// Which source column a model column reads is the same on every row, so it is
/// worked out once rather than with a division per pixel, and each row is
/// gathered into three short runs before it is converted: the conversion is
/// then a straight loop the compiler can widen. 0.40 ms to 0.16 at 512x288 from
/// 1080p, 0.18 to 0.08 at 256x256, P-core, and the same bits --
/// `model_input_is_what_it_was` holds it to the per-pixel version.
pub fn write_model_input(y_plane: &[u8], uv_plane: &[u8], width: usize, height: usize, y_stride: usize,
                         uv_stride: usize, net: MaskSize, out: &mut [f32])
    => model_input_rows(y_plane, uv_plane, width, height, y_stride, uv_stride, net, out);
}

#[inline(always)]
fn model_input_rows(y_plane: &[u8], uv_plane: &[u8], width: usize, height: usize, y_stride: usize,
                    uv_stride: usize, net: MaskSize, out: &mut [f32]) {
    debug_assert_eq!(out.len(), 3 * net.len());
    let (r_plane, rest) = out.split_at_mut(net.len());
    let (g_plane, b_plane) = rest.split_at_mut(net.len());

    assert!(net.w <= MAX_NET_W, "a model {} wide is wider than the input table", net.w);
    let n = net.w;
    let mut cols = [0u32; MAX_NET_W];
    for (nx, c) in cols[..n].iter_mut().enumerate() {
        *c = (nx * width / n) as u32;
    }
    let (mut ys, mut us, mut vs) = ([0u8; MAX_NET_W], [0u8; MAX_NET_W], [0u8; MAX_NET_W]);
    for ny in 0..net.h {
        let sy = ny * height / net.h;
        let y_row = &y_plane[sy * y_stride..][..width];
        let uv_row = &uv_plane[(sy / 2) * uv_stride..][..width];
        for (((y, u), v), &sx) in ys[..n].iter_mut().zip(&mut us[..n]).zip(&mut vs[..n]).zip(&cols[..n]) {
            let sx = sx as usize;
            *y = y_row[sx];
            *u = uv_row[sx & !1];
            *v = uv_row[(sx & !1) + 1];
        }
        let i = ny * n;
        let (r_row, g_row, b_row) = (&mut r_plane[i..i + n], &mut g_plane[i..i + n], &mut b_plane[i..i + n]);
        for nx in 0..n {
            let (r, g, b) = yuv_to_rgb(ys[nx], us[nx], vs[nx]);
            r_row[nx] = r / 255.0;
            g_row[nx] = g / 255.0;
            b_row[nx] = b / 255.0;
        }
    }
}

/// The widest model input `write_model_input` takes; its row runs live on the
/// stack. Matting is 512.
const MAX_NET_W: usize = 2048;

/// Box blur one plane in place, separably, via a packed scratch buffer.
///
/// Running-sum, so cost is independent of radius -- the whole reason this is a
/// box blur and not a Gaussian. At the radii a background blur uses there is no
/// detail left to reveal the box shape, so one pass is enough.
///
/// Two things here are not the obvious way round, and both were worth ~4 ms a
/// frame at 1080p:
///
/// The window average is a reciprocal multiply, not a divide. The divisor is the
/// same for every one of four million pixels, so dividing per pixel pays for a
/// division the compiler cannot hoist on its own.
///
/// The vertical pass walks rows, not columns. Blurring a column at a time is the
/// natural way to write it and reads one byte from each of `h` cache lines,
/// missing on nearly every access. Carrying a running sum per column instead
/// turns the whole pass into sequential row scans.
///
/// A second round took another quarter to a third off (P-core and E-core), for
/// the same bytes out -- which `blur_is_what_it_was` pins against the version
/// before it. The window is kept inside the row by clamping both of its ends,
/// and that was done on every pixel although only the first and last `r + 1`
/// ever need it; and the vertical pass walked the running sums twice a row,
/// once to write and once to advance.
pub fn box_blur(plane: &mut [u8], scratch: &mut [u8], w: usize, h: usize, stride: usize, r: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx2")]
        fn avx2(plane: &mut [u8], scratch: &mut [u8], w: usize, h: usize, stride: usize, r: usize) {
            let mut col_sums = Vec::new();
            blur_plane_with_sums::<1, true>(plane, scratch, &mut col_sums, w, h, stride, r);
        }
        if crate::avx2_allowed() {
            // SAFETY: the CPU has just said it has AVX2.
            return unsafe { avx2(plane, scratch, w, h, stride, r) };
        }
    }
    let mut col_sums = Vec::new();
    blur_plane_with_sums::<1, false>(plane, scratch, &mut col_sums, w, h, stride, r);
}

/// Box blur an interleaved chroma plane, U and V each on their own.
///
/// NV12 stores chroma as U,V,U,V, and `box_blur` sees a row of bytes, so
/// running it here averages every U with the Vs beside it. That is what this
/// replaced, and it is not a subtle error: a red wall (U,V 90,240) came out
/// 159,171, skin tones (110,150) nearly grey at 128,132, and every coloured
/// background drifted toward magenta-grey the moment the blur came on. A
/// single-channel test could never see it, which is why
/// `chroma_blur_keeps_u_and_v_apart` exists.
///
/// The fix is only horizontal. A column of this plane is all U or all V, so the
/// vertical pass is `box_blur`'s own.
///
/// `w` is the row length in bytes, as for `box_blur`; `r` is in chroma samples,
/// so the old call's `r / 2` bytes -- a quarter of the luma radius -- is now
/// the half it was meant to be.
pub fn box_blur_uv(plane: &mut [u8], scratch: &mut [u8], w: usize, h: usize, stride: usize, r: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx2")]
        fn avx2(plane: &mut [u8], scratch: &mut [u8], w: usize, h: usize, stride: usize, r: usize) {
            let mut col_sums = Vec::new();
            blur_plane_with_sums::<2, true>(plane, scratch, &mut col_sums, w / 2, h, stride, r);
        }
        if crate::avx2_allowed() {
            // SAFETY: the CPU has just said it has AVX2.
            return unsafe { avx2(plane, scratch, w, h, stride, r) };
        }
    }
    let mut col_sums = Vec::new();
    blur_plane_with_sums::<2, false>(plane, scratch, &mut col_sums, w / 2, h, stride, r);
}

/// The box blur itself, over `C` interleaved channels, `w` samples wide.
#[inline(always)]
fn blur_plane_with_sums<const C: usize, const AVX2: bool>(
    plane: &mut [u8],
    scratch: &mut [u8],
    col_sums: &mut Vec<u32>,
    w: usize,
    h: usize,
    stride: usize,
    r: usize,
) {
    if r == 0 || w == 0 || h == 0 {
        return;
    }
    let r = r.min(w - 1).min(h - 1);
    let avg = window_average(r);
    let row_len = w * C;

    // Horizontal: plane -> scratch, packed to width so the vertical pass can
    // scan rows without the stride's padding in the way.
    //
    // Under AVX2, transpose 8x8-byte tiles across 8 rows so all 8 independent
    // horizontal running sums and reciprocal multiplies execute in one 256-bit
    // register with contiguous 8-byte loads and stores. Baseline keeps the lean
    // single-row walk.
    let mut row = 0;
    #[cfg(target_arch = "x86_64")]
    if AVX2 && h >= 8 {
        let window = (2 * r + 1) as u32;
        let recip = ((1u32 << 24) + window / 2) / window;
        while row + 8 <= h {
            // SAFETY: `AVX2` is only true inside `#[target_feature(enable = "avx2")]`,
            // and `row + 8 <= h`.
            unsafe {
                if C == 1 {
                    blur_rows_luma_x8_avx2(plane, scratch, row, w, stride, r, recip);
                } else {
                    blur_rows_uv_x8_avx2(plane, scratch, row, w, stride, r, recip);
                }
            }
            row += 8;
        }
    }
    while row < h {
        blur_row::<C>(
            &plane[row * stride..row * stride + row_len],
            &mut scratch[row * row_len..(row + 1) * row_len],
            r,
            avg,
        );
        row += 1;
    }

    blur_columns_with_sums(plane, scratch, col_sums, row_len, h, stride, r, avg);
}

/// Load 8 rows x 8 bytes from `base` (spaced by `stride`) and transpose to 8
/// columns packed in 4 `__m128i`s (`[c0|c1, c2|c3, c4|c5, c6|c7]`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn load_transpose_8x8(base: *const u8, stride: usize) -> [std::arch::x86_64::__m128i; 4] {
    use std::arch::x86_64::*;
    unsafe {
        let r0 = _mm_loadl_epi64(base as *const __m128i);
        let r1 = _mm_loadl_epi64(base.add(stride) as *const __m128i);
        let r2 = _mm_loadl_epi64(base.add(2 * stride) as *const __m128i);
        let r3 = _mm_loadl_epi64(base.add(3 * stride) as *const __m128i);
        let r4 = _mm_loadl_epi64(base.add(4 * stride) as *const __m128i);
        let r5 = _mm_loadl_epi64(base.add(5 * stride) as *const __m128i);
        let r6 = _mm_loadl_epi64(base.add(6 * stride) as *const __m128i);
        let r7 = _mm_loadl_epi64(base.add(7 * stride) as *const __m128i);

        let a0 = _mm_unpacklo_epi8(r0, r1);
        let a1 = _mm_unpacklo_epi8(r2, r3);
        let a2 = _mm_unpacklo_epi8(r4, r5);
        let a3 = _mm_unpacklo_epi8(r6, r7);

        let b0 = _mm_unpacklo_epi16(a0, a1);
        let b1 = _mm_unpackhi_epi16(a0, a1);
        let b2 = _mm_unpacklo_epi16(a2, a3);
        let b3 = _mm_unpackhi_epi16(a2, a3);

        [
            _mm_unpacklo_epi32(b0, b2),
            _mm_unpackhi_epi32(b0, b2),
            _mm_unpacklo_epi32(b1, b3),
            _mm_unpackhi_epi32(b1, b3),
        ]
    }
}

/// Transpose 4 pairs of 8-row output columns `[c0|c1, c2|c3, c4|c5, c6|c7]`
/// back to 8 rows x 8 bytes and store contiguously to `dst`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn store_transpose_8x8(cols: [std::arch::x86_64::__m128i; 4], dst: *mut u8, dst_stride: usize) {
    use std::arch::x86_64::*;
    unsafe {
        let a0 = _mm_unpacklo_epi8(cols[0], _mm_srli_si128::<8>(cols[0]));
        let a1 = _mm_unpacklo_epi8(cols[1], _mm_srli_si128::<8>(cols[1]));
        let a2 = _mm_unpacklo_epi8(cols[2], _mm_srli_si128::<8>(cols[2]));
        let a3 = _mm_unpacklo_epi8(cols[3], _mm_srli_si128::<8>(cols[3]));

        let b0 = _mm_unpacklo_epi16(a0, a1);
        let b1 = _mm_unpackhi_epi16(a0, a1);
        let b2 = _mm_unpacklo_epi16(a2, a3);
        let b3 = _mm_unpackhi_epi16(a2, a3);

        let row01 = _mm_unpacklo_epi32(b0, b2);
        let row23 = _mm_unpackhi_epi32(b0, b2);
        let row45 = _mm_unpacklo_epi32(b1, b3);
        let row67 = _mm_unpackhi_epi32(b1, b3);

        _mm_storel_epi64(dst as *mut __m128i, row01);
        _mm_storel_epi64(dst.add(dst_stride) as *mut __m128i, _mm_srli_si128::<8>(row01));
        _mm_storel_epi64(dst.add(2 * dst_stride) as *mut __m128i, row23);
        _mm_storel_epi64(dst.add(3 * dst_stride) as *mut __m128i, _mm_srli_si128::<8>(row23));
        _mm_storel_epi64(dst.add(4 * dst_stride) as *mut __m128i, row45);
        _mm_storel_epi64(dst.add(5 * dst_stride) as *mut __m128i, _mm_srli_si128::<8>(row45));
        _mm_storel_epi64(dst.add(6 * dst_stride) as *mut __m128i, row67);
        _mm_storel_epi64(dst.add(7 * dst_stride) as *mut __m128i, _mm_srli_si128::<8>(row67));
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn pack_pair_u32x8(
    v0: std::arch::x86_64::__m256i,
    v1: std::arch::x86_64::__m256i,
) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let p0 = _mm_packus_epi32(_mm256_castsi256_si128(v0), _mm256_extracti128_si256::<1>(v0));
    let p1 = _mm_packus_epi32(_mm256_castsi256_si128(v1), _mm256_extracti128_si256::<1>(v1));
    _mm_packus_epi16(p0, p1)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn gather_col_u8x8(base: *const u8, stride: usize, x: usize) -> std::arch::x86_64::__m256i {
    use std::arch::x86_64::*;
    unsafe {
        let p = base.add(x);
        _mm256_setr_epi32(
            i32::from(*p),
            i32::from(*p.add(stride)),
            i32::from(*p.add(2 * stride)),
            i32::from(*p.add(3 * stride)),
            i32::from(*p.add(4 * stride)),
            i32::from(*p.add(5 * stride)),
            i32::from(*p.add(6 * stride)),
            i32::from(*p.add(7 * stride)),
        )
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn scatter_col_u8x8(dst: *mut u8, dst_stride: usize, x: usize, v: std::arch::x86_64::__m256i) {
    use std::arch::x86_64::*;
    let mut vals = [0i32; 8];
    unsafe {
        _mm256_storeu_si256(vals.as_mut_ptr() as *mut __m256i, v);
        let p = dst.add(x);
        for k in 0..8 {
            *p.add(k * dst_stride) = vals[k] as u8;
        }
    }
}

/// Eight luma rows blurred horizontally in parallel with AVX2 8x8 tile
/// transposes: 64 pixels per interior iteration, bit-exact to `blur_row`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn blur_rows_luma_x8_avx2(
    plane: &[u8],
    scratch: &mut [u8],
    row0: usize,
    w: usize,
    stride: usize,
    r: usize,
    recip: u32,
) {
    use std::arch::x86_64::*;
    assert!(plane.len() >= (row0 + 7) * stride + w && scratch.len() >= (row0 + 8) * w);
    let last = w - 1;
    let v_recip = _mm256_set1_epi32(recip as i32);
    let v_half = _mm256_set1_epi32(1 << 23);

    unsafe {
        let src_base = plane.as_ptr().add(row0 * stride);
        let dst_base = scratch.as_mut_ptr().add(row0 * w);

        let first = gather_col_u8x8(src_base, stride, 0);
        let mut sums = _mm256_mullo_epi32(first, _mm256_set1_epi32((r + 1) as i32));
        for x in 1..=r {
            sums = _mm256_add_epi32(sums, gather_col_u8x8(src_base, stride, x.min(last)));
        }

        let p1 = (r + 1).min(w);
        for x in 0..p1 {
            let out = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums, v_recip), v_half));
            scatter_col_u8x8(dst_base, w, x, out);
            let add = gather_col_u8x8(src_base, stride, (x + r + 1).min(last));
            sums = _mm256_sub_epi32(_mm256_add_epi32(sums, add), first);
        }

        let p2 = w.saturating_sub(r + 1).max(p1);
        let mut x = p1;
        while x + 8 <= p2 {
            let add_cols = load_transpose_8x8(src_base.add(x + r + 1), stride);
            let sub_cols = load_transpose_8x8(src_base.add(x - r), stride);
            let mut out_cols = [_mm_setzero_si128(); 4];
            for p in 0..4 {
                let a0 = _mm256_cvtepu8_epi32(add_cols[p]);
                let s0 = _mm256_cvtepu8_epi32(sub_cols[p]);
                let o0 = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums, v_recip), v_half));
                sums = _mm256_sub_epi32(_mm256_add_epi32(sums, a0), s0);

                let a1 = _mm256_cvtepu8_epi32(_mm_srli_si128::<8>(add_cols[p]));
                let s1 = _mm256_cvtepu8_epi32(_mm_srli_si128::<8>(sub_cols[p]));
                let o1 = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums, v_recip), v_half));
                sums = _mm256_sub_epi32(_mm256_add_epi32(sums, a1), s1);

                out_cols[p] = pack_pair_u32x8(o0, o1);
            }
            store_transpose_8x8(out_cols, dst_base.add(x), w);
            x += 8;
        }
        while x < p2 {
            let out = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums, v_recip), v_half));
            scatter_col_u8x8(dst_base, w, x, out);
            let add = gather_col_u8x8(src_base, stride, x + r + 1);
            let sub = gather_col_u8x8(src_base, stride, x - r);
            sums = _mm256_sub_epi32(_mm256_add_epi32(sums, add), sub);
            x += 1;
        }

        let last_col = gather_col_u8x8(src_base, stride, last);
        for x in p2..w {
            let out = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums, v_recip), v_half));
            scatter_col_u8x8(dst_base, w, x, out);
            let sub = gather_col_u8x8(src_base, stride, x - r);
            sums = _mm256_sub_epi32(_mm256_add_epi32(sums, last_col), sub);
        }
    }
}

/// Eight interleaved chroma rows blurred horizontally in parallel with AVX2 8x8
/// byte transposes: 4 UV pairs (8 bytes) per row per tile, U in even columns
/// and V in odd columns.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn blur_rows_uv_x8_avx2(
    plane: &[u8],
    scratch: &mut [u8],
    row0: usize,
    w: usize,
    stride: usize,
    r: usize,
    recip: u32,
) {
    use std::arch::x86_64::*;
    let row_len = w * 2;
    assert!(plane.len() >= (row0 + 7) * stride + row_len && scratch.len() >= (row0 + 8) * row_len);
    let last = w - 1;
    let v_recip = _mm256_set1_epi32(recip as i32);
    let v_half = _mm256_set1_epi32(1 << 23);

    unsafe {
        let src_base = plane.as_ptr().add(row0 * stride);
        let dst_base = scratch.as_mut_ptr().add(row0 * row_len);

        let first_u = gather_col_u8x8(src_base, stride, 0);
        let first_v = gather_col_u8x8(src_base, stride, 1);
        let lw = _mm256_set1_epi32((r + 1) as i32);
        let mut sums_u = _mm256_mullo_epi32(first_u, lw);
        let mut sums_v = _mm256_mullo_epi32(first_v, lw);
        for x in 1..=r {
            let ix = x.min(last) * 2;
            sums_u = _mm256_add_epi32(sums_u, gather_col_u8x8(src_base, stride, ix));
            sums_v = _mm256_add_epi32(sums_v, gather_col_u8x8(src_base, stride, ix + 1));
        }

        let p1 = (r + 1).min(w);
        for x in 0..p1 {
            let ou = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums_u, v_recip), v_half));
            let ov = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums_v, v_recip), v_half));
            scatter_col_u8x8(dst_base, row_len, x * 2, ou);
            scatter_col_u8x8(dst_base, row_len, x * 2 + 1, ov);
            let ax = (x + r + 1).min(last) * 2;
            sums_u = _mm256_sub_epi32(_mm256_add_epi32(sums_u, gather_col_u8x8(src_base, stride, ax)), first_u);
            sums_v = _mm256_sub_epi32(_mm256_add_epi32(sums_v, gather_col_u8x8(src_base, stride, ax + 1)), first_v);
        }

        let p2 = w.saturating_sub(r + 1).max(p1);
        let mut x = p1;
        while x + 4 <= p2 {
            let add_cols = load_transpose_8x8(src_base.add((x + r + 1) * 2), stride);
            let sub_cols = load_transpose_8x8(src_base.add((x - r) * 2), stride);
            let mut out_cols = [_mm_setzero_si128(); 4];
            for p in 0..4 {
                // Low 64 bits = U across 8 rows; high 64 bits = V across 8 rows.
                let au = _mm256_cvtepu8_epi32(add_cols[p]);
                let su = _mm256_cvtepu8_epi32(sub_cols[p]);
                let ou = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums_u, v_recip), v_half));
                sums_u = _mm256_sub_epi32(_mm256_add_epi32(sums_u, au), su);

                let av = _mm256_cvtepu8_epi32(_mm_srli_si128::<8>(add_cols[p]));
                let sv = _mm256_cvtepu8_epi32(_mm_srli_si128::<8>(sub_cols[p]));
                let ov = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums_v, v_recip), v_half));
                sums_v = _mm256_sub_epi32(_mm256_add_epi32(sums_v, av), sv);

                out_cols[p] = pack_pair_u32x8(ou, ov);
            }
            store_transpose_8x8(out_cols, dst_base.add(x * 2), row_len);
            x += 4;
        }
        while x < p2 {
            let ou = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums_u, v_recip), v_half));
            let ov = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums_v, v_recip), v_half));
            scatter_col_u8x8(dst_base, row_len, x * 2, ou);
            scatter_col_u8x8(dst_base, row_len, x * 2 + 1, ov);
            let ax = (x + r + 1) * 2;
            let sx = (x - r) * 2;
            sums_u = _mm256_sub_epi32(_mm256_add_epi32(sums_u, gather_col_u8x8(src_base, stride, ax)), gather_col_u8x8(src_base, stride, sx));
            sums_v = _mm256_sub_epi32(_mm256_add_epi32(sums_v, gather_col_u8x8(src_base, stride, ax + 1)), gather_col_u8x8(src_base, stride, sx + 1));
            x += 1;
        }

        let last_u = gather_col_u8x8(src_base, stride, last * 2);
        let last_v = gather_col_u8x8(src_base, stride, last * 2 + 1);
        for x in p2..w {
            let ou = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums_u, v_recip), v_half));
            let ov = _mm256_srli_epi32::<24>(_mm256_add_epi32(_mm256_mullo_epi32(sums_v, v_recip), v_half));
            scatter_col_u8x8(dst_base, row_len, x * 2, ou);
            scatter_col_u8x8(dst_base, row_len, x * 2 + 1, ov);
            let sx = (x - r) * 2;
            sums_u = _mm256_sub_epi32(_mm256_add_epi32(sums_u, last_u), gather_col_u8x8(src_base, stride, sx));
            sums_v = _mm256_sub_epi32(_mm256_add_epi32(sums_v, last_v), gather_col_u8x8(src_base, stride, sx + 1));
        }
    }
}

/// The window average for a radius, as a 24-bit fixed-point reciprocal: a
/// multiply and a shift rather than a per-pixel divide.
///
/// Both roundings here are load-bearing. Truncating the reciprocal, or the
/// product, biases every pixel downward: with a window of 11, a flat plane of
/// 200 blurs to 199, so a still background visibly darkens as soon as effects
/// come on. Rounding the reciprocal to nearest and adding a half before the
/// shift keeps a flat plane exactly flat, which `blur_of_a_flat_plane_is_flat`
/// pins down.
///
/// In u32, which gives the same answer as the u64 it replaced and is half the
/// lane width to vectorise: a sum is at most 255 * window, so sum * recip + 2^23
/// stays under 2^32 for any window below 65,793 -- a radius of 32,896 rows.
#[inline(always)]
fn window_average(r: usize) -> impl Fn(u32) -> u8 + Copy {
    let window = (2 * r + 1) as u32;
    assert!(window < 65_793, "a blur radius of {r} is past what the average can hold");
    let recip = ((1u32 << 24) + window / 2) / window;
    move |sum: u32| ((sum * recip + (1 << 23)) >> 24) as u8
}

/// One row of the horizontal pass, over `C` interleaved channels: one for
/// luma, two for chroma.
///
/// The window is clamped to the row at both ends, and only the first and last
/// `r + 1` samples ever need it, so the row is walked as those two edges and an
/// interior that indexes directly.
#[inline(always)]
fn blur_row<const C: usize>(src: &[u8], dst: &mut [u8], r: usize, avg: impl Fn(u32) -> u8) {
    let n = src.len() / C;
    let last = n - 1;
    for c in 0..C {
        let at = |x: usize| u32::from(src[x * C + c]);
        let mut sum = at(0) * (r + 1) as u32;
        for x in 1..=r {
            sum += at(x.min(last));
        }
        // Left edge: the sample leaving the window is always the first.
        let p1 = (r + 1).min(n);
        for x in 0..p1 {
            dst[x * C + c] = avg(sum);
            sum += at((x + r + 1).min(last));
            sum -= at(0);
        }
        // Interior: both ends of the window inside the row. A row narrower
        // than the window has none, and the slices below would start past its
        // end.
        let p2 = n.saturating_sub(r + 1).max(p1);
        if C == 1 && p1 < p2 {
            let adds = &src[p1 + r + 1..p2 + r + 1];
            let subs = &src[p1 - r..p2 - r];
            for ((d, &a), &s) in dst[p1..p2].iter_mut().zip(adds).zip(subs) {
                *d = avg(sum);
                sum = sum + u32::from(a) - u32::from(s);
            }
        } else {
            for x in p1..p2 {
                dst[x * C + c] = avg(sum);
                sum = sum + at(x + r + 1) - at(x - r);
            }
        }
        // Right edge: the sample entering is always the last.
        for x in p2..n {
            dst[x * C + c] = avg(sum);
            sum += at(last);
            sum -= at(x - r);
        }
    }
}

/// Vertical pass, scratch -> plane: one running sum per column, advanced a
/// whole row at a time -- written out and advanced in the same walk over the
/// sums, rather than a walk for each.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn blur_columns_with_sums(
    plane: &mut [u8],
    scratch: &[u8],
    sums: &mut Vec<u32>,
    w: usize,
    h: usize,
    stride: usize,
    r: usize,
    avg: impl Fn(u32) -> u8,
) {
    let top_weight = (r + 1) as u32;
    sums.clear();
    sums.extend(scratch[..w].iter().map(|&v| u32::from(v) * top_weight));
    for y in 1..=r {
        let row = &scratch[y.min(h - 1) * w..][..w];
        for (s, &v) in sums.iter_mut().zip(row) {
            *s += u32::from(v);
        }
    }
    for y in 0..h {
        let out = &mut plane[y * stride..y * stride + w];
        let add = &scratch[(y + r + 1).min(h - 1) * w..][..w];
        let sub = &scratch[y.saturating_sub(r) * w..][..w];
        for (((o, s), &a), &b) in out.iter_mut().zip(sums.iter_mut()).zip(add).zip(sub) {
            *o = avg(*s);
            *s = *s + u32::from(a) - u32::from(b);
        }
    }
}

/// The background blur for a whole frame, done at a fraction of its size when
/// the radius is wide enough that nothing shows.
///
/// A box blur costs the same at any radius, so the only way to make it cheaper
/// is fewer pixels: shrink the frame by averaging 2x2 blocks, blur that, and
/// stretch it back with a fixed 3:1 lerp. Against the full-size blur, on a
/// photograph and on a synthetic room at 720p, half size from radius 10 and
/// quarter size from radius 48 keep every pixel within 4 levels, at 49 dB PSNR
/// or better -- invisible in a blurred background, and
/// `reduced_blur_stays_close_to_full_size` holds it there. Below those radii
/// the softening the shrink and the stretch add starts to count (half size at
/// radius 8 reached 5 levels in chroma, quarter size at radius 12 reached 9),
/// so those keep the full frame.
///
/// This was once measured as not cheaper, with the general crop-anywhere
/// resampler doing both scalings. It is the scaling that has to be cheap, and
/// fixed factors are: radius 12 costs 2.6x less at half size, and radius 108 6x
/// less at quarter.
pub struct Blur {
    half: Vec<u8>,
    quarter: Vec<u8>,
    scratch: Vec<u8>,
    stretch: Vec<u16>,
    col_sums: Vec<u32>,
}

impl Blur {
    pub fn new(w: usize, h: usize) -> Self {
        Self {
            half: vec![0; w * h / 4],
            quarter: vec![0; w * h / 16],
            scratch: vec![0; w * h],
            stretch: Vec::new(),
            col_sums: Vec::with_capacity(w),
        }
    }

    /// How far to shrink a `w` x `h` frame for luma radius `r`: 1, 2 or 4.
    ///
    /// Only by factors both planes divide into exactly -- chroma is half the
    /// size again -- so the stretch lands back on every row and column.
    pub fn factor(w: usize, h: usize, r: usize) -> usize {
        let fits = |f: usize| w >= 2 * f && h >= 2 * f && w % (2 * f) == 0 && h % (2 * f) == 0;
        if r >= 48 && fits(4) {
            4
        } else if r >= 10 && fits(2) {
            2
        } else {
            1
        }
    }

    /// Blur both planes in place, `passes` times, luma at radius `r`.
    ///
    /// Chroma is half the resolution, so half the radius -- and two channels,
    /// which `box_blur` must never be given.
    pub fn apply(
        &mut self,
        y: &mut [u8],
        uv: &mut [u8],
        w: usize,
        h: usize,
        y_stride: usize,
        uv_stride: usize,
        r: usize,
        passes: usize,
    ) {
        blur_frame(self, None, y, uv, w, h, y_stride, uv_stride, r, passes, &mut None);
    }

    /// Blur the background only: as `apply`, with the subject filled
    /// in with the background behind them on each shrunken plane before it is
    /// blurred, so they do not glow into it. See fill.rs.
    ///
    /// Not at full size: below radius 10 the glow is narrower than the soft
    /// edge of the mask, and filling every pixel of the frame cost 3.2 ms.
    ///
    /// The mask is the one `like` was last prepared with: the frame's own
    /// upscaler, prepared for this frame before the blur.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_filled(
        &mut self,
        y: &mut [u8],
        uv: &mut [u8],
        w: usize,
        h: usize,
        y_stride: usize,
        uv_stride: usize,
        r: usize,
        passes: usize,
        fill: &mut crate::fill::Fill,
        like: &MaskUpscaler,
    ) {
        self.filled(None, y, uv, w, h, y_stride, uv_stride, r, passes, fill, like);
    }

    /// As `apply_filled`, reading the sharp frame from `src` -- its luma and
    /// chroma planes and their strides -- and writing the blurred one to `y`
    /// and `uv`, which need not hold anything beforehand.
    ///
    /// So the camera's own buffer can be blurred without first being copied
    /// into the output, only for the blur to overwrite the copy: the shrink
    /// reads the source anyway. At full size, below radius 10, it copies.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_filled_from(
        &mut self,
        src: (&[u8], &[u8], usize, usize),
        y: &mut [u8],
        uv: &mut [u8],
        w: usize,
        h: usize,
        y_stride: usize,
        uv_stride: usize,
        r: usize,
        passes: usize,
        fill: &mut crate::fill::Fill,
        like: &MaskUpscaler,
    ) {
        self.filled(Some(src), y, uv, w, h, y_stride, uv_stride, r, passes, fill, like);
    }

    #[allow(clippy::too_many_arguments)]
    fn filled(&mut self, src: Src, y: &mut [u8], uv: &mut [u8], w: usize, h: usize, y_stride: usize,
              uv_stride: usize, r: usize, passes: usize, fill: &mut crate::fill::Fill, like: &MaskUpscaler) {
        let mut hook = |chroma: bool, p: &mut [u8], pw: usize, ph: usize, scale: usize, r: usize| {
            if chroma {
                fill.chroma(p, pw, ph, scale, r, like);
            } else {
                fill.luma(p, pw, ph, scale, r, like);
            }
        };
        blur_frame(self, src, y, uv, w, h, y_stride, uv_stride, r, passes, &mut Some(&mut hook));
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn frame<const AVX2: bool>(&mut self, src: Src, y: &mut [u8], uv: &mut [u8], w: usize, h: usize, y_stride: usize,
                               uv_stride: usize, r: usize, passes: usize, hook: &mut Hook) {
        let f = Self::factor(w, h, r);
        self.plane::<1, AVX2>(src.map(|s| (s.0, s.2)), y, w, h, y_stride, r, passes, f, hook);
        self.plane::<2, AVX2>(src.map(|s| (s.1, s.3)), uv, w / 2, h / 2, uv_stride, r / 2, passes, f, hook);
    }

    /// One plane of `C` channels, `w` samples wide, radius `r` in its samples,
    /// read from `src` (a plane and its stride) when given and from `p`
    /// otherwise, and written to `p`. `hook`, if any, sees the shrunken plane
    /// just before it is blurred.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn plane<const C: usize, const AVX2: bool>(
        &mut self,
        src: Option<(&[u8], usize)>,
        p: &mut [u8],
        w: usize,
        h: usize,
        stride: usize,
        r: usize,
        passes: usize,
        f: usize,
        hook: &mut Hook,
    ) {
        // Full-size luma pixels per sample of the shrunken plane.
        let scale = f * C;
        let mut see = |q: &mut [u8], w: usize, h: usize, r: usize| {
            if let Some(hook) = hook.as_mut() {
                hook(C == 2, q, w, h, scale, r);
            }
        };
        let blur = |q: &mut [u8], scratch: &mut [u8], col_sums: &mut Vec<u32>, w: usize, h: usize, stride: usize, r: usize| {
            for _ in 0..passes {
                blur_plane_with_sums::<C, AVX2>(q, scratch, col_sums, w, h, stride, r);
            }
        };
        match f {
            4 => {
                let (w1, h1) = match src {
                    Some((s, s_stride)) => halve::<C, AVX2>(s, w, h, s_stride, &mut self.half),
                    None => halve::<C, AVX2>(p, w, h, stride, &mut self.half),
                };
                let (w2, h2) = halve::<C, AVX2>(&self.half, w1, h1, w1 * C, &mut self.quarter);
                see(&mut self.quarter[..w2 * h2 * C], w2, h2, r / 4);
                blur(&mut self.quarter, &mut self.scratch, &mut self.col_sums, w2, h2, w2 * C, r / 4);
                double::<C, AVX2>(&self.quarter, w2, h2, &mut self.half, w1 * C, &mut self.stretch);
                double::<C, AVX2>(&self.half, w1, h1, p, stride, &mut self.stretch);
            }
            2 => {
                let (w1, h1) = match src {
                    Some((s, s_stride)) => halve::<C, AVX2>(s, w, h, s_stride, &mut self.half),
                    None => halve::<C, AVX2>(p, w, h, stride, &mut self.half),
                };
                see(&mut self.half[..w1 * h1 * C], w1, h1, r / 2);
                blur(&mut self.half, &mut self.scratch, &mut self.col_sums, w1, h1, w1 * C, r / 2);
                double::<C, AVX2>(&self.half, w1, h1, p, stride, &mut self.stretch);
            }
            _ => {
                if let Some((s, s_stride)) = src {
                    for row in 0..h {
                        p[row * stride..][..w * C].copy_from_slice(&s[row * s_stride..][..w * C]);
                    }
                }
                blur(p, &mut self.scratch, &mut self.col_sums, w, h, stride, r)
            }
        }
    }
}

/// `Blur::apply`, as one function so the whole frame's blur is a single AVX2
/// copy: shrink, blur and stretch together.
#[allow(clippy::too_many_arguments)]
fn blur_frame(b: &mut Blur, src: Src, y: &mut [u8], uv: &mut [u8], w: usize, h: usize, y_stride: usize,
              uv_stride: usize, r: usize, passes: usize, hook: &mut Hook) {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx2")]
        #[allow(clippy::too_many_arguments)]
        fn avx2(b: &mut Blur, src: Src, y: &mut [u8], uv: &mut [u8], w: usize, h: usize, y_stride: usize,
                uv_stride: usize, r: usize, passes: usize, hook: &mut Hook) {
            b.frame::<true>(src, y, uv, w, h, y_stride, uv_stride, r, passes, hook);
        }
        if crate::avx2_allowed() {
            // SAFETY: the CPU has just said it has AVX2.
            return unsafe { avx2(b, src, y, uv, w, h, y_stride, uv_stride, r, passes, hook) };
        }
    }
    b.frame::<false>(src, y, uv, w, h, y_stride, uv_stride, r, passes, hook);
}

/// Where a blur reads the sharp frame from when it is not the frame it writes:
/// luma, chroma, and their strides.
type Src<'a> = Option<(&'a [u8], &'a [u8], usize, usize)>;

/// Something to run on each shrunken plane before it is blurred: whether it is
/// chroma, the packed plane, its width and height in samples, full-size luma
/// pixels per sample, and the radius it is about to be blurred at.
type Hook<'a> = Option<&'a mut dyn FnMut(bool, &mut [u8], usize, usize, usize, usize)>;

/// Halve a plane of `C` interleaved channels, `w` samples wide, into `dst`
/// packed: each sample the rounded mean of a 2x2 block. A flat plane stays
/// exactly flat, (4v + 2) >> 2 being v.
#[inline(always)]
fn halve<const C: usize, const AVX2: bool>(src: &[u8], w: usize, h: usize, stride: usize, dst: &mut [u8]) -> (usize, usize) {
    let (ow, oh) = (w / 2, h / 2);
    #[cfg(target_arch = "x86_64")]
    if AVX2 && C == 1 {
        // SAFETY: `AVX2` is only true inside `#[target_feature(enable = "avx2")]`.
        unsafe { halve_luma_avx2(src, ow, oh, stride, dst) };
        return (ow, oh);
    }
    for y in 0..oh {
        let top = &src[2 * y * stride..][..2 * ow * C];
        let bottom = &src[(2 * y + 1) * stride..][..2 * ow * C];
        let out = &mut dst[y * ow * C..][..ow * C];
        for ((o, a), b) in out.chunks_exact_mut(C).zip(top.chunks_exact(2 * C)).zip(bottom.chunks_exact(2 * C)) {
            for c in 0..C {
                let sum = u16::from(a[c]) + u16::from(a[C + c]) + u16::from(b[c]) + u16::from(b[C + c]);
                o[c] = ((sum + 2) >> 2) as u8;
            }
        }
    }
    (ow, oh)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn halve_luma_avx2(src: &[u8], ow: usize, oh: usize, stride: usize, dst: &mut [u8]) {
    use std::arch::x86_64::*;
    let ones = _mm256_set1_epi8(1);
    let two = _mm256_set1_epi16(2);
    let vec_end = (ow / 32) * 32;
    for y in 0..oh {
        let top = &src[2 * y * stride..][..2 * ow];
        let bot = &src[(2 * y + 1) * stride..][..2 * ow];
        let out = &mut dst[y * ow..][..ow];
        let mut x = 0;
        while x < vec_end {
            // SAFETY: `x + 32 <= ow`, so `2*x + 64 <= 2*ow`.
            unsafe {
                let tp = top.as_ptr().add(2 * x);
                let bp = bot.as_ptr().add(2 * x);
                let t0 = _mm256_maddubs_epi16(_mm256_loadu_si256(tp as *const __m256i), ones);
                let b0 = _mm256_maddubs_epi16(_mm256_loadu_si256(bp as *const __m256i), ones);
                let s0 = _mm256_srli_epi16::<2>(_mm256_add_epi16(_mm256_add_epi16(t0, b0), two));

                let t1 = _mm256_maddubs_epi16(_mm256_loadu_si256(tp.add(32) as *const __m256i), ones);
                let b1 = _mm256_maddubs_epi16(_mm256_loadu_si256(bp.add(32) as *const __m256i), ones);
                let s1 = _mm256_srli_epi16::<2>(_mm256_add_epi16(_mm256_add_epi16(t1, b1), two));

                let packed = _mm256_permute4x64_epi64::<0xD8>(_mm256_packus_epi16(s0, s1));
                _mm256_storeu_si256(out.as_mut_ptr().add(x) as *mut __m256i, packed);
            }
            x += 32;
        }
        for i in x..ow {
            let sum = u16::from(top[2 * i]) + u16::from(top[2 * i + 1]) + u16::from(bot[2 * i]) + u16::from(bot[2 * i + 1]);
            out[i] = ((sum + 2) >> 2) as u8;
        }
    }
}

/// Double a packed plane back up into `dst`, bilinearly, sample centres
/// aligned: output sample 2x sits a quarter of a sample left of x, and 2x + 1 a
/// quarter right, so every output is a 3:1 mix of two inputs on each axis. The
/// edges repeat. A flat plane stays exactly flat.
#[inline(always)]
fn double<const C: usize, const AVX2: bool>(lo: &[u8], ow: usize, oh: usize, dst: &mut [u8], stride: usize, mix: &mut Vec<u16>) {
    let lw = ow * C;
    mix.resize(lw, 0);
    #[cfg(target_arch = "x86_64")]
    if AVX2 {
        // SAFETY: `AVX2` is only true inside `#[target_feature(enable = "avx2")]`.
        unsafe { double_avx2::<C>(lo, ow, oh, dst, stride, mix) };
        return;
    }
    for y in 0..oh * 2 {
        // Vertical 3:1, kept at 4x scale for the horizontal one to finish.
        let near = y / 2;
        let far = if y % 2 == 0 { near.saturating_sub(1) } else { (near + 1).min(oh - 1) };
        for ((m, &a), &b) in mix.iter_mut().zip(&lo[near * lw..][..lw]).zip(&lo[far * lw..][..lw]) {
            *m = 3 * u16::from(a) + u16::from(b);
        }
        let out = &mut dst[y * stride..][..2 * lw];
        for x in [0, ow - 1] {
            let (left, right) = (x.saturating_sub(1), (x + 1).min(ow - 1));
            for c in 0..C {
                let centre = 3 * mix[x * C + c];
                out[2 * x * C + c] = ((centre + mix[left * C + c] + 8) >> 4) as u8;
                out[(2 * x + 1) * C + c] = ((centre + mix[right * C + c] + 8) >> 4) as u8;
            }
        }
        if ow > 2 {
            let inner = &mut out[2 * C..2 * (ow - 1) * C];
            let (left, centre, right) = (&mix[..(ow - 2) * C], &mix[C..(ow - 1) * C], &mix[2 * C..]);
            for (((o, l), m), r) in inner
                .chunks_exact_mut(2 * C)
                .zip(left.chunks_exact(C))
                .zip(centre.chunks_exact(C))
                .zip(right.chunks_exact(C))
            {
                for c in 0..C {
                    let centre = 3 * m[c];
                    o[c] = ((centre + l[c] + 8) >> 4) as u8;
                    o[C + c] = ((centre + r[c] + 8) >> 4) as u8;
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn double_avx2<const C: usize>(lo: &[u8], ow: usize, oh: usize, dst: &mut [u8], stride: usize, mix: &mut [u16]) {
    use std::arch::x86_64::*;
    let lw = ow * C;
    let eight = _mm256_set1_epi16(8);
    for y in 0..oh * 2 {
        let near = y / 2;
        let far = if y % 2 == 0 { near.saturating_sub(1) } else { (near + 1).min(oh - 1) };
        let near_row = &lo[near * lw..][..lw];
        let far_row = &lo[far * lw..][..lw];
        for ((m, &a), &b) in mix[..lw].iter_mut().zip(near_row).zip(far_row) {
            *m = 3 * u16::from(a) + u16::from(b);
        }
        let out = &mut dst[y * stride..][..2 * lw];
        for x in [0, ow - 1] {
            let (left, right) = (x.saturating_sub(1), (x + 1).min(ow - 1));
            for c in 0..C {
                let centre = 3 * mix[x * C + c];
                out[2 * x * C + c] = ((centre + mix[left * C + c] + 8) >> 4) as u8;
                out[(2 * x + 1) * C + c] = ((centre + mix[right * C + c] + 8) >> 4) as u8;
            }
        }
        if ow > 2 {
            let mut x = 1usize;
            if C == 1 {
                let mp = mix.as_ptr();
                let op = out.as_mut_ptr();
                while x + 16 <= ow - 1 {
                    // SAFETY: `x >= 1` and `x + 16 <= ow - 1`, so `mix[x-1..x+17]`
                    // and `out[2*x..2*x+32]` are in bounds.
                    unsafe {
                        let l = _mm256_loadu_si256(mp.add(x - 1) as *const __m256i);
                        let m = _mm256_loadu_si256(mp.add(x) as *const __m256i);
                        let r = _mm256_loadu_si256(mp.add(x + 1) as *const __m256i);
                        let c3 = _mm256_add_epi16(_mm256_add_epi16(_mm256_add_epi16(m, m), m), eight);
                        let even = _mm256_srli_epi16::<4>(_mm256_add_epi16(c3, l));
                        let odd = _mm256_srli_epi16::<4>(_mm256_add_epi16(c3, r));
                        let interleaved = _mm256_or_si256(even, _mm256_slli_epi16::<8>(odd));
                        _mm256_storeu_si256(op.add(2 * x) as *mut __m256i, interleaved);
                    }
                    x += 16;
                }
            } else {
                let mp = mix.as_ptr();
                let op = out.as_mut_ptr();
                while x + 8 <= ow - 1 {
                    // SAFETY: `x >= 1` and `x + 8 <= ow - 1`, so `mix[2*(x-1)..2*(x+9)]`
                    // (16 u16s per load) and `out[4*x..4*x+32]` are in bounds.
                    unsafe {
                        let l = _mm256_loadu_si256(mp.add(2 * (x - 1)) as *const __m256i);
                        let m = _mm256_loadu_si256(mp.add(2 * x) as *const __m256i);
                        let r = _mm256_loadu_si256(mp.add(2 * (x + 1)) as *const __m256i);
                        let c3 = _mm256_add_epi16(_mm256_add_epi16(_mm256_add_epi16(m, m), m), eight);
                        let even = _mm256_srli_epi16::<4>(_mm256_add_epi16(c3, l));
                        let odd = _mm256_srli_epi16::<4>(_mm256_add_epi16(c3, r));
                        let packed = _mm256_packus_epi16(even, odd);
                        let interleaved = _mm256_unpacklo_epi16(packed, _mm256_srli_si256::<8>(packed));
                        _mm256_storeu_si256(op.add(4 * x) as *mut __m256i, interleaved);
                    }
                    x += 8;
                }
            }
            while x < ow - 1 {
                for c in 0..C {
                    let centre = 3 * mix[x * C + c];
                    out[2 * x * C + c] = ((centre + mix[(x - 1) * C + c] + 8) >> 4) as u8;
                    out[(2 * x + 1) * C + c] = ((centre + mix[(x + 1) * C + c] + 8) >> 4) as u8;
                }
                x += 1;
            }
        }
    }
}

/// Where the subject is, in mask coordinates, as (left, top, right, bottom).
///
/// Taken from the segmentation mask rather than a face detector: the mask is
/// already a per-pixel map of the subject against everything else, so the
/// subject's position costs nothing beyond one scan of the mask. A second model
/// would cost another inference and could disagree with the one doing the
/// compositing.
///
/// Rows and columns need a minimum run of foreground to count, so a handful of
/// stray confident pixels -- a hand at the frame edge, a patch of noise on a
/// blank wall -- cannot drag the frame across the room.
pub fn subject_box(mask: &[f32], size: MaskSize, threshold: f32, min_run: usize) -> Option<(usize, usize, usize, usize)> {
    let mut cols = vec![0u16; size.w];
    let mut rows = vec![0u16; size.h];
    for y in 0..size.h {
        for x in 0..size.w {
            if mask[y * size.w + x] >= threshold {
                cols[x] += 1;
                rows[y] += 1;
            }
        }
    }

    let span = |counts: &[u16]| -> Option<(usize, usize)> {
        let first = counts.iter().position(|&c| c as usize >= min_run)?;
        let last = counts.iter().rposition(|&c| c as usize >= min_run)?;
        Some((first, last))
    };

    let (left, right) = span(&cols)?;
    let (top, bottom) = span(&rows)?;
    Some((left, top, right, bottom))
}

/// Crop a rectangle out of a frame and scale it to fill the output, bilinearly.
///
/// The weights for a given rectangle are the same for every row and every
/// frame, so they are handed in precomputed. Recomputing them per frame would
/// cost more than the resample; the caller rebuilds them only when the crop
/// actually moves.
pub struct Resampler {
    /// Per output column: the two source columns to mix, and the 0..=256 weight
    /// toward the second. `x_off` stores `x_idx - lo` once in `aim()` so the
    /// hot loop never subtracts `lo` per pixel.
    x_idx: Vec<u32>,
    x_next: Vec<u32>,
    x_off: Vec<u32>,
    x_frac: Vec<u16>,
    lo: usize,
    hi: usize,
    width: usize,
    /// One source row's worth of the vertical lerp, plus one duplicated trailing
    /// sample so `column_mix[x_off + 1]` always equals `column_mix[x_next - lo]`.
    column_mix: Vec<u16>,
}

impl Resampler {
    pub fn new(width: usize) -> Self {
        Self {
            x_idx: vec![0; width],
            x_next: vec![0; width],
            x_off: vec![0; width],
            x_frac: vec![0; width],
            lo: 0,
            hi: 1,
            width,
            column_mix: Vec::new(),
        }
    }

    /// Point the tables at a source span. `scale` is how many source columns
    /// each output column advances, in 16.16 fixed point.
    pub fn aim(&mut self, src_left: f32, src_width: f32, limit: usize) {
        for col in 0..self.width {
            let sx = src_left + src_width * col as f32 / self.width as f32;
            let sx = sx.max(0.0).min(limit as f32 - 1.0);
            self.x_idx[col] = sx as u32;
            self.x_next[col] = (sx as u32 + 1).min(limit as u32 - 1);
            self.x_frac[col] = ((sx - sx.floor()) * 256.0) as u16;
        }
        let lo = self.x_idx[0] as usize;
        let hi = self.x_next[self.width - 1] as usize + 1;
        self.lo = lo;
        self.hi = hi;
        for col in 0..self.width {
            self.x_off[col] = self.x_idx[col] - lo as u32;
        }
    }

    /// The two source rows bracketing an output row, and the weight between.
    #[inline(always)]
    fn rows_for(row: usize, height: usize, top: f32, span: f32, src_rows: usize) -> (usize, usize, u32) {
        let sy = (top + span * row as f32 / height as f32)
            .max(0.0)
            .min(src_rows as f32 - 1.0);
        let y0 = sy as usize;
        (y0, (y0 + 1).min(src_rows - 1), ((sy - sy.floor()) * 256.0) as u32)
    }

    /// Resample a luma plane.
    ///
    /// Vertical first (AVX2 16-wide `u16`), then horizontal gather from that
    /// single row (AVX2 `vpgatherdd` reading 8 adjacent `(a, b)` `u16` pairs
    /// at once). `resampling_is_what_it_was` holds every byte to the four-tap
    /// reference.
    #[allow(clippy::too_many_arguments)]
    pub fn luma(
        &mut self,
        src: &[u8],
        dst: &mut [u8],
        src_stride: usize,
        dst_stride: usize,
        height: usize,
        top: f32,
        span: f32,
        src_rows: usize,
    ) {
        let (lo, hi) = (self.lo, self.hi);
        let run = hi - lo;
        self.column_mix.resize(run + 1, 0);
        resample_luma_dispatch(
            src,
            dst,
            src_stride,
            dst_stride,
            self.width,
            height,
            top,
            span,
            src_rows,
            lo,
            hi,
            &self.x_off,
            &self.x_frac,
            &mut self.column_mix,
        );
    }

    /// Resample an interleaved chroma plane, where U and V move together and
    /// share one set of weights. Vertical first, as `luma`.
    #[allow(clippy::too_many_arguments)]
    pub fn chroma(
        &mut self,
        src: &[u8],
        dst: &mut [u8],
        src_stride: usize,
        dst_stride: usize,
        height: usize,
        top: f32,
        span: f32,
        src_rows: usize,
    ) {
        let (lo, hi) = (self.lo, self.hi);
        let run = (hi - lo) * 2;
        self.column_mix.resize(run + 2, 0);
        resample_chroma_dispatch(
            src,
            dst,
            src_stride,
            dst_stride,
            self.width,
            height,
            top,
            span,
            src_rows,
            lo,
            hi,
            &self.x_off,
            &self.x_frac,
            &mut self.column_mix,
        );
    }

    /// The horizontal lerp between two vertically mixed columns, and the one
    /// rounding of the whole resample.
    #[inline(always)]
    fn lerp_mixed(a: u16, b: u16, xf: u32) -> u8 {
        ((u32::from(a) * (256 - xf) + u32::from(b) * xf) >> 16) as u8
    }
}

#[inline(always)]
fn mix_rows(column_mix: &mut [u16], top: &[u8], bottom: &[u8], yf: u32) {
    let (yf, keep) = (yf as u16, 256 - yf as u16);
    for ((m, &a), &b) in column_mix.iter_mut().zip(top).zip(bottom) {
        *m = u16::from(a) * keep + u16::from(b) * yf;
    }
}

#[allow(clippy::too_many_arguments)]
fn resample_luma_dispatch(
    src: &[u8],
    dst: &mut [u8],
    src_stride: usize,
    dst_stride: usize,
    width: usize,
    height: usize,
    top: f32,
    span: f32,
    src_rows: usize,
    lo: usize,
    hi: usize,
    x_off: &[u32],
    x_frac: &[u16],
    column_mix: &mut [u16],
) {
    let run = hi - lo;
    assert!(column_mix.len() > run && x_off.iter().all(|&o| (o as usize) < run));
    #[cfg(target_arch = "x86_64")]
    {
        if crate::avx2_allowed() {
            // SAFETY: CPU has AVX2 and bounds on `column_mix` and `x_off` were just asserted.
            return unsafe {
                resample_luma_avx2(
                    src, dst, src_stride, dst_stride, width, height, top, span, src_rows, lo, hi, x_off, x_frac,
                    column_mix,
                )
            };
        }
    }
    for row in 0..height {
        let (y0, y1, yf) = Resampler::rows_for(row, height, top, span, src_rows);
        mix_rows(
            &mut column_mix[..run],
            &src[y0 * src_stride + lo..y0 * src_stride + hi],
            &src[y1 * src_stride + lo..y1 * src_stride + hi],
            yf,
        );
        column_mix[run] = column_mix[run - 1];
        let out = &mut dst[row * dst_stride..row * dst_stride + width];
        for ((o, &off), &xf) in out.iter_mut().zip(x_off).zip(x_frac) {
            let i = off as usize;
            *o = Resampler::lerp_mixed(column_mix[i], column_mix[i + 1], u32::from(xf));
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn resample_luma_avx2(
    src: &[u8],
    dst: &mut [u8],
    src_stride: usize,
    dst_stride: usize,
    width: usize,
    height: usize,
    top: f32,
    span: f32,
    src_rows: usize,
    lo: usize,
    hi: usize,
    x_off: &[u32],
    x_frac: &[u16],
    column_mix: &mut [u16],
) {
    use std::arch::x86_64::*;
    let run = hi - lo;
    let mask_lo = _mm256_set1_epi32(0xFFFF);
    let c256 = _mm256_set1_epi32(256);
    let chunks = width / 8;

    for row in 0..height {
        let (y0, y1, yf) = Resampler::rows_for(row, height, top, span, src_rows);
        mix_rows(
            &mut column_mix[..run],
            &src[y0 * src_stride + lo..y0 * src_stride + hi],
            &src[y1 * src_stride + lo..y1 * src_stride + hi],
            yf,
        );
        column_mix[run] = column_mix[run - 1];
        let out = &mut dst[row * dst_stride..row * dst_stride + width];
        let mix_ptr = column_mix.as_ptr() as *const i32;

        for c in 0..chunks {
            let col = c * 8;
            // SAFETY: `col + 8 <= width` and every `x_off < run` so `mix_ptr`
            // read at byte offset `x_off * 2` covers `column_mix[x_off..=x_off+1]`.
            unsafe {
                let idx = _mm256_loadu_si256(x_off.as_ptr().add(col) as *const __m256i);
                let pairs = _mm256_i32gather_epi32::<2>(mix_ptr, idx);
                let a = _mm256_and_si256(pairs, mask_lo);
                let b = _mm256_srli_epi32::<16>(pairs);
                let xf = _mm256_cvtepu16_epi32(_mm_loadu_si128(x_frac.as_ptr().add(col) as *const __m128i));
                let keep = _mm256_sub_epi32(c256, xf);
                let sum = _mm256_add_epi32(_mm256_mullo_epi32(a, keep), _mm256_mullo_epi32(b, xf));
                let val = _mm256_srli_epi32::<16>(sum);
                // Pack 8 u32 (0..=255) -> 8 u8 across the two 128-bit lanes.
                let lo128 = _mm256_castsi256_si128(val);
                let hi128 = _mm256_extracti128_si256::<1>(val);
                let p16 = _mm_packus_epi32(lo128, hi128);
                let p8 = _mm_packus_epi16(p16, p16);
                _mm_storel_epi64(out.as_mut_ptr().add(col) as *mut __m128i, p8);
            }
        }
        for col in chunks * 8..width {
            let i = x_off[col] as usize;
            out[col] = Resampler::lerp_mixed(column_mix[i], column_mix[i + 1], u32::from(x_frac[col]));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resample_chroma_dispatch(
    src: &[u8],
    dst: &mut [u8],
    src_stride: usize,
    dst_stride: usize,
    width: usize,
    height: usize,
    top: f32,
    span: f32,
    src_rows: usize,
    lo: usize,
    hi: usize,
    x_off: &[u32],
    x_frac: &[u16],
    column_mix: &mut [u16],
) {
    let samples = hi - lo;
    let run = samples * 2;
    assert!(column_mix.len() >= run + 2 && x_off.iter().all(|&o| (o as usize) < samples));
    #[cfg(target_arch = "x86_64")]
    {
        if crate::avx2_allowed() {
            // SAFETY: CPU has AVX2 and bounds on `column_mix` and `x_off` were just asserted.
            return unsafe {
                resample_chroma_avx2(
                    src, dst, src_stride, dst_stride, width, height, top, span, src_rows, lo, hi, x_off, x_frac,
                    column_mix,
                )
            };
        }
    }
    let (lo_b, hi_b) = (lo * 2, hi * 2);
    for row in 0..height {
        let (y0, y1, yf) = Resampler::rows_for(row, height, top, span, src_rows);
        mix_rows(
            &mut column_mix[..run],
            &src[y0 * src_stride + lo_b..y0 * src_stride + hi_b],
            &src[y1 * src_stride + lo_b..y1 * src_stride + hi_b],
            yf,
        );
        column_mix[run] = column_mix[run - 2];
        column_mix[run + 1] = column_mix[run - 1];
        let out = &mut dst[row * dst_stride..row * dst_stride + 2 * width];
        for ((pair, &off), &xf) in out.chunks_exact_mut(2).zip(x_off).zip(x_frac) {
            let i = off as usize * 2;
            let xf = u32::from(xf);
            pair[0] = Resampler::lerp_mixed(column_mix[i], column_mix[i + 2], xf);
            pair[1] = Resampler::lerp_mixed(column_mix[i + 1], column_mix[i + 3], xf);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn resample_chroma_avx2(
    src: &[u8],
    dst: &mut [u8],
    src_stride: usize,
    dst_stride: usize,
    width: usize,
    height: usize,
    top: f32,
    span: f32,
    src_rows: usize,
    lo: usize,
    hi: usize,
    x_off: &[u32],
    x_frac: &[u16],
    column_mix: &mut [u16],
) {
    use std::arch::x86_64::*;
    let run = (hi - lo) * 2;
    let (lo_b, hi_b) = (lo * 2, hi * 2);
    let mask_lo = _mm256_set1_epi32(0xFFFF);
    let c256 = _mm256_set1_epi32(256);
    let chunks = width / 8;

    for row in 0..height {
        let (y0, y1, yf) = Resampler::rows_for(row, height, top, span, src_rows);
        mix_rows(
            &mut column_mix[..run],
            &src[y0 * src_stride + lo_b..y0 * src_stride + hi_b],
            &src[y1 * src_stride + lo_b..y1 * src_stride + hi_b],
            yf,
        );
        column_mix[run] = column_mix[run - 2];
        column_mix[run + 1] = column_mix[run - 1];
        let out = &mut dst[row * dst_stride..row * dst_stride + 2 * width];
        let ptr0 = column_mix.as_ptr() as *const i32;
        let ptr1 = unsafe { ptr0.add(1) };

        for c in 0..chunks {
            let col = c * 8;
            // SAFETY: `col + 8 <= width` and every `x_off < hi - lo`, while
            // `column_mix` holds `hi - lo + 1` chroma pairs (4 bytes each).
            unsafe {
                let idx = _mm256_loadu_si256(x_off.as_ptr().add(col) as *const __m256i);
                let uv0 = _mm256_i32gather_epi32::<4>(ptr0, idx);
                let uv1 = _mm256_i32gather_epi32::<4>(ptr1, idx);
                let u0 = _mm256_and_si256(uv0, mask_lo);
                let v0 = _mm256_srli_epi32::<16>(uv0);
                let u1 = _mm256_and_si256(uv1, mask_lo);
                let v1 = _mm256_srli_epi32::<16>(uv1);

                let xf = _mm256_cvtepu16_epi32(_mm_loadu_si128(x_frac.as_ptr().add(col) as *const __m128i));
                let keep = _mm256_sub_epi32(c256, xf);
                let u = _mm256_srli_epi32::<16>(_mm256_add_epi32(_mm256_mullo_epi32(u0, keep), _mm256_mullo_epi32(u1, xf)));
                let v = _mm256_srli_epi32::<16>(_mm256_add_epi32(_mm256_mullo_epi32(v0, keep), _mm256_mullo_epi32(v1, xf)));

                // Pack 8 U and 8 V bytes, then interleave to 16 bytes [U0,V0..U7,V7].
                let u16 = _mm_packus_epi32(_mm256_castsi256_si128(u), _mm256_extracti128_si256::<1>(u));
                let v16 = _mm_packus_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
                let u8s = _mm_packus_epi16(u16, u16);
                let v8s = _mm_packus_epi16(v16, v16);
                let interleaved = _mm_unpacklo_epi8(u8s, v8s);
                _mm_storeu_si128(out.as_mut_ptr().add(col * 2) as *mut __m128i, interleaved);
            }
        }
        for col in chunks * 8..width {
            let i = x_off[col] as usize * 2;
            let xf = u32::from(x_frac[col]);
            out[col * 2] = Resampler::lerp_mixed(column_mix[i], column_mix[i + 2], xf);
            out[col * 2 + 1] = Resampler::lerp_mixed(column_mix[i + 1], column_mix[i + 3], xf);
        }
    }
}

dispatch! {
/// Darken and drain colour from a background plane, in place.
///
/// Both are done on the planes as they are: luma carries brightness, so dimming
/// is a scale on Y alone, and chroma is stored as a signed offset from 128, so
/// desaturating is pulling UV toward that midpoint. Neither needs the frame in
/// RGB, which is the whole reason they cost almost nothing.
///
/// `dim` and `desat` are 0..=100. They apply to whatever is behind the subject,
/// blurred or replaced, and never to the subject: this runs before the blend,
/// on the background only.
pub fn tint(
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
    w: usize,
    h: usize,
    y_stride: usize,
    uv_stride: usize,
    dim: u32,
    desat: u32,
) => tint_inner(y_plane, uv_plane, w, h, y_stride, uv_stride, dim, desat);
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn tint_inner(
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
    w: usize,
    h: usize,
    y_stride: usize,
    uv_stride: usize,
    dim: u32,
    desat: u32,
) {
    if dim > 0 {
        // 8-bit fixed point in u16 (255 * 256 + 128 = 65408 <= u16::MAX),
        // rounded like the blur's average so a dim of 0 leaves the plane untouched.
        let keep = ((100 - dim.min(100)) * 256 / 100) as u16;
        for row in 0..h {
            for v in &mut y_plane[row * y_stride..row * y_stride + w] {
                *v = ((u16::from(*v) * keep + 128) >> 8) as u8;
            }
        }
    }

    if desat > 0 {
        // Centred in -128..=127, keep in 0..=256: product + 128 stays within
        // -32640..=32640, so the whole loop fits in i16 lanes.
        let keep = ((100 - desat.min(100)) * 256 / 100) as i16;
        for row in 0..h / 2 {
            for v in &mut uv_plane[row * uv_stride..row * uv_stride + w] {
                let centred = i16::from(*v) - 128;
                *v = (128 + ((centred * keep + 128) >> 8)).clamp(0, 255) as u8;
            }
        }
    }
}

/// Upscales the model's 256x256 mask to frame width, separably.
///
/// The naive version sampled the mask bilinearly per pixel: four float loads and
/// half a dozen float ops, two million times a frame, and it dominated the whole
/// composite. Separating the two axes fixes that. The horizontal pass runs once
/// per frame over 256 rows -- 491k operations, not 2M -- and the vertical pass
/// collapses to two byte loads and a lerp per pixel, in integers.
///
/// The horizontal weights are the same for every row and every frame, so they are
/// computed once at construction and never touched again.
pub struct MaskUpscaler {
    /// Per output column: the two bracketing mask columns, and the 0..=256
    /// weight toward the second. Storing `x_next` avoids `.min(mw - 1)` on
    /// every pixel of the stretch.
    x_idx: Vec<u32>,
    x_next: Vec<u32>,
    x_frac: Vec<u16>,
    /// Every mask row, each stretched to output width.
    band: Vec<u8>,
    /// The mask quantised to 8-bit once per frame, so the horizontal stretch
    /// is integer-only. Doing the float clamp at output width instead meant
    /// two float conversions per column per mask row -- 655k of them at 720p
    /// -- for a 256x256 source.
    quantized: Vec<u8>,
    width: usize,
    /// For each mask column (and one past the last), the first output column
    /// that reads it or anything right of it. `x_idx` never steps backwards,
    /// so this is what turns a run of mask columns into a run of output ones.
    first_col: Vec<u32>,
    /// Per band row, the output columns `[start, end)` that may be non-zero;
    /// everything outside is zero. Most of a frame is background, and a row of
    /// the mask with nobody in it is a row of the band with nothing to blend.
    span: Vec<(u32, u32)>,
    /// The mask's own grid, which is the model's.
    mask: MaskSize,
    /// The slice of the mask the output covers, in mask units. The whole mask
    /// when the output is the whole frame; a sub-range when framing has cropped
    /// into it, because the output then shows only part of what was segmented.
    x0: f32,
    x_span: f32,
    y0: f32,
    y_span: f32,
}

impl MaskUpscaler {
    pub fn new(width: usize, mask: MaskSize) -> Self {
        let mut me = Self {
            x_idx: vec![0; width],
            x_next: vec![0; width],
            x_frac: vec![0; width],
            band: vec![0; mask.h * width],
            quantized: vec![0; mask.len()],
            width,
            first_col: vec![0; mask.w + 1],
            span: vec![(0, 0); mask.h],
            mask,
            x0: 0.0,
            x_span: (mask.w - 1) as f32,
            y0: 0.0,
            y_span: (mask.h - 1) as f32,
        };
        me.recompute_columns();
        me
    }

    /// The output width this stretches to.
    pub fn width(&self) -> usize {
        self.width
    }

    /// The mask grid this was made for.
    pub fn mask_size(&self) -> MaskSize {
        self.mask
    }

    /// Show the same part of the same mask as `other`, at this one's width.
    pub fn aim_like(&mut self, other: &MaskUpscaler) {
        self.aim(other.x0, other.x_span, other.y0, other.y_span);
    }

    /// Point the upscaler at the part of the mask the output actually shows.
    ///
    /// Given in mask units so the caller does the one conversion from its own
    /// crop rectangle, rather than this having to know about capture sizes.
    /// Both spans are the *whole* mask by default, which is the uncropped case.
    pub fn aim(&mut self, x0: f32, x_span: f32, y0: f32, y_span: f32) {
        let (x_limit, y_limit) = ((self.mask.w - 1) as f32, (self.mask.h - 1) as f32);
        let changed = self.x0 != x0 || self.x_span != x_span;
        self.x0 = x0.clamp(0.0, x_limit);
        self.x_span = x_span.clamp(1.0, x_limit);
        self.y0 = y0.clamp(0.0, y_limit);
        self.y_span = y_span.clamp(1.0, y_limit);
        // The column table only depends on the horizontal aim, and framing
        // holds still most of the time by design.
        if changed {
            self.recompute_columns();
        }
    }

    fn recompute_columns(&mut self) {
        let max_i = (self.mask.w - 1) as u32;
        for col in 0..self.width {
            // Fixed point with an 8-bit fraction, so the lerp stays in integers.
            let x = self.x0 + self.x_span * col as f32 / self.width as f32;
            let x = x.clamp(0.0, max_i as f32);
            let i = x as u32;
            self.x_idx[col] = i;
            self.x_next[col] = (i + 1).min(max_i);
            self.x_frac[col] = ((x - x.floor()) * 256.0) as u16;
        }
        let mut col = 0;
        for m in 0..=self.mask.w {
            while col < self.width && (self.x_idx[col] as usize) < m {
                col += 1;
            }
            self.first_col[m] = col as u32;
        }
        // The band was stretched with the old table; start it over at zero.
        for (row, span) in self.span.iter_mut().enumerate() {
            if span.1 > span.0 {
                self.band[row * self.width..(row + 1) * self.width].fill(0);
            }
            *span = (0, 0);
        }
    }

    /// Stretch every mask row to frame width. Once per frame, before blending.
    pub fn prepare(&mut self, mask: &[f32]) {
        quantize_mask(mask, &mut self.quantized);
        stretch_band(
            &self.quantized,
            self.mask,
            self.width,
            &self.x_idx,
            &self.x_next,
            &self.x_frac,
            &self.first_col,
            &mut self.band,
            &mut self.span,
        );
    }

    /// The mask as bytes, as the last `prepare` quantised it.
    pub fn quantized(&self) -> &[u8] {
        &self.quantized
    }

    /// `prepare`, from a mask another upscaler of the same grid has already
    /// quantised -- the fill's, from the frame's -- so it is neither converted
    /// nor copied again. Does not update `self.quantized()`.
    pub fn prepare_quantized(&mut self, quantized: &[u8]) {
        stretch_band(
            quantized,
            self.mask,
            self.width,
            &self.x_idx,
            &self.x_next,
            &self.x_frac,
            &self.first_col,
            &mut self.band,
            &mut self.span,
        );
    }

    /// Whether the last prepared mask was zero everywhere.
    pub fn is_empty(&self) -> bool {
        self.span.iter().all(|s| s.1 <= s.0)
    }

    /// As `rows`, with the output columns `[start, end)` outside which both
    /// rows are zero.
    #[inline(always)]
    pub(crate) fn rows_span(&self, row: usize, height: usize) -> (&[u8], &[u8], u32, usize, usize) {
        let y = self.y0 + self.y_span * row as f32 / height as f32;
        let y = y.clamp(0.0, (self.mask.h - 1) as f32);
        let (r0, f) = (y as usize, ((y - y.floor()) * 256.0) as u32);
        let r1 = (r0 + 1).min(self.mask.h - 1);
        let (a, b) = (self.span[r0], self.span[r1]);
        let (c0, c1) = if a.1 <= a.0 {
            b
        } else if b.1 <= b.0 {
            a
        } else {
            (a.0.min(b.0), a.1.max(b.1))
        };
        (
            &self.band[r0 * self.width..(r0 + 1) * self.width],
            &self.band[r1 * self.width..(r1 + 1) * self.width],
            f,
            c0 as usize,
            (c1 as usize).max(c0 as usize),
        )
    }

    /// The two band rows bracketing output row `row` of `height`, and the
    /// 0..=256 weight toward the second.
    #[inline(always)]
    pub(crate) fn rows(&self, row: usize, height: usize) -> (&[u8], &[u8], u32) {
        let y = self.y0 + self.y_span * row as f32 / height as f32;
        let y = y.clamp(0.0, (self.mask.h - 1) as f32);
        let (r0, f) = (y as usize, ((y - y.floor()) * 256.0) as u32);
        let r1 = (r0 + 1).min(self.mask.h - 1);
        (
            &self.band[r0 * self.width..(r0 + 1) * self.width],
            &self.band[r1 * self.width..(r1 + 1) * self.width],
            f,
        )
    }
}

dispatch! {
    fn quantize_mask(mask: &[f32], quantized: &mut [u8])
        => quantize_mask_inner(mask, quantized);
}

#[inline(always)]
fn quantize_mask_inner(mask: &[f32], quantized: &mut [u8]) {
    for (q, &v) in quantized.iter_mut().zip(mask) {
        *q = (v.clamp(0.0, 1.0) * 255.0) as u8;
    }
}

dispatch! {
    fn stretch_band(quantized: &[u8], mask: MaskSize, width: usize, x_idx: &[u32], x_next: &[u32],
                    x_frac: &[u16], first_col: &[u32], band: &mut [u8], span: &mut [(u32, u32)])
        => stretch_band_inner(quantized, mask, width, x_idx, x_next, x_frac, first_col, band, span);
}

/// The horizontal stretch, only between the first and last non-zero mask
/// columns of each row: outside them a bilinear stretch is zero, so it is
/// cleared rather than computed, and only where the last frame left
/// something.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn stretch_band_inner(quantized: &[u8], mask: MaskSize, width: usize, x_idx: &[u32], x_next: &[u32],
                      x_frac: &[u16], first_col: &[u32], band: &mut [u8], span: &mut [(u32, u32)]) {
    let mw = mask.w;
    for row in 0..mask.h {
        let src = &quantized[row * mw..(row + 1) * mw];
        let dst = &mut band[row * width..(row + 1) * width];
        let (c0, c1) = match src.iter().position(|&v| v != 0) {
            None => (0, 0),
            Some(lo) => {
                let hi = src.iter().rposition(|&v| v != 0).unwrap_or(lo);
                // An output column reads its mask column and the next, so
                // the one before the first non-zero can see it.
                (first_col[lo.saturating_sub(1)] as usize, first_col[hi + 1] as usize)
            }
        };
        let (p0, p1) = (span[row].0 as usize, span[row].1 as usize);
        if p1 > p0 {
            if c1 <= c0 {
                dst[p0..p1].fill(0);
            } else {
                if p0 < c0 {
                    dst[p0..c0.min(p1)].fill(0);
                }
                if p1 > c1 {
                    dst[c1.max(p0)..p1].fill(0);
                }
            }
        }
        for (((d, &i), &j), &f) in dst[c0..c1]
            .iter_mut()
            .zip(&x_idx[c0..c1])
            .zip(&x_next[c0..c1])
            .zip(&x_frac[c0..c1])
        {
            let a = u16::from(src[i as usize]);
            let b = u16::from(src[j as usize]);
            *d = ((a * (256 - f) + b * f) >> 8) as u8;
        }
        span[row] = (c0 as u32, c1 as u32);
    }
}

dispatch! {
/// Blend the sharp luma plane over the blurred one, weighted by the mask.
///
/// In u16, because everything fits: the mask lerp is at most 255 * 256, since
/// its weights sum to 256, and the blend at most 255 * 255, since a and
/// 255 - a do. Half the lane width is twice the pixels per instruction, and the
/// same bytes -- 3.4x on this machine's baseline build, where the u32 version
/// left the compiler emulating a 32-bit multiply it has no instruction for.
///
/// `fg` has a stride of its own, so the camera's buffer can be blended straight
/// from rather than copied first. Only the columns the mask reaches are walked:
/// where it is zero the blend leaves the background exactly as it was.
pub fn blend_luma(fg: &[u8], fg_stride: usize, bg: &mut [u8], up: &MaskUpscaler, w: usize, h: usize,
                  stride: usize)
    => blend_luma_rows(fg, fg_stride, bg, up, w, h, stride);
}

#[inline(always)]
fn blend_luma_rows(fg: &[u8], fg_stride: usize, bg: &mut [u8], up: &MaskUpscaler, w: usize, h: usize,
                   stride: usize) {
    for row in 0..h {
        let (m0, m1, vf, c0, c1) = up.rows_span(row, h);
        let (c0, c1) = (c0.min(w), c1.min(w));
        if c1 <= c0 {
            continue;
        }
        let (vf, keep) = (vf as u16, 256 - vf as u16);
        let fg = &fg[row * fg_stride + c0..row * fg_stride + c1];
        let bg = &mut bg[row * stride + c0..row * stride + c1];
        for (((b, &f), &a0), &a1) in bg.iter_mut().zip(fg).zip(&m0[c0..c1]).zip(&m1[c0..c1]) {
            let a = (u16::from(a0) * keep + u16::from(a1) * vf) >> 8;
            *b = ((u16::from(f) * a + u16::from(*b) * (255 - a)) / 255) as u8;
        }
    }
}

dispatch! {
/// Blend the interleaved chroma plane, which is half resolution in both axes.
///
/// The band is built at luma width, so chroma column `c` reads band column
/// `2 * c` -- no second upscale, and the U and V bytes of a pixel share one
/// mask value rather than sampling it twice. Taken as pairs of the band, the
/// same stride as the pairs of chroma, so the compiler sees one regular walk.
/// `fg_stride` and the span as for `blend_luma`.
pub fn blend_chroma(fg: &[u8], fg_stride: usize, bg: &mut [u8], up: &MaskUpscaler, w: usize, h: usize,
                    stride: usize)
    => blend_chroma_rows(fg, fg_stride, bg, up, w, h, stride);
}

#[inline(always)]
fn blend_chroma_rows(fg: &[u8], fg_stride: usize, bg: &mut [u8], up: &MaskUpscaler, w: usize, h: usize,
                     stride: usize) {
    for row in 0..h {
        let (m0, m1, vf, c0, c1) = up.rows_span(row * 2, h * 2);
        // Whole chroma samples: chroma column c reads band column 2c.
        let (c0, c1) = ((c0 & !1).min(2 * w), ((c1 + 1) & !1).min(2 * w));
        if c1 <= c0 {
            continue;
        }
        let (vf, keep) = (vf as u16, 256 - vf as u16);
        let fg = &fg[row * fg_stride + c0..row * fg_stride + c1];
        let bg = &mut bg[row * stride + c0..row * stride + c1];
        for (((b, f), a0), a1) in bg
            .chunks_exact_mut(2)
            .zip(fg.chunks_exact(2))
            .zip(m0[c0..c1].chunks_exact(2))
            .zip(m1[c0..c1].chunks_exact(2))
        {
            let a = (u16::from(a0[0]) * keep + u16::from(a1[0]) * vf) >> 8;
            b[0] = ((u16::from(f[0]) * a + u16::from(b[0]) * (255 - a)) / 255) as u8;
            b[1] = ((u16::from(f[1]) * a + u16::from(b[1]) * (255 - a)) / 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The float bilinear sample the separable upscaler replaced. Kept as the
    /// reference the fast path is checked against, since "it looked right on a
    /// webcam" is not a test.
    fn reference_alpha(mask: &[f32], fx: f32, fy: f32) -> f32 {
        reference_alpha_in(mask, MaskSize::SQUARE, fx, fy)
    }

    fn reference_alpha_in(mask: &[f32], size: MaskSize, fx: f32, fy: f32) -> f32 {
        let x = fx.clamp(0.0, (size.w - 1) as f32);
        let y = fy.clamp(0.0, (size.h - 1) as f32);
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(size.w - 1), (y0 + 1).min(size.h - 1));
        let (tx, ty) = (x - x0 as f32, y - y0 as f32);
        let top = mask[y0 * size.w + x0] * (1.0 - tx) + mask[y0 * size.w + x1] * tx;
        let bot = mask[y1 * size.w + x0] * (1.0 - tx) + mask[y1 * size.w + x1] * tx;
        (top * (1.0 - ty) + bot * ty) * 255.0
    }

    /// Matting's mask is 512x288, not square, and a mix-up of its width and
    /// height reads the wrong row for every pixel -- a cut-out sliding off the
    /// person rather than an error. Same reference, wide grid.
    #[test]
    fn upscaler_matches_float_bilinear_on_a_wide_mask() {
        let size = MaskSize { w: 512, h: 288 };
        let mut mask = vec![0.0f32; size.len()];
        for y in 0..size.h {
            for x in 0..size.w {
                mask[y * size.w + x] = (x as f32 / size.w as f32) * (1.0 - y as f32 / size.h as f32);
            }
        }
        let (w, h) = (1920, 1080);
        let mut up = MaskUpscaler::new(w, size);
        up.prepare(&mask);
        let mut worst = 0.0f32;
        for row in (0..h).step_by(7) {
            for col in (0..w).step_by(11) {
                let got = alpha_at(&up, col, row, h) as f32;
                let want = reference_alpha_in(
                    &mask,
                    size,
                    col as f32 * (size.w - 1) as f32 / w as f32,
                    row as f32 * (size.h - 1) as f32 / h as f32,
                );
                worst = worst.max((got - want).abs());
            }
        }
        // The same floor as the square case: 8-bit band, a rounding per axis.
        assert!(worst <= 3.0, "worst deviation {worst} of 255");
    }

    #[test]
    fn subject_box_reads_a_wide_mask_by_its_own_width() {
        let size = MaskSize { w: 512, h: 288 };
        let mut mask = vec![0.0f32; size.len()];
        for y in 100..=250 {
            for x in 300..=420 {
                mask[y * size.w + x] = 1.0;
            }
        }
        assert_eq!(subject_box(&mask, size, 0.5, 4), Some((300, 100, 420, 250)));
    }

    fn alpha_at(up: &MaskUpscaler, col: usize, row: usize, height: usize) -> u32 {
        let (m0, m1, vf) = up.rows(row, height);
        (u32::from(m0[col]) * (256 - vf) + u32::from(m1[col]) * vf) >> 8
    }

    /// A smooth mask must upscale to within rounding of the float reference.
    #[test]
    fn upscaler_matches_float_bilinear_on_a_gradient() {
        let mut mask = vec![0.0f32; NET * NET];
        for y in 0..NET {
            for x in 0..NET {
                mask[y * NET + x] = (x as f32 / NET as f32) * (y as f32 / NET as f32);
            }
        }
        let (w, h) = (1920, 1080);
        let mut up = MaskUpscaler::new(w, MaskSize::SQUARE);
        up.prepare(&mask);

        let mut worst = 0.0f32;
        for row in (0..h).step_by(7) {
            for col in (0..w).step_by(11) {
                let got = alpha_at(&up, col, row, h) as f32;
                let want = reference_alpha(
                    &mask,
                    col as f32 * (NET - 1) as f32 / w as f32,
                    row as f32 * (NET - 1) as f32 / h as f32,
                );
                worst = worst.max((got - want).abs());
            }
        }
        // The band quantises the mask to 8 bits and each axis rounds again, so
        // three levels out of 255 is the floor for this representation, not slack.
        assert!(worst <= 3.0, "worst deviation {worst} of 255");
    }

    /// Aiming at half the mask must show that half stretched across the whole
    /// output. This is what makes the composite line up with a framing crop:
    /// the output shows part of what was segmented, so the mask has to be read
    /// over that part only.
    #[test]
    fn aiming_at_part_of_the_mask_stretches_that_part() {
        // Left half black, right half white.
        let mut mask = vec![0.0f32; NET * NET];
        for y in 0..NET {
            for x in NET / 2..NET {
                mask[y * NET + x] = 1.0;
            }
        }
        let (w, h) = (640, 360);

        // Whole mask: the split lands in the middle of the output.
        let mut whole = MaskUpscaler::new(w, MaskSize::SQUARE);
        whole.prepare(&mask);
        assert_eq!(alpha_at(&whole, 10, 0, h), 0, "far left is background");
        assert_eq!(alpha_at(&whole, w - 10, 0, h), 255, "far right is foreground");

        // Right half only: the output should be foreground throughout.
        let mut right = MaskUpscaler::new(w, MaskSize::SQUARE);
        right.aim((NET / 2) as f32, (NET / 2 - 1) as f32, 0.0, (NET - 1) as f32);
        right.prepare(&mask);
        assert_eq!(alpha_at(&right, 10, 0, h), 255, "aimed at the white half");
        assert_eq!(alpha_at(&right, w - 10, 0, h), 255);
    }

    /// The vertical aim has to move independently, or a crop that is offset
    /// only in y would sample the wrong rows.
    #[test]
    fn the_vertical_aim_moves_on_its_own() {
        // Top half black, bottom half white.
        let mut mask = vec![0.0f32; NET * NET];
        for y in NET / 2..NET {
            for x in 0..NET {
                mask[y * NET + x] = 1.0;
            }
        }
        let (w, h) = (640, 360);
        let mut up = MaskUpscaler::new(w, MaskSize::SQUARE);
        up.aim(0.0, (NET - 1) as f32, (NET / 2) as f32, (NET / 2 - 1) as f32);
        up.prepare(&mask);
        assert_eq!(alpha_at(&up, 100, 5, h), 255, "aimed at the white half");
        assert_eq!(alpha_at(&up, 100, h - 5, h), 255);
    }

    /// Quantising the 256x256 mask first, then stretching in integers, must
    /// match converting each sample at output width -- the path this replaced.
    /// A speed change that shifted every alpha by a level would look like a
    /// soft subject, and a webcam would not catch it.
    #[test]
    fn prepare_matches_converting_at_output_width() {
        let mut mask = vec![0.0f32; NET * NET];
        for y in 0..NET {
            for x in 0..NET {
                mask[y * NET + x] = (x as f32 / NET as f32) * (y as f32 / NET as f32);
            }
        }
        let (w, h) = (1280, 720);
        let mut up = MaskUpscaler::new(w, MaskSize::SQUARE);
        up.prepare(&mask);

        let band_at = |row: usize, col: usize| -> u8 {
            let x = ((NET - 1) as f32 * col as f32 / w as f32).clamp(0.0, (NET - 1) as f32);
            let i = x as usize;
            let f = ((x - x.floor()) * 256.0) as u32;
            let src = &mask[row * NET..(row + 1) * NET];
            let a = (src[i].clamp(0.0, 1.0) * 255.0) as u32;
            let b = (src[(i + 1).min(NET - 1)].clamp(0.0, 1.0) * 255.0) as u32;
            ((a * (256 - f) + b * f) >> 8) as u8
        };

        for row in (0..h).step_by(13) {
            for col in (0..w).step_by(17) {
                let y = ((NET - 1) as f32 * row as f32 / h as f32).clamp(0.0, (NET - 1) as f32);
                let (r0, f) = (y as usize, ((y - y.floor()) * 256.0) as u32);
                let r1 = (r0 + 1).min(NET - 1);
                let want = (u32::from(band_at(r0, col)) * (256 - f)
                    + u32::from(band_at(r1, col)) * f)
                    >> 8;
                assert_eq!(alpha_at(&up, col, row, h), want, "at {col},{row}");
            }
        }
    }

    /// A saturated mask must stay saturated: fully-foreground pixels have to
    /// reach 255, or the subject is blended with its own blurred copy and looks
    /// washed out rather than sharp.
    #[test]
    fn upscaler_preserves_saturation() {
        let mask = vec![1.0f32; NET * NET];
        let (w, h) = (1280, 720);
        let mut up = MaskUpscaler::new(w, MaskSize::SQUARE);
        up.prepare(&mask);
        for row in (0..h).step_by(13) {
            for col in (0..w).step_by(17) {
                assert_eq!(alpha_at(&up, col, row, h), 255, "at {col},{row}");
            }
        }
    }

    #[test]
    fn subject_box_finds_a_blob_and_ignores_specks() {
        let mut mask = vec![0.0f32; NET * NET];
        // A block from (100,80) to (150,200).
        for y in 80..=200 {
            for x in 100..=150 {
                mask[y * NET + x] = 1.0;
            }
        }
        // A speck that must not widen the box.
        mask[10 * NET + 5] = 1.0;

        let (l, t, r, b) = subject_box(&mask, MaskSize::SQUARE, 0.5, 4).expect("a blob is present");
        assert_eq!((l, t, r, b), (100, 80, 150, 200));
    }

    /// An empty mask must report nothing rather than a degenerate box: framing
    /// on it would slam the crop to a corner the moment the subject steps out.
    #[test]
    fn subject_box_of_an_empty_mask_is_none() {
        assert!(subject_box(&vec![0.0f32; NET * NET], MaskSize::SQUARE, 0.5, 4).is_none());
    }

    /// Resampling the whole frame at 1:1 must return the frame.
    #[test]
    fn resampling_the_full_frame_is_a_copy() {
        let (w, h) = (64usize, 32usize);
        let src: Vec<u8> = (0..w * h).map(|i| ((i * 5) % 251) as u8).collect();
        let mut dst = vec![0u8; w * h];
        let mut r = Resampler::new(w);
        r.aim(0.0, w as f32, w);
        r.luma(&src, &mut dst, w, w, h, 0.0, h as f32, h);
        // Bilinear at exact sample points, so only the last row and column can
        // differ by a rounding step where the clamp bites.
        for y in 0..h - 1 {
            for x in 0..w - 1 {
                let (a, b) = (i32::from(dst[y * w + x]), i32::from(src[y * w + x]));
                assert!((a - b).abs() <= 1, "at {x},{y}: {a} vs {b}");
            }
        }
    }

    /// Neither knob may touch anything at zero. A background that shifts a
    /// level the moment a slider exists, without being moved, is the kind of
    /// thing nobody tracks down later.
    #[test]
    fn tint_at_zero_is_a_no_op() {
        let (w, h, ys, uvs) = (32, 16, 40, 40);
        let mut y: Vec<u8> = (0..ys * h).map(|i| (i % 256) as u8).collect();
        let mut uv: Vec<u8> = (0..uvs * h / 2).map(|i| ((i * 7) % 256) as u8).collect();
        let (y0, uv0) = (y.clone(), uv.clone());
        tint(&mut y, &mut uv, w, h, ys, uvs, 0, 0);
        assert_eq!(y, y0, "dim 0 changed luma");
        assert_eq!(uv, uv0, "desat 0 changed chroma");
    }

    #[test]
    fn dim_darkens_luma_and_leaves_colour_alone() {
        let (w, h, ys, uvs) = (16, 8, 16, 16);
        let mut y = vec![200u8; ys * h];
        let mut uv = vec![200u8; uvs * h / 2];
        tint(&mut y, &mut uv, w, h, ys, uvs, 50, 0);
        assert_eq!(y[0], 100, "half brightness");
        assert_eq!(uv[0], 200, "chroma must not move when only dimming");
    }

    /// Full desaturation is grey, which is chroma at the midpoint -- not zero.
    /// Writing 0 here would tint the whole background green.
    #[test]
    fn full_desaturation_lands_on_neutral_grey() {
        let (w, h, ys, uvs) = (16, 8, 16, 16);
        let mut y = vec![120u8; ys * h];
        let mut uv = vec![30u8; uvs * h / 2];
        tint(&mut y, &mut uv, w, h, ys, uvs, 0, 100);
        assert_eq!(uv[0], 128, "grey is 128, not 0");
        assert_eq!(y[0], 120, "luma must not move when only desaturating");
    }

    /// Blurring a flat plane must not change it -- the running sums, the edge
    /// clamping and the reciprocal all have to agree for this to hold.
    #[test]
    fn blur_of_a_flat_plane_is_flat() {
        let (w, h, stride) = (64, 48, 70);
        let mut plane = vec![0u8; stride * h];
        for row in 0..h {
            plane[row * stride..row * stride + w].fill(200);
        }
        let mut scratch = vec![0u8; w * h];
        box_blur(&mut plane, &mut scratch, w, h, stride, 5);
        for row in 0..h {
            for col in 0..w {
                assert_eq!(plane[row * stride + col], 200, "at {col},{row}");
            }
        }
    }

    /// A flat colour must come out the colour it went in. Through the
    /// single-channel blur this red came out 159,171, because every U was
    /// averaged with the Vs beside it.
    #[test]
    fn chroma_blur_keeps_u_and_v_apart() {
        let (w, h) = (64, 24);
        for (u, v) in [(90u8, 240u8), (200, 90), (110, 150)] {
            let mut plane = vec![0u8; w * h];
            for pair in plane.chunks_exact_mut(2) {
                pair.copy_from_slice(&[u, v]);
            }
            let mut scratch = vec![0u8; w * h];
            box_blur_uv(&mut plane, &mut scratch, w, h, w, 6);
            for (i, pair) in plane.chunks_exact(2).enumerate() {
                assert_eq!((pair[0], pair[1]), (u, v), "pair {i} of {u},{v}");
            }
        }
    }

    /// Interleaved, the chroma blur must be exactly the single-channel blur run
    /// on U and V as planes of their own -- and leave the stride's padding be.
    #[test]
    fn chroma_blur_matches_blurring_u_and_v_separately() {
        let (w, h, stride) = (38, 15, 42);
        let n = w / 2;
        let mut plane = vec![0u8; stride * h];
        for row in 0..h {
            for col in 0..stride {
                plane[row * stride + col] = ((row * 29 + col * 53) % 256) as u8;
            }
        }
        for r in [1, 3, 7, 100] {
            let mut want = plane.clone();
            for c in 0..2 {
                let mut channel: Vec<u8> =
                    (0..n * h).map(|i| plane[(i / n) * stride + (i % n) * 2 + c]).collect();
                let mut scratch = vec![0u8; n * h];
                box_blur(&mut channel, &mut scratch, n, h, n, r);
                for i in 0..n * h {
                    want[(i / n) * stride + (i % n) * 2 + c] = channel[i];
                }
            }
            let mut got = plane.clone();
            let mut scratch = vec![0u8; w * h];
            box_blur_uv(&mut got, &mut scratch, w, h, stride, r);
            assert_eq!(got, want, "radius {r}");
        }
    }

    /// Deterministic noise, so a failure reproduces.
    fn noise(seed: u32, len: usize) -> Vec<u8> {
        let mut s = seed | 1;
        (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 24) as u8
            })
            .collect()
    }

    /// The box blur before its second round of speed-ups: a clamp on every
    /// pixel, two walks over the sums, the average in u64. Kept to hold the
    /// current one to the same bytes.
    fn reference_box_blur(plane: &mut [u8], scratch: &mut [u8], w: usize, h: usize, stride: usize, r: usize) {
        if r == 0 || w == 0 || h == 0 {
            return;
        }
        let r = r.min(w - 1).min(h - 1);
        let window = (2 * r + 1) as u64;
        let recip = ((1u64 << 24) + window / 2) / window;
        let avg = |sum: u32| ((u64::from(sum) * recip + (1 << 23)) >> 24) as u8;
        for row in 0..h {
            let src = &plane[row * stride..row * stride + w];
            let dst = &mut scratch[row * w..(row + 1) * w];
            let mut sum: u32 = u32::from(src[0]) * (r + 1) as u32;
            for x in 1..=r {
                sum += u32::from(src[x.min(w - 1)]);
            }
            for x in 0..w {
                dst[x] = avg(sum);
                sum += u32::from(src[(x + r + 1).min(w - 1)]);
                sum -= u32::from(src[x.saturating_sub(r)]);
            }
        }
        let mut sums: Vec<u32> = scratch[..w].iter().map(|&v| u32::from(v) * (r + 1) as u32).collect();
        for y in 1..=r {
            let row = &scratch[y.min(h - 1) * w..][..w];
            for (s, &v) in sums.iter_mut().zip(row) {
                *s += u32::from(v);
            }
        }
        for y in 0..h {
            let out = &mut plane[y * stride..y * stride + w];
            for (o, &s) in out.iter_mut().zip(sums.iter()) {
                *o = avg(s);
            }
            let add = &scratch[(y + r + 1).min(h - 1) * w..][..w];
            let sub = &scratch[y.saturating_sub(r) * w..][..w];
            for ((s, &a), &b) in sums.iter_mut().zip(add).zip(sub) {
                *s = *s + u32::from(a) - u32::from(b);
            }
        }
    }

    /// The same bytes as before, on every shape the edges can take: rows
    /// narrower than the window, a single column, padded strides, a radius past
    /// the plane.
    #[test]
    fn blur_is_what_it_was() {
        for (i, &(w, h, stride)) in [(64, 48, 70), (37, 29, 41), (7, 5, 9), (2, 2, 2), (1, 9, 1), (300, 3, 304)]
            .iter()
            .enumerate()
        {
            let plane = noise(i as u32 + 7, stride * h);
            for r in [1, 2, 3, 6, 12, 54, 108, 5000] {
                let (mut want, mut got) = (plane.clone(), plane.clone());
                let mut scratch = vec![0u8; w * h];
                reference_box_blur(&mut want, &mut scratch, w, h, stride, r);
                box_blur(&mut got, &mut scratch, w, h, stride, r);
                assert_eq!(got, want, "{w}x{h} stride {stride} radius {r}");
            }
        }
    }

    /// The four-tap bilinear the vertical-first resample replaced.
    fn reference_resample(r: &Resampler, src: &[u8], dst: &mut [u8], stride: usize, out_stride: usize,
                          height: usize, top: f32, span: f32, src_rows: usize, channels: usize) {
        for row in 0..height {
            let (y0, y1, yf) = Resampler::rows_for(row, height, top, span, src_rows);
            let (r0, r1) = (y0 * stride, y1 * stride);
            for col in 0..r.width {
                let (x0, x1) = (r.x_idx[col] as usize * channels, r.x_next[col] as usize * channels);
                let xf = u32::from(r.x_frac[col]);
                for b in 0..channels {
                    let t = u32::from(src[r0 + x0 + b]) * (256 - xf) + u32::from(src[r0 + x1 + b]) * xf;
                    let d = u32::from(src[r1 + x0 + b]) * (256 - xf) + u32::from(src[r1 + x1 + b]) * xf;
                    dst[row * out_stride + col * channels + b] = ((t * (256 - yf) + d * yf) >> 16) as u8;
                }
            }
        }
    }

    #[test]
    fn resampling_is_what_it_was() {
        let (sw, sh) = (192usize, 108usize);
        let y = noise(3, sw * sh);
        let uv = noise(5, sw * sh / 2);
        for (ow, oh) in [(128usize, 72usize), (192, 108), (64, 36)] {
            for (x, top, cw, ch) in [(0.0f32, 0.0f32, 192.0f32, 108.0f32), (10.0, 5.0, 128.0, 72.0),
                                     (33.3, 9.1, 96.5, 54.2), (150.0, 80.0, 42.0, 28.0)] {
                let mut r = Resampler::new(ow);
                r.aim(x, cw, sw);
                let (mut want, mut got) = (vec![0u8; ow * oh], vec![0u8; ow * oh]);
                reference_resample(&r, &y, &mut want, sw, ow, oh, top, ch, sh, 1);
                r.luma(&y, &mut got, sw, ow, oh, top, ch, sh);
                assert_eq!(got, want, "luma {ow}x{oh} from {x},{top} {cw}x{ch}");

                let mut r = Resampler::new(ow / 2);
                r.aim(x / 2.0, cw / 2.0, sw / 2);
                let (mut want, mut got) = (vec![0u8; ow * oh / 2], vec![0u8; ow * oh / 2]);
                reference_resample(&r, &uv, &mut want, sw, ow, oh / 2, top / 2.0, ch / 2.0, sh / 2, 2);
                r.chroma(&uv, &mut got, sw, ow, oh / 2, top / 2.0, ch / 2.0, sh / 2);
                assert_eq!(got, want, "chroma {ow}x{oh} from {x},{top} {cw}x{ch}");
            }
        }
    }

    /// The blend in u32, as it was before the lanes were narrowed.
    fn reference_blend(fg: &[u8], bg: &mut [u8], up: &MaskUpscaler, w: usize, h: usize, stride: usize,
                       chroma: bool) {
        for row in 0..h {
            let (m0, m1, vf) = if chroma { up.rows(row * 2, h * 2) } else { up.rows(row, h) };
            for col in 0..w {
                let c = if chroma { col * 2 } else { col };
                let a = (u32::from(m0[c]) * (256 - vf) + u32::from(m1[c]) * vf) >> 8;
                for b in 0..if chroma { 2 } else { 1 } {
                    let i = row * stride + c + b;
                    bg[i] = ((u32::from(fg[i]) * a + u32::from(bg[i]) * (255 - a)) / 255) as u8;
                }
            }
        }
    }

    #[test]
    fn blending_is_what_it_was() {
        let (w, h) = (320usize, 180usize);
        let mask: Vec<f32> = noise(9, NET * NET).iter().map(|&v| f32::from(v) / 255.0).collect();
        for aim in [None, Some((40.0f32, 150.0f32, 30.0f32, 120.0f32))] {
            let mut up = MaskUpscaler::new(w, MaskSize::SQUARE);
            if let Some((a, b, c, d)) = aim {
                up.aim(a, b, c, d);
            }
            up.prepare(&mask);
            let (fg, bg) = (noise(11, w * h), noise(13, w * h));
            let (mut want, mut got) = (bg.clone(), bg.clone());
            reference_blend(&fg, &mut want, &up, w, h, w, false);
            blend_luma(&fg, w, &mut got, &up, w, h, w);
            assert_eq!(got, want, "luma, aimed {aim:?}");

            let (mut want, mut got) = (bg[..w * h / 2].to_vec(), bg[..w * h / 2].to_vec());
            reference_blend(&fg, &mut want, &up, w / 2, h / 2, w, true);
            blend_chroma(&fg, w, &mut got, &up, w / 2, h / 2, w);
            assert_eq!(got, want, "chroma, aimed {aim:?}");
        }
    }

    /// A mask with nobody in most of it, as a real one is: the spans have to
    /// skip exactly the zeros and nothing else, through a framing crop moving
    /// and a subject moving between frames, with the band cleared behind them.
    #[test]
    fn blending_a_sparse_mask_is_what_it_was() {
        let (w, h) = (320usize, 180usize);
        let blob = |cx: f32, cy: f32| -> Vec<f32> {
            (0..NET * NET)
                .map(|i| {
                    let (x, y) = ((i % NET) as f32 - cx, (i / NET) as f32 - cy);
                    (1.4 - (x * x + y * y) / 1600.0).clamp(0.0, 1.0)
                })
                .collect()
        };
        let mut up = MaskUpscaler::new(w, MaskSize::SQUARE);
        let (fg, bg) = (noise(11, w * h), noise(13, w * h));
        for (i, (cx, cy)) in [(60.0, 80.0), (200.0, 120.0), (128.0, 250.0), (-200.0, -200.0), (40.0, 20.0)]
            .into_iter()
            .enumerate()
        {
            if i == 2 {
                up.aim(30.0, 160.0, 20.0, 150.0);
            }
            let mask = blob(cx, cy);
            up.prepare(&mask);
            // The dense reference sees the same band; check the band too, against a fresh upscaler.
            let mut fresh = MaskUpscaler::new(w, MaskSize::SQUARE);
            if i >= 2 {
                fresh.aim(30.0, 160.0, 20.0, 150.0);
            }
            fresh.prepare(&mask);
            assert!(up.band == fresh.band, "band left over from an earlier frame, step {i}");
            let (mut want, mut got) = (bg.clone(), bg.clone());
            reference_blend(&fg, &mut want, &up, w, h, w, false);
            blend_luma(&fg, w, &mut got, &up, w, h, w);
            assert_eq!(got, want, "luma, step {i}");
            let (mut want, mut got) = (bg[..w * h / 2].to_vec(), bg[..w * h / 2].to_vec());
            reference_blend(&fg, &mut want, &up, w / 2, h / 2, w, true);
            blend_chroma(&fg, w, &mut got, &up, w / 2, h / 2, w);
            assert_eq!(got, want, "chroma, step {i}");
        }
        assert!(!up.is_empty());
        up.prepare(&vec![0.0; NET * NET]);
        assert!(up.is_empty() && up.band.iter().all(|&v| v == 0));
    }

    /// The per-pixel model input the column table replaced.
    fn reference_model_input(y_plane: &[u8], uv_plane: &[u8], width: usize, height: usize, y_stride: usize,
                             uv_stride: usize, net: MaskSize, out: &mut [f32]) {
        let (r_plane, rest) = out.split_at_mut(net.len());
        let (g_plane, b_plane) = rest.split_at_mut(net.len());
        for ny in 0..net.h {
            let sy = ny * height / net.h;
            for nx in 0..net.w {
                let sx = nx * width / net.w;
                let uv = (sy / 2) * uv_stride + (sx & !1);
                let (r, g, b) = yuv_to_rgb(y_plane[sy * y_stride + sx], uv_plane[uv], uv_plane[uv + 1]);
                let i = ny * net.w + nx;
                r_plane[i] = r / 255.0;
                g_plane[i] = g / 255.0;
                b_plane[i] = b / 255.0;
            }
        }
    }

    #[test]
    fn model_input_is_what_it_was() {
        for (w, h, stride) in [(640usize, 360usize, 640usize), (1280, 720, 1344), (650, 480, 704)] {
            let (y, uv) = (noise(21, stride * h), noise(23, stride * h / 2));
            for net in [MaskSize::SQUARE, MaskSize { w: 512, h: 288 }] {
                let (mut want, mut got) = (vec![0f32; 3 * net.len()], vec![0f32; 3 * net.len()]);
                reference_model_input(&y, &uv, w, h, stride, stride, net, &mut want);
                write_model_input(&y, &uv, w, h, stride, stride, net, &mut got);
                assert!(want.iter().zip(&got).all(|(a, b)| a.to_bits() == b.to_bits()), "{w}x{h} into {net:?}");
            }
        }
    }

    /// Reading the sharp frame from another buffer, as the daemon does from the
    /// camera's, must blur to the bytes blurring a copy of it in place does.
    #[test]
    fn blurring_from_a_source_matches_blurring_in_place() {
        let (w, h) = (320usize, 180usize);
        let (y0, uv0) = room(w, h);
        let (sy, suv) = (w + 64, w + 64);
        let mut ys = vec![0u8; sy * h];
        let mut uvs = vec![0u8; suv * h / 2];
        for row in 0..h {
            ys[row * sy..][..w].copy_from_slice(&y0[row * w..][..w]);
        }
        for row in 0..h / 2 {
            uvs[row * suv..][..w].copy_from_slice(&uv0[row * w..][..w]);
        }
        let mask: Vec<f32> = (0..NET * NET)
            .map(|i| if (i % NET) > 100 && (i % NET) < 160 && i / NET > 60 { 1.0 } else { 0.0 })
            .collect();
        let mut up = MaskUpscaler::new(w, MaskSize::SQUARE);
        up.prepare(&mask);
        for r in [6, 20, 72] {
            let (mut y, mut uv) = (y0.clone(), uv0.clone());
            Blur::new(w, h).apply_filled(&mut y, &mut uv, w, h, w, w, r, 2, &mut crate::fill::Fill::new(), &up);
            let (mut y2, mut uv2) = (vec![7u8; w * h], vec![7u8; w * h / 2]);
            Blur::new(w, h).apply_filled_from((&ys, &uvs, sy, suv), &mut y2, &mut uv2, w, h, w, w, r, 2,
                                              &mut crate::fill::Fill::new(), &up);
            assert!(y == y2 && uv == uv2, "radius {r}");
        }
    }

    /// A frame with something in it for a blur to get wrong: gradients, hard
    /// edges, noise, and chroma that is actually coloured.
    fn room(w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
        let n = noise(17, w * h);
        let mut y = vec![0u8; w * h];
        for row in 0..h {
            for col in 0..w {
                let edge = if (col / 47 + row / 31) % 3 == 0 { 40 } else { 0 };
                let v = (col * 180 / w + row * 60 / h) as i32 + edge + i32::from(n[row * w + col] % 9) - 4;
                y[row * w + col] = v.clamp(16, 235) as u8;
            }
        }
        let mut uv = vec![0u8; w * h / 2];
        for (i, pair) in uv.chunks_exact_mut(2).enumerate() {
            let (u, v) = [(90, 240), (200, 90), (60, 60), (128, 128)][(i % (w / 2)) * 4 / (w / 2)];
            let jitter = i32::from(n[i] % 5) - 2;
            pair[0] = (u + jitter) as u8;
            pair[1] = (v + jitter) as u8;
        }
        (y, uv)
    }

    /// Worst difference in levels, and PSNR in dB.
    fn difference(a: &[u8], b: &[u8]) -> (u8, f64) {
        let worst = a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
        let mse = a.iter().zip(b).map(|(x, y)| f64::from(x.abs_diff(*y)).powi(2)).sum::<f64>() / a.len() as f64;
        (worst, if mse == 0.0 { f64::INFINITY } else { 10.0 * (255.0 * 255.0 / mse).log10() })
    }

    /// Shrinking and stretching must not move a flat colour by a level. A bias
    /// here would be the 199-for-200 darkening again, on every background.
    #[test]
    fn reduced_blur_of_a_flat_colour_is_that_colour() {
        let (w, h) = (640, 360);
        for r in [12, 108] {
            let mut y = vec![200u8; w * h];
            let mut uv: Vec<u8> = [90u8, 240].repeat(w * h / 4);
            Blur::new(w, h).apply(&mut y, &mut uv, w, h, w, w, r, 2);
            assert!(y.iter().all(|&v| v == 200), "luma moved at radius {r}");
            assert!(uv.chunks_exact(2).all(|p| p == [90, 240]), "chroma moved at radius {r}");
        }
    }

    /// Where it shrinks, the result must stay indistinguishable from the
    /// full-size blur: a few levels at worst, in a picture that is blurred.
    #[test]
    fn reduced_blur_stays_close_to_full_size() {
        let (w, h) = (1280, 720);
        let (y0, uv0) = room(w, h);
        for (r, factor) in [(10, 2), (12, 2), (47, 2), (48, 4), (108, 4)] {
            assert_eq!(Blur::factor(w, h, r), factor, "factor for radius {r}");
            let (mut full_y, mut full_uv) = (y0.clone(), uv0.clone());
            let mut scratch = vec![0u8; w * h];
            for _ in 0..2 {
                box_blur(&mut full_y, &mut scratch, w, h, w, r);
                box_blur_uv(&mut full_uv, &mut scratch, w, h / 2, w, r / 2);
            }
            let (mut y, mut uv) = (y0.clone(), uv0.clone());
            Blur::new(w, h).apply(&mut y, &mut uv, w, h, w, w, r, 2);
            let (worst_y, psnr_y) = difference(&y, &full_y);
            let (worst_uv, psnr_uv) = difference(&uv, &full_uv);
            assert!(worst_y <= 4 && psnr_y >= 49.0, "radius {r}: luma {worst_y} levels, {psnr_y:.1} dB");
            assert!(worst_uv <= 4 && psnr_uv >= 49.0, "radius {r}: chroma {worst_uv} levels, {psnr_uv:.1} dB");
        }
    }

    /// Below the thresholds, or on a frame the factor does not divide, the blur
    /// is the full-size one exactly.
    #[test]
    fn reduced_blur_falls_back_to_full_size() {
        assert_eq!(Blur::factor(1280, 720, 9), 1);
        assert_eq!(Blur::factor(1280, 720, 108), 4);
        assert_eq!(Blur::factor(1282, 720, 108), 1, "1282 does not halve into even chroma");
        assert_eq!(Blur::factor(1284, 720, 108), 2, "1284 halves, but not twice");
        let (w, h) = (322, 180);
        let (y0, uv0) = room(w, h);
        let (mut want_y, mut want_uv) = (y0.clone(), uv0.clone());
        let mut scratch = vec![0u8; w * h];
        for _ in 0..2 {
            box_blur(&mut want_y, &mut scratch, w, h, w, 20);
            box_blur_uv(&mut want_uv, &mut scratch, w, h / 2, w, 10);
        }
        let (mut y, mut uv) = (y0.clone(), uv0.clone());
        Blur::new(w, h).apply(&mut y, &mut uv, w, h, w, w, 20, 2);
        assert_eq!((y, uv), (want_y, want_uv));
    }

    /// Every dispatched function computed both ways: the AVX2 copy the tests
    /// otherwise run on this machine, and the baseline copy an older CPU gets.
    /// They are the same source compiled twice, and must give the same bytes.
    #[test]
    fn the_avx2_and_baseline_copies_agree() {
        fn both<T: PartialEq + std::fmt::Debug>(what: &str, run: impl Fn() -> T) {
            let fast = run();
            crate::BASELINE_ONLY.with(|b| b.set(true));
            let baseline = run();
            crate::BASELINE_ONLY.with(|b| b.set(false));
            assert!(fast == baseline, "{what}: the two copies differ");
        }
        let (w, h) = (640, 360);
        let (y0, uv0) = room(w, h);
        for r in [3, 12, 64] {
            both("box_blur", || {
                let mut y = y0.clone();
                box_blur(&mut y, &mut vec![0u8; w * h], w, h, w, r);
                y
            });
            both("box_blur_uv", || {
                let mut uv = uv0.clone();
                box_blur_uv(&mut uv, &mut vec![0u8; w * h], w, h / 2, w, r);
                uv
            });
            both("Blur::apply", || {
                let (mut y, mut uv) = (y0.clone(), uv0.clone());
                Blur::new(w, h).apply(&mut y, &mut uv, w, h, w, w, r, 2);
                (y, uv)
            });
        }
        let mask: Vec<f32> = noise(9, NET * NET).iter().map(|&v| f32::from(v) / 255.0).collect();
        let mut up = MaskUpscaler::new(w, MaskSize::SQUARE);
        up.prepare(&mask);
        both("blend_luma", || {
            let mut bg = uv0.repeat(2);
            blend_luma(&y0, w, &mut bg, &up, w, h, w);
            bg
        });
        both("blend_chroma", || {
            let mut bg = y0[..w * h / 2].to_vec();
            blend_chroma(&uv0, w, &mut bg, &up, w / 2, h / 2, w);
            bg
        });
        both("write_model_input", || {
            let mut out = vec![0f32; 3 * NET * NET];
            write_model_input(&y0, &uv0, w, h, w, w, MaskSize::SQUARE, &mut out);
            out.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        });
        both("MaskUpscaler::prepare", || {
            let mut u = MaskUpscaler::new(w, MaskSize::SQUARE);
            u.prepare(&mask);
            u.band
        });
        both("Resampler::luma", || {
            let mut r = Resampler::new(w / 2);
            r.aim(17.3, 420.5, w);
            let mut out = vec![0u8; (w / 2) * (h / 2)];
            r.luma(&y0, &mut out, w, w / 2, h / 2, 11.2, 240.0, h);
            out
        });
        both("Resampler::chroma", || {
            let mut r = Resampler::new(w / 4);
            r.aim(8.6, 210.2, w / 2);
            let mut out = vec![0u8; (w / 2) * (h / 4)];
            r.chroma(&uv0, &mut out, w, w / 2, h / 4, 5.6, 120.0, h / 2);
            out
        });
        both("tint", || {
            let (mut y, mut uv) = (y0.clone(), uv0.clone());
            tint(&mut y, &mut uv, w, h, w, w, 37, 63);
            (y, uv)
        });
        both("Fill", || {
            let (mut y, mut uv) = (y0.clone(), uv0.clone());
            let mut f = crate::fill::Fill::new();
            Blur::new(w, h).apply_filled(&mut y, &mut uv, w, h, w, w, 24, 1, &mut f, &up);
            (y, uv)
        });
        both("MaskFilter", || {
            let mut f1 = crate::mask::MaskFilter::motion_adaptive(3.0, 0.95, 0.7, NET * NET);
            let mut m1 = mask.clone();
            f1.apply(&mut m1);
            let mut m2: Vec<f32> = mask.iter().map(|&v| (v * 0.8 + 0.1).min(1.0)).collect();
            f1.apply(&mut m2);
            m2.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        });
    }

    /// The fast blur must match a naive box blur with the same edge clamping.
    #[test]
    fn blur_matches_a_naive_box() {
        let (w, h, stride, r) = (37, 29, 41, 4);
        let mut plane = vec![0u8; stride * h];
        for row in 0..h {
            for col in 0..w {
                plane[row * stride + col] = ((row * 7 + col * 13) % 256) as u8;
            }
        }
        let original = plane.clone();

        let mut naive = vec![0u8; w * h];
        for row in 0..h {
            for col in 0..w {
                let mut sum = 0u32;
                for dy in -(r as isize)..=(r as isize) {
                    for dx in -(r as isize)..=(r as isize) {
                        let y = (row as isize + dy).clamp(0, h as isize - 1) as usize;
                        let x = (col as isize + dx).clamp(0, w as isize - 1) as usize;
                        sum += u32::from(original[y * stride + x]);
                    }
                }
                naive[row * w + col] = (sum / ((2 * r + 1) * (2 * r + 1)) as u32) as u8;
            }
        }

        let mut scratch = vec![0u8; w * h];
        box_blur(&mut plane, &mut scratch, w, h, stride, r);
        for row in 0..h {
            for col in 0..w {
                let got = i32::from(plane[row * stride + col]);
                let want = i32::from(naive[row * w + col]);
                // Separable rounds twice where the naive version rounds once.
                assert!((got - want).abs() <= 2, "at {col},{row}: {got} vs {want}");
            }
        }
    }
}

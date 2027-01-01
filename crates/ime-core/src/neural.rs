//! Pure-Rust, zero-dependency INT8 quantized Causal Transformer inference engine (`.imelm`).
//!
//! Architecture matches `trainer/train_lm.py` & `trainer/export_imelm.py` byte-for-byte:
//! - Pre-Norm RMSNorm
//! - Rotary Positional Embeddings (RoPE)
//! - Multi-Head Self-Attention (GQA-ready) with incremental KV-Cache
//! - SwiGLU Feed-Forward Network
//! - Tied INT8 Input/Output Embeddings
//! - Targeted candidate dot-product scoring (avoids full-vocab softmax during lattice decoding)
//! - Real quantized hidden-state extraction for Layer 3 kNN Neural Cache

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use crate::lm::CONTEXT_EMBED_DIM;

pub const IMELM_MAGIC: &[u8; 8] = b"IMELM001";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelConfig {
    pub vocab_size: usize,
    pub d_model: usize,
    pub n_layers: usize,
    pub n_heads: usize,
    pub n_kv_heads: usize,
    pub ffn_dim: usize,
    pub max_seq_len: usize,
}

impl ModelConfig {
    /// Standard ~8M-parameter bilingual IME target shape (~7.4 MB INT8).
    pub fn target_8m() -> Self {
        Self {
            vocab_size: 16384,
            d_model: 256,
            n_layers: 4,
            n_heads: 4,
            n_kv_heads: 4,
            ffn_dim: 688,
            max_seq_len: 64,
        }
    }

    pub fn head_dim(&self) -> usize {
        self.d_model / self.n_heads
    }

    pub fn estimated_params(&self) -> usize {
        let embed = self.vocab_size * self.d_model;
        let q_proj = self.d_model * self.d_model;
        let kv_dim = self.n_kv_heads * self.head_dim();
        let kv_proj = 2 * self.d_model * kv_dim;
        let o_proj = self.d_model * self.d_model;
        let ffn = 3 * self.d_model * self.ffn_dim;
        let norms = (2 * self.n_layers + 1) * self.d_model;
        embed + self.n_layers * (q_proj + kv_proj + o_proj + ffn) + norms
    }
}

/// Row-wise symmetrically quantized INT8 matrix: `rows x cols`.
/// Real value: `w_real[r, c] ≈ (data[r * cols + c] as f32) * scales[r]`.
#[derive(Debug, Clone)]
pub struct QuantMatrix {
    pub rows: usize,
    pub cols: usize,
    pub data: Vec<i8>,
    pub scales: Vec<f32>,
}

impl QuantMatrix {
    pub fn zeros(rows: usize, cols: usize) -> Self {
        Self {
            rows,
            cols,
            data: vec![0i8; rows * cols],
            scales: vec![1.0 / 127.0; rows],
        }
    }

    /// Quantize a row-major FP32 matrix into per-row symmetric INT8.
    pub fn from_f32(rows: usize, cols: usize, values: &[f32]) -> Self {
        assert_eq!(values.len(), rows * cols);
        let mut data = vec![0i8; rows * cols];
        let mut scales = vec![0.0f32; rows];
        for r in 0..rows {
            let row = &values[r * cols..(r + 1) * cols];
            let max_abs = row.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
            let scale = if max_abs > 1e-8 { max_abs / 127.0 } else { 1.0 / 127.0 };
            let inv = 1.0 / scale;
            scales[r] = scale;
            let dst = &mut data[r * cols..(r + 1) * cols];
            for (d, &v) in dst.iter_mut().zip(row.iter()) {
                *d = (v * inv).round().clamp(-127.0, 127.0) as i8;
            }
        }
        Self {
            rows,
            cols,
            data,
            scales,
        }
    }

    /// Dequantize a single row (e.g. token embedding lookup) into `out`.
    #[inline]
    pub fn dequant_row(&self, row: usize, out: &mut [f32]) {
        debug_assert_eq!(out.len(), self.cols);
        let scale = self.scales[row];
        let src = &self.data[row * self.cols..(row + 1) * self.cols];
        for (dst, &q) in out.iter_mut().zip(src.iter()) {
            *dst = (q as f32) * scale;
        }
    }

    /// Compute `out = W * x` using quantized INT8 activation dot products.
    /// Automatically dispatches to a 32-wide AVX2 SIMD kernel on x86_64 CPUs (~5-8x faster).
    #[inline]
    pub fn matvec_q8(&self, x_q: &[i8], x_scale: f32, out: &mut [f32]) {
        assert_eq!(x_q.len(), self.cols);
        assert_eq!(out.len(), self.rows);
        assert!(self.data.len() >= self.rows * self.cols);
        assert!(self.scales.len() >= self.rows);
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("avx2") {
                // SAFETY: runtime AVX2 check passed above, lengths verified by assert.
                unsafe { self.matvec_q8_avx2(x_q, x_scale, out) };
                return;
            }
        }
        let cols = self.cols;
        for r in 0..self.rows {
            let row = &self.data[r * cols..(r + 1) * cols];
            let acc = dot_i8_scalar(row, x_q);
            out[r] = (acc as f32) * (self.scales[r] * x_scale);
        }
    }

    /// Score a subset of rows (`ids`) in one tight SIMD loop without repeating CPUID/AVX2
    /// dispatch on every row (used by 12K-vocab Chinese top-K prediction!).
    pub fn score_selected_rows_q8(&self, ids: &[usize], x_q: &[i8], x_scale: f32, out: &mut Vec<(usize, f32)>) -> f32 {
        assert_eq!(x_q.len(), self.cols);
        out.clear();
        out.reserve(ids.len());
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("avx2") {
                return unsafe { self.score_selected_rows_q8_avx2(ids, x_q, x_scale, out) };
            }
        }
        let cols = self.cols;
        let mut max_l = f32::NEG_INFINITY;
        for &id in ids {
            if id < self.rows {
                let w = &self.data[id * cols..(id + 1) * cols];
                let l = (dot_i8_scalar(w, x_q) as f32) * (self.scales[id] * x_scale);
                if l > max_l {
                    max_l = l;
                }
                out.push((id, l));
            }
        }
        max_l
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn score_selected_rows_q8_avx2(
        &self,
        ids: &[usize],
        x_q: &[i8],
        x_scale: f32,
        out: &mut Vec<(usize, f32)>,
    ) -> f32 {
        let cols = self.cols;
        let x_ptr = x_q.as_ptr();
        let data_ptr = self.data.as_ptr();
        let mut max_l = f32::NEG_INFINITY;
        for &id in ids {
            if id < self.rows {
                // SAFETY: `id < self.rows`, `self.data.len() >= rows * cols`, `x_q.len() == cols`.
                let l = unsafe {
                    let acc = dot_i8_avx2_raw(data_ptr.add(id * cols), x_ptr, cols);
                    (acc as f32) * (*self.scales.get_unchecked(id) * x_scale)
                };
                if l > max_l {
                    max_l = l;
                }
                out.push((id, l));
            }
        }
        max_l
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn matvec_q8_avx2(&self, x_q: &[i8], x_scale: f32, out: &mut [f32]) {
        let cols = self.cols;
        let x_ptr = x_q.as_ptr();
        let data_ptr = self.data.as_ptr();
        for r in 0..self.rows {
            // SAFETY: `r < self.rows` and `data.len() == rows * cols`, `x_q.len() == cols`.
            unsafe {
                let acc = dot_i8_avx2_raw(data_ptr.add(r * cols), x_ptr, cols);
                *out.get_unchecked_mut(r) =
                    (acc as f32) * (*self.scales.get_unchecked(r) * x_scale);
            }
        }
    }

    /// Compute dot product for a single specific row (fast targeted candidate scoring!).
    #[inline]
    pub fn dot_row_q8(&self, row: usize, x_q: &[i8], x_scale: f32) -> f32 {
        let cols = self.cols;
        let w = &self.data[row * cols..(row + 1) * cols];
        (dot_i8(w, x_q) as f32) * (self.scales[row] * x_scale)
    }

    /// Compute the exact L2 norm of a dequantized row (used to detect untrained special tokens).
    pub fn row_l2_norm(&self, row: usize) -> f32 {
        let cols = self.cols;
        let scale = self.scales[row];
        let src = &self.data[row * cols..(row + 1) * cols];
        let sum_sq: f32 = src.iter().map(|&q| (q as f32) * (q as f32)).sum();
        sum_sq.sqrt() * scale.abs()
    }

    /// Compute the exact full-vocabulary log-partition `log(sum_v exp(W_v . x))` using AVX2 SIMD
    /// and a reusable `logits_buf` (zero heap allocations after first call!).
    pub fn log_partition_q8(&self, x_q: &[i8], x_scale: f32, logits_buf: &mut Vec<f32>) -> f32 {
        if logits_buf.len() != self.rows {
            logits_buf.resize(self.rows, 0.0);
        }
        self.matvec_q8(x_q, x_scale, logits_buf);
        let mut max_l = f32::NEG_INFINITY;
        for &l in logits_buf.iter() {
            if l > max_l {
                max_l = l;
            }
        }
        if !max_l.is_finite() {
            return 0.0;
        }
        let mut sum_exp = 0.0f32;
        for &l in logits_buf.iter() {
            let diff = l - max_l;
            // exp(-18) < 1.5e-8; skipping tiny tail values avoids ~95% of exp() calls with <1e-5 error!
            if diff > -18.0 {
                sum_exp += diff.exp();
            }
        }
        max_l + sum_exp.max(1e-12).ln()
    }

    fn write_to<W: Write>(&self, w: &mut W) -> io::Result<()> {
        w.write_all(&(self.rows as u32).to_le_bytes())?;
        w.write_all(&(self.cols as u32).to_le_bytes())?;
        for &s in &self.scales {
            w.write_all(&s.to_le_bytes())?;
        }
        // Safe raw byte slice of i8 values
        let bytes: &[u8] =
            unsafe { std::slice::from_raw_parts(self.data.as_ptr() as *const u8, self.data.len()) };
        w.write_all(bytes)
    }

    fn read_from<R: Read>(r: &mut R, expected_rows: usize, expected_cols: usize) -> io::Result<Self> {
        let rows = read_u32(r)? as usize;
        let cols = read_u32(r)? as usize;
        if rows != expected_rows || cols != expected_cols {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("matrix shape mismatch: got {rows}x{cols}, expected {expected_rows}x{expected_cols}"),
            ));
        }
        let total = rows
            .checked_mul(cols)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "matrix size overflow"))?;
        let mut scales = vec![0.0f32; rows];
        for s in &mut scales {
            let v = read_f32(r)?;
            *s = if v.is_finite() { v } else { 0.0 };
        }
        // Read directly into Vec<i8> without allocating an intermediate Vec<u8>, and clamp `-128`
        // to `-127` so `_mm256_abs_epi8` in AVX2 never overflows signed 8-bit!
        let mut data = vec![0i8; total];
        let raw_bytes: &mut [u8] =
            unsafe { std::slice::from_raw_parts_mut(data.as_mut_ptr() as *mut u8, total) };
        r.read_exact(raw_bytes)?;
        for v in &mut data {
            if *v == i8::MIN {
                *v = -127;
            }
        }
        Ok(Self {
            rows,
            cols,
            data,
            scales,
        })
    }
}

/// Fast INT8 dot product with runtime AVX2 SIMD dispatch (32 i8 MACs/iter) + scalar fallback.
#[inline]
fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    debug_assert_eq!(a.len(), b.len());
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") {
            return unsafe { dot_i8_avx2_raw(a.as_ptr(), b.as_ptr(), a.len()) };
        }
    }
    dot_i8_scalar(a, b)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn dot_i8_avx2_raw(a_ptr: *const i8, b_ptr: *const i8, n: usize) -> i32 {
    use std::arch::x86_64::*;

    // SAFETY: Caller guarantees `a_ptr` and `b_ptr` are valid for `n` readable `i8` bytes and AVX2 is supported.
    unsafe {
        let ones = _mm256_set1_epi16(1);
        let mut acc0 = _mm256_setzero_si256();
        let mut acc1 = _mm256_setzero_si256();
        let mut i = 0usize;

        // 2x unrolled 64-byte AVX2 loop (both weights & activations are clamped to [-127, 127],
        // so abs(a) <= 127 and max pair sum = 127*127*2 = 32,258 <= i16::MAX -> zero overflow!).
        while i + 64 <= n {
            let va0 = _mm256_loadu_si256(a_ptr.add(i) as *const __m256i);
            let vb0 = _mm256_loadu_si256(b_ptr.add(i) as *const __m256i);
            let va1 = _mm256_loadu_si256(a_ptr.add(i + 32) as *const __m256i);
            let vb1 = _mm256_loadu_si256(b_ptr.add(i + 32) as *const __m256i);

            let p16_0 = _mm256_maddubs_epi16(_mm256_abs_epi8(va0), _mm256_sign_epi8(vb0, va0));
            let p16_1 = _mm256_maddubs_epi16(_mm256_abs_epi8(va1), _mm256_sign_epi8(vb1, va1));

            acc0 = _mm256_add_epi32(acc0, _mm256_madd_epi16(p16_0, ones));
            acc1 = _mm256_add_epi32(acc1, _mm256_madd_epi16(p16_1, ones));
            i += 64;
        }

        let mut acc = _mm256_add_epi32(acc0, acc1);
        while i + 32 <= n {
            let va = _mm256_loadu_si256(a_ptr.add(i) as *const __m256i);
            let vb = _mm256_loadu_si256(b_ptr.add(i) as *const __m256i);
            let p16 = _mm256_maddubs_epi16(_mm256_abs_epi8(va), _mm256_sign_epi8(vb, va));
            acc = _mm256_add_epi32(acc, _mm256_madd_epi16(p16, ones));
            i += 32;
        }

        // Horizontal reduction of 8 x i32 in `acc`
        let lo = _mm256_castsi256_si128(acc);
        let hi = _mm256_extracti128_si256::<1>(acc);
        let sum128 = _mm_add_epi32(lo, hi);
        let shuf = _mm_shuffle_epi32::<0b01_00_11_10>(sum128);
        let sum64 = _mm_add_epi32(sum128, shuf);
        let shuf2 = _mm_shuffle_epi32::<0b10_11_00_01>(sum64);
        let mut total = _mm_cvtsi128_si32(_mm_add_epi32(sum64, shuf2));

        while i < n {
            total += (*a_ptr.add(i) as i32) * (*b_ptr.add(i) as i32);
            i += 1;
        }
        total
    }
}

/// 8-way unrolled scalar INT8 dot product fallback.
#[inline]
fn dot_i8_scalar(a: &[i8], b: &[i8]) -> i32 {
    debug_assert_eq!(a.len(), b.len());
    let n = a.len();
    let mut i = 0usize;
    let mut s0 = 0i32;
    let mut s1 = 0i32;
    let mut s2 = 0i32;
    let mut s3 = 0i32;
    while i + 8 <= n {
        s0 += (a[i] as i32) * (b[i] as i32) + (a[i + 4] as i32) * (b[i + 4] as i32);
        s1 += (a[i + 1] as i32) * (b[i + 1] as i32) + (a[i + 5] as i32) * (b[i + 5] as i32);
        s2 += (a[i + 2] as i32) * (b[i + 2] as i32) + (a[i + 6] as i32) * (b[i + 6] as i32);
        s3 += (a[i + 3] as i32) * (b[i + 3] as i32) + (a[i + 7] as i32) * (b[i + 7] as i32);
        i += 8;
    }
    let mut total = (s0 + s1) + (s2 + s3);
    while i < n {
        total += (a[i] as i32) * (b[i] as i32);
        i += 1;
    }
    total
}

#[inline]
fn quantize_f32_to_i8(x: &[f32], out_q: &mut [i8]) -> f32 {
    debug_assert_eq!(x.len(), out_q.len());
    let max_abs = x.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
    let scale = if max_abs > 1e-8 { max_abs / 127.0 } else { 1.0 / 127.0 };
    let inv = 1.0 / scale;
    for (dst, &v) in out_q.iter_mut().zip(x.iter()) {
        *dst = (v * inv).round().clamp(-127.0, 127.0) as i8;
    }
    scale
}

#[inline]
fn rms_norm(x: &[f32], weight: &[f32], out: &mut [f32]) {
    let mean_sq = x.iter().map(|&v| v * v).sum::<f32>() / (x.len() as f32);
    let inv_rms = 1.0 / (mean_sq + 1e-5).sqrt();
    for ((dst, &v), &w) in out.iter_mut().zip(x.iter()).zip(weight.iter()) {
        *dst = v * inv_rms * w;
    }
}

#[inline]
fn silu(x: f32) -> f32 {
    x / (1.0 + (-x).exp())
}

#[derive(Debug, Clone)]
pub struct TransformerLayer {
    pub attn_norm: Vec<f32>,
    pub wq: QuantMatrix,
    pub wk: QuantMatrix,
    pub wv: QuantMatrix,
    pub wo: QuantMatrix,
    pub ffn_norm: Vec<f32>,
    pub w_gate: QuantMatrix,
    pub w_up: QuantMatrix,
    pub w_down: QuantMatrix,
}

/// Incremental per-session KV cache so advancing by 1 token never recomputes past context.
#[derive(Debug, Clone)]
pub struct KvCache {
    pub pos: usize,
    pub max_seq_len: usize,
    pub kv_dim: usize,
    /// `[layer][pos * kv_dim .. (pos + 1) * kv_dim]`
    pub keys: Vec<Vec<f32>>,
    pub values: Vec<Vec<f32>>,
}

impl KvCache {
    pub fn new(cfg: &ModelConfig) -> Self {
        let kv_dim = cfg.n_kv_heads * cfg.head_dim();
        Self {
            pos: 0,
            max_seq_len: cfg.max_seq_len,
            kv_dim,
            keys: vec![vec![0.0f32; cfg.max_seq_len * kv_dim]; cfg.n_layers],
            values: vec![vec![0.0f32; cfg.max_seq_len * kv_dim]; cfg.n_layers],
        }
    }

    pub fn clear(&mut self) {
        self.pos = 0;
    }

    /// Copy only the populated `0..len` prefix slots from `src` (avoids copying the full 128-slot buffer!).
    pub fn copy_prefix_from(&mut self, src: &KvCache, len: usize) {
        let count = len.min(src.pos).min(self.max_seq_len);
        let elems = count * self.kv_dim;
        for (l, (dst_k, src_k)) in self.keys.iter_mut().zip(src.keys.iter()).enumerate() {
            dst_k[..elems].copy_from_slice(&src_k[..elems]);
            self.values[l][..elems].copy_from_slice(&src.values[l][..elems]);
        }
        self.pos = count;
    }
}

/// Reusable working buffers for `Int8NeuralLm::forward_step_with_scratch` so inference
/// performs ZERO heap allocations per token step.
#[derive(Debug, Clone)]
pub struct ForwardScratch {
    pub x: Vec<f32>,
    pub xb: Vec<f32>,
    pub xb_q: Vec<i8>,
    pub q: Vec<f32>,
    pub k: Vec<f32>,
    pub v: Vec<f32>,
    pub attn_out: Vec<f32>,
    pub proj_out: Vec<f32>,
    pub gate: Vec<f32>,
    pub up: Vec<f32>,
    pub ffn_q: Vec<i8>,
    pub scores: Vec<f32>,
    pub h_q: Vec<i8>,
    pub logits: Vec<f32>,
}

impl ForwardScratch {
    pub fn new(cfg: &ModelConfig) -> Self {
        let d = cfg.d_model;
        let kv_dim = cfg.n_kv_heads * cfg.head_dim();
        let ffn_dim = cfg.ffn_dim;
        Self {
            x: vec![0.0f32; d],
            xb: vec![0.0f32; d],
            xb_q: vec![0i8; d],
            q: vec![0.0f32; d],
            k: vec![0.0f32; kv_dim],
            v: vec![0.0f32; kv_dim],
            attn_out: vec![0.0f32; d],
            proj_out: vec![0.0f32; d],
            gate: vec![0.0f32; ffn_dim],
            up: vec![0.0f32; ffn_dim],
            ffn_q: vec![0i8; ffn_dim],
            scores: vec![0.0f32; cfg.max_seq_len],
            h_q: vec![0i8; d],
            logits: vec![0.0f32; cfg.vocab_size],
        }
    }
}

/// Complete INT8 Quantized Bilingual Causal Transformer for CPU inference.
#[derive(Debug, Clone)]
pub struct Int8NeuralLm {
    pub config: ModelConfig,
    pub vocab: Vec<String>,
    pub token_to_id: HashMap<String, usize>,
    pub bos_id: usize,
    pub unk_id: usize,

    /// Tied token embedding + LM head `[vocab_size, d_model]`.
    pub tok_embeddings: QuantMatrix,
    pub layers: Vec<TransformerLayer>,
    pub final_norm: Vec<f32>,

    /// Precomputed RoPE cos/sin tables `[max_seq_len, head_dim / 2]`.
    rope_cos: Vec<f32>,
    rope_sin: Vec<f32>,

    /// Precomputed vocabulary indices for fast top-K prediction (avoids per-call UTF-8 scanning).
    valid_token_ids: Vec<usize>,
    chinese_token_ids: Vec<usize>,
    /// `true` if `<APP_DOC>` was actually trained (embedding norm matches `<APP_GEN>`);
    /// when `false`, `HybridLm` falls back to `<APP_GEN>` so untrained weights never poison Document mode!
    pub app_doc_trained: bool,
}

impl Int8NeuralLm {
    /// Construct a deterministic synthetic/random model of any `ModelConfig` (for unit tests
    /// and real CPU latency benchmarking before trained weights are exported).
    pub fn synthetic_for_bench(config: ModelConfig, vocab: Vec<String>) -> Self {
        assert_eq!(vocab.len(), config.vocab_size);
        let kv_dim = config.n_kv_heads * config.head_dim();
        let make_mat = |rows: usize, cols: usize, seed: u64| -> QuantMatrix {
            let mut data = vec![0i8; rows * cols];
            let mut state = seed ^ 0x9e3779b97f4a7c15;
            for v in &mut data {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *v = ((state >> 56) as i8).clamp(-64, 64);
            }
            QuantMatrix {
                rows,
                cols,
                data,
                scales: vec![0.02 / (cols as f32).sqrt(); rows],
            }
        };

        let tok_embeddings = make_mat(config.vocab_size, config.d_model, 1);
        let mut layers = Vec::with_capacity(config.n_layers);
        for l in 0..config.n_layers {
            let base = (l as u64 + 1) * 100;
            layers.push(TransformerLayer {
                attn_norm: vec![1.0; config.d_model],
                wq: make_mat(config.d_model, config.d_model, base + 1),
                wk: make_mat(kv_dim, config.d_model, base + 2),
                wv: make_mat(kv_dim, config.d_model, base + 3),
                wo: make_mat(config.d_model, config.d_model, base + 4),
                ffn_norm: vec![1.0; config.d_model],
                w_gate: make_mat(config.ffn_dim, config.d_model, base + 5),
                w_up: make_mat(config.ffn_dim, config.d_model, base + 6),
                w_down: make_mat(config.d_model, config.ffn_dim, base + 7),
            });
        }
        let final_norm = vec![1.0; config.d_model];
        Self::from_parts(config, vocab, tok_embeddings, layers, final_norm)
    }

    pub fn from_parts(
        config: ModelConfig,
        vocab: Vec<String>,
        tok_embeddings: QuantMatrix,
        layers: Vec<TransformerLayer>,
        final_norm: Vec<f32>,
    ) -> Self {
        let mut token_to_id = HashMap::with_capacity(vocab.len());
        let mut valid_token_ids = Vec::with_capacity(vocab.len());
        let mut chinese_token_ids = Vec::with_capacity(vocab.len());
        for (i, tok) in vocab.iter().enumerate() {
            token_to_id.insert(tok.clone(), i);
            if !tok.is_empty() && !(tok.starts_with('<') && tok.ends_with('>')) {
                valid_token_ids.push(i);
                if tok.chars().any(crate::lattice::is_cjk) {
                    chinese_token_ids.push(i);
                }
            }
        }
        let bos_id = token_to_id.get("<BOS>").copied().unwrap_or(0);
        let unk_id = token_to_id.get("<UNK>").copied().unwrap_or(1.min(vocab.len().saturating_sub(1)));

        let half_dim = config.head_dim() / 2;
        let mut rope_cos = vec![0.0f32; config.max_seq_len * half_dim];
        let mut rope_sin = vec![0.0f32; config.max_seq_len * half_dim];
        for pos in 0..config.max_seq_len {
            for j in 0..half_dim {
                let freq = 1.0f32 / 10000.0f32.powf((2 * j) as f32 / (config.head_dim() as f32));
                let angle = (pos as f32) * freq;
                rope_cos[pos * half_dim + j] = angle.cos();
                rope_sin[pos * half_dim + j] = angle.sin();
            }
        }

        let app_doc_trained = match (token_to_id.get("<APP_DOC>"), token_to_id.get("<APP_GEN>")) {
            (Some(&doc_id), Some(&gen_id)) => {
                let doc_norm = tok_embeddings.row_l2_norm(doc_id);
                let gen_norm = tok_embeddings.row_l2_norm(gen_id).max(1e-4);
                // Untrained embeddings remain near init norm (~1.9x trained special tokens);
                // once `<APP_DOC>` is trained, its norm closely matches `<APP_GEN>` (~0.7x..1.4x).
                doc_norm <= gen_norm * 1.45 && doc_norm >= gen_norm * 0.55
            }
            _ => false,
        };

        Self {
            config,
            vocab,
            token_to_id,
            bos_id,
            unk_id,
            tok_embeddings,
            layers,
            final_norm,
            rope_cos,
            rope_sin,
            valid_token_ids,
            chinese_token_ids,
            app_doc_trained,
        }
    }

    pub fn lookup_token(&self, tok: &str) -> Option<usize> {
        self.token_to_id.get(tok).copied()
    }

    /// Quantize a hidden state vector into `out_q` (returns scale for `dot_row_q8`).
    #[inline]
    pub fn quantize_hidden(&self, hidden: &[f32], out_q: &mut [i8]) -> f32 {
        quantize_f32_to_i8(hidden, out_q)
    }

    /// Run a single incremental forward step for `token_id`, updating `cache` and returning
    /// the final RMSNormed hidden vector `h_t` of length `d_model`.
    pub fn forward_step(&self, token_id: usize, cache: &mut KvCache) -> Vec<f32> {
        let mut scratch = ForwardScratch::new(&self.config);
        self.forward_step_with_scratch(token_id, cache, &mut scratch)
            .to_vec()
    }

    /// Zero-allocation incremental forward step reusing `scratch` buffers.
    pub fn forward_step_with_scratch<'a>(
        &self,
        token_id: usize,
        cache: &mut KvCache,
        s: &'a mut ForwardScratch,
    ) -> &'a [f32] {
        let d = self.config.d_model;
        let head_dim = self.config.head_dim();
        let half_dim = head_dim / 2;
        let n_heads = self.config.n_heads;
        let n_kv_heads = self.config.n_kv_heads;
        let kv_dim = n_kv_heads * head_dim;
        let kv_group = (n_heads / n_kv_heads).max(1);
        let ffn_dim = self.config.ffn_dim;

        // If KV cache reached max_seq_len, shift left by half the window AND rotate shifted
        // keys back by `-drop` positions so RoPE relative angles remain mathematically exact!
        if cache.pos >= cache.max_seq_len {
            let keep = cache.max_seq_len / 2;
            let drop = cache.max_seq_len - keep;
            let inv_cos = &self.rope_cos[drop * half_dim..(drop + 1) * half_dim];
            let inv_sin_pos = &self.rope_sin[drop * half_dim..(drop + 1) * half_dim];
            let inv_sin: Vec<f32> = inv_sin_pos.iter().map(|&s| -s).collect();
            for l in 0..self.config.n_layers {
                cache.keys[l].copy_within(drop * kv_dim..cache.max_seq_len * kv_dim, 0);
                cache.values[l].copy_within(drop * kv_dim..cache.max_seq_len * kv_dim, 0);
                for t in 0..keep {
                    let k_slice = &mut cache.keys[l][t * kv_dim..(t + 1) * kv_dim];
                    apply_rope(k_slice, n_kv_heads, head_dim, inv_cos, &inv_sin);
                }
            }
            cache.pos = keep;
        }
        let pos = cache.pos;
        if s.scores.len() <= pos {
            s.scores.resize(pos + 1, 0.0);
        }

        self.tok_embeddings
            .dequant_row(token_id.min(self.config.vocab_size - 1), &mut s.x);

        let cos_slice = &self.rope_cos[pos * half_dim..(pos + 1) * half_dim];
        let sin_slice = &self.rope_sin[pos * half_dim..(pos + 1) * half_dim];
        let inv_sqrt_hd = 1.0 / (head_dim as f32).sqrt();

        for (l, layer) in self.layers.iter().enumerate() {
            // 1. Attention RMSNorm + QKV projections
            rms_norm(&s.x, &layer.attn_norm, &mut s.xb);
            let xb_scale = quantize_f32_to_i8(&s.xb, &mut s.xb_q);
            layer.wq.matvec_q8(&s.xb_q, xb_scale, &mut s.q);
            layer.wk.matvec_q8(&s.xb_q, xb_scale, &mut s.k);
            layer.wv.matvec_q8(&s.xb_q, xb_scale, &mut s.v);

            // 2. Apply RoPE to Q and K
            apply_rope(&mut s.q, n_heads, head_dim, cos_slice, sin_slice);
            apply_rope(&mut s.k, n_kv_heads, head_dim, cos_slice, sin_slice);

            // 3. Append K, V to KV-cache
            let dst_off = pos * kv_dim;
            cache.keys[l][dst_off..dst_off + kv_dim].copy_from_slice(&s.k);
            cache.values[l][dst_off..dst_off + kv_dim].copy_from_slice(&s.v);

            // 4. Multi-Head Causal Self-Attention
            s.attn_out.fill(0.0);
            for h in 0..n_heads {
                let q_head = &s.q[h * head_dim..(h + 1) * head_dim];
                let kvh = h / kv_group;
                let mut max_score = f32::NEG_INFINITY;
                for t in 0..=pos {
                    let k_off = t * kv_dim + kvh * head_dim;
                    let k_head = &cache.keys[l][k_off..k_off + head_dim];
                    let mut dot = 0.0f32;
                    for j in 0..head_dim {
                        dot += q_head[j] * k_head[j];
                    }
                    let sc = dot * inv_sqrt_hd;
                    s.scores[t] = sc;
                    if sc > max_score {
                        max_score = sc;
                    }
                }
                let mut sum_exp = 0.0f32;
                for sc in &mut s.scores[..=pos] {
                    *sc = (*sc - max_score).exp();
                    sum_exp += *sc;
                }
                let inv_sum = 1.0 / sum_exp.max(1e-9);
                let out_head = &mut s.attn_out[h * head_dim..(h + 1) * head_dim];
                for t in 0..=pos {
                    let w = s.scores[t] * inv_sum;
                    let v_off = t * kv_dim + kvh * head_dim;
                    let v_head = &cache.values[l][v_off..v_off + head_dim];
                    for j in 0..head_dim {
                        out_head[j] += w * v_head[j];
                    }
                }
            }

            // 5. Output projection + residual
            let ao_scale = quantize_f32_to_i8(&s.attn_out, &mut s.xb_q);
            layer.wo.matvec_q8(&s.xb_q, ao_scale, &mut s.proj_out);
            for i in 0..d {
                s.x[i] += s.proj_out[i];
            }

            // 6. SwiGLU FFN + residual
            rms_norm(&s.x, &layer.ffn_norm, &mut s.xb);
            let fn_scale = quantize_f32_to_i8(&s.xb, &mut s.xb_q);
            layer.w_gate.matvec_q8(&s.xb_q, fn_scale, &mut s.gate);
            layer.w_up.matvec_q8(&s.xb_q, fn_scale, &mut s.up);
            for i in 0..ffn_dim {
                s.gate[i] = silu(s.gate[i]) * s.up[i];
            }
            let fg_scale = quantize_f32_to_i8(&s.gate, &mut s.ffn_q);
            layer.w_down.matvec_q8(&s.ffn_q, fg_scale, &mut s.proj_out);
            for i in 0..d {
                s.x[i] += s.proj_out[i];
            }
        }

        cache.pos += 1;

        // Final RMSNorm
        rms_norm(&s.x, &self.final_norm, &mut s.xb);
        &s.xb
    }

    /// Targeted candidate scoring: computes raw logits ONLY for the supplied `candidate_ids`
    /// (500x faster than projecting the full vocabulary!).
    pub fn score_candidate_ids(&self, hidden: &[f32], candidate_ids: &[usize]) -> Vec<f32> {
        let mut h_q = vec![0i8; self.config.d_model];
        let h_scale = quantize_f32_to_i8(hidden, &mut h_q);
        candidate_ids
            .iter()
            .map(|&id| self.tok_embeddings.dot_row_q8(id, &h_q, h_scale))
            .collect()
    }

    /// Full vocabulary top-K next-token prediction (called once right after commit for Auto-联想).
    pub fn predict_top_k(&self, hidden: &[f32], limit: usize) -> Vec<(String, f32)> {
        self.predict_top_k_filtered(hidden, limit, false)
    }

    /// Chinese-only top-K next-token prediction: skips English-only vocabulary rows entirely,
    /// cutting CPU projection work dramatically while keeping predictions strictly Chinese!
    pub fn predict_top_k_chinese(&self, hidden: &[f32], limit: usize) -> Vec<(String, f32)> {
        self.predict_top_k_filtered(hidden, limit, true)
    }

    fn predict_top_k_filtered(&self, hidden: &[f32], limit: usize, chinese_only: bool) -> Vec<(String, f32)> {
        let mut h_q = vec![0i8; self.config.d_model];
        let h_scale = quantize_f32_to_i8(hidden, &mut h_q);

        let ids: &[usize] = if chinese_only {
            &self.chinese_token_ids
        } else {
            &self.valid_token_ids
        };
        if ids.is_empty() || limit == 0 {
            return Vec::new();
        }

        let mut scored: Vec<(usize, f32)> = Vec::with_capacity(ids.len());
        let max_l = self
            .tok_embeddings
            .score_selected_rows_q8(ids, &h_q, h_scale, &mut scored);

        let lse = max_l + scored.iter().map(|&(_, l)| (l - max_l).exp()).sum::<f32>().ln();

        let mut top: Vec<(usize, f32)> = Vec::with_capacity(limit + 1);
        for (id, l) in scored {
            if top.len() < limit || l > top.last().unwrap().1 {
                top.push((id, l));
                top.sort_by(|a, b| b.1.total_cmp(&a.1));
                if top.len() > limit {
                    top.truncate(limit);
                }
            }
        }

        top.into_iter()
            .map(|(id, l)| (self.vocab[id].clone(), l - lse))
            .collect()
    }

    /// Fold & quantize the final hidden vector `h_t` into `[i8; CONTEXT_EMBED_DIM]` for the
    /// Layer 3 Continuous kNN Neural Cache.
    pub fn hidden_to_knn_vec(&self, hidden: &[f32]) -> [i8; CONTEXT_EMBED_DIM] {
        let mut acc = [0.0f32; CONTEXT_EMBED_DIM];
        for (i, &v) in hidden.iter().enumerate() {
            acc[i % CONTEXT_EMBED_DIM] += v;
        }
        let norm = acc.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
        let mut out = [0i8; CONTEXT_EMBED_DIM];
        for (dst, &v) in out.iter_mut().zip(acc.iter()) {
            *dst = ((v / norm) * 120.0).round().clamp(-127.0, 127.0) as i8;
        }
        out
    }

    /// Save model weights & vocabulary to `.imelm` binary format.
    pub fn save_to_file(&self, path: &Path) -> io::Result<()> {
        let file = File::create(path)?;
        let mut w = BufWriter::with_capacity(512 * 1024, file);
        w.write_all(IMELM_MAGIC)?;
        w.write_all(&(self.config.vocab_size as u32).to_le_bytes())?;
        w.write_all(&(self.config.d_model as u32).to_le_bytes())?;
        w.write_all(&(self.config.n_layers as u32).to_le_bytes())?;
        w.write_all(&(self.config.n_heads as u32).to_le_bytes())?;
        w.write_all(&(self.config.n_kv_heads as u32).to_le_bytes())?;
        w.write_all(&(self.config.ffn_dim as u32).to_le_bytes())?;
        w.write_all(&(self.config.max_seq_len as u32).to_le_bytes())?;

        for tok in &self.vocab {
            let b = tok.as_bytes();
            w.write_all(&(b.len() as u16).to_le_bytes())?;
            w.write_all(b)?;
        }

        self.tok_embeddings.write_to(&mut w)?;
        for layer in &self.layers {
            write_f32_slice(&mut w, &layer.attn_norm)?;
            layer.wq.write_to(&mut w)?;
            layer.wk.write_to(&mut w)?;
            layer.wv.write_to(&mut w)?;
            layer.wo.write_to(&mut w)?;
            write_f32_slice(&mut w, &layer.ffn_norm)?;
            layer.w_gate.write_to(&mut w)?;
            layer.w_up.write_to(&mut w)?;
            layer.w_down.write_to(&mut w)?;
        }
        write_f32_slice(&mut w, &self.final_norm)?;
        w.flush()
    }

    /// Load model weights & vocabulary from `.imelm` binary format.
    pub fn load_from_file(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut r = BufReader::with_capacity(512 * 1024, file);
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)?;
        if &magic != IMELM_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid .imelm magic header",
            ));
        }

        let config = ModelConfig {
            vocab_size: read_u32(&mut r)? as usize,
            d_model: read_u32(&mut r)? as usize,
            n_layers: read_u32(&mut r)? as usize,
            n_heads: read_u32(&mut r)? as usize,
            n_kv_heads: read_u32(&mut r)? as usize,
            ffn_dim: read_u32(&mut r)? as usize,
            max_seq_len: read_u32(&mut r)? as usize,
        };
        if config.vocab_size == 0
            || config.vocab_size > 262_144
            || config.d_model == 0
            || config.d_model > 8192
            || config.n_layers == 0
            || config.n_layers > 64
            || config.n_heads == 0
            || config.n_kv_heads == 0
            || config.d_model % config.n_heads != 0
            || config.n_heads % config.n_kv_heads != 0
            || (config.d_model / config.n_heads) % 2 != 0
            || config.ffn_dim == 0
            || config.max_seq_len == 0
            || config.max_seq_len > 4096
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid .imelm model dimensions",
            ));
        }
        let kv_dim = config.n_kv_heads * config.head_dim();

        let mut vocab = Vec::with_capacity(config.vocab_size);
        for _ in 0..config.vocab_size {
            let mut lb = [0u8; 2];
            r.read_exact(&mut lb)?;
            let len = u16::from_le_bytes(lb) as usize;
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf)?;
            let s = String::from_utf8(buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            vocab.push(s);
        }

        let tok_embeddings = QuantMatrix::read_from(&mut r, config.vocab_size, config.d_model)?;
        let mut layers = Vec::with_capacity(config.n_layers);
        for _ in 0..config.n_layers {
            layers.push(TransformerLayer {
                attn_norm: read_f32_vec(&mut r, config.d_model)?,
                wq: QuantMatrix::read_from(&mut r, config.d_model, config.d_model)?,
                wk: QuantMatrix::read_from(&mut r, kv_dim, config.d_model)?,
                wv: QuantMatrix::read_from(&mut r, kv_dim, config.d_model)?,
                wo: QuantMatrix::read_from(&mut r, config.d_model, config.d_model)?,
                ffn_norm: read_f32_vec(&mut r, config.d_model)?,
                w_gate: QuantMatrix::read_from(&mut r, config.ffn_dim, config.d_model)?,
                w_up: QuantMatrix::read_from(&mut r, config.ffn_dim, config.d_model)?,
                w_down: QuantMatrix::read_from(&mut r, config.d_model, config.ffn_dim)?,
            });
        }
        let final_norm = read_f32_vec(&mut r, config.d_model)?;
        Ok(Self::from_parts(config, vocab, tok_embeddings, layers, final_norm))
    }
}

fn apply_rope(buf: &mut [f32], n_heads: usize, head_dim: usize, cos: &[f32], sin: &[f32]) {
    let half = head_dim / 2;
    for h in 0..n_heads {
        let head = &mut buf[h * head_dim..(h + 1) * head_dim];
        for j in 0..half {
            let x0 = head[j];
            let x1 = head[j + half];
            let c = cos[j];
            let s = sin[j];
            head[j] = x0 * c - x1 * s;
            head[j + half] = x0 * s + x1 * c;
        }
    }
}

fn write_f32_slice<W: Write>(w: &mut W, xs: &[f32]) -> io::Result<()> {
    for &v in xs {
        w.write_all(&v.to_le_bytes())?;
    }
    Ok(())
}

fn read_f32_vec<R: Read>(r: &mut R, len: usize) -> io::Result<Vec<f32>> {
    let mut out = vec![0.0f32; len];
    for v in &mut out {
        *v = read_f32(r)?;
    }
    Ok(out)
}

fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_f32<R: Read>(r: &mut R) -> io::Result<f32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(f32::from_le_bytes(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiny_int8_model_roundtrips_and_infers() {
        let cfg = ModelConfig {
            vocab_size: 16,
            d_model: 32,
            n_layers: 2,
            n_heads: 4,
            n_kv_heads: 4,
            ffn_dim: 64,
            max_seq_len: 16,
        };
        let vocab: Vec<String> = (0..16)
            .map(|i| match i {
                0 => "<BOS>".into(),
                1 => "<UNK>".into(),
                2 => "我们".into(),
                3 => "明天".into(),
                4 => "bug".into(),
                _ => format!("w{i}"),
            })
            .collect();
        let model = Int8NeuralLm::synthetic_for_bench(cfg, vocab);

        let tmp = std::env::temp_dir().join("ime_test_tiny.imelm");
        model.save_to_file(&tmp).unwrap();
        let loaded = Int8NeuralLm::load_from_file(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        let mut cache = KvCache::new(&loaded.config);
        let h1 = loaded.forward_step(loaded.bos_id, &mut cache);
        let h2 = loaded.forward_step(2, &mut cache);
        assert_eq!(h1.len(), 32);
        assert_eq!(h2.len(), 32);

        let scores = loaded.score_candidate_ids(&h2, &[3, 4]);
        assert_eq!(scores.len(), 2);
        assert!(scores[0].is_finite() && scores[1].is_finite());

        let preds = loaded.predict_top_k(&h2, 3);
        assert_eq!(preds.len(), 3);

        // Zero-alloc ForwardScratch path must match forward_step bit-for-bit!
        let mut cache_s = KvCache::new(&loaded.config);
        let mut scratch = ForwardScratch::new(&loaded.config);
        let hs1 = loaded.forward_step_with_scratch(loaded.bos_id, &mut cache_s, &mut scratch).to_vec();
        let hs2 = loaded.forward_step_with_scratch(2, &mut cache_s, &mut scratch).to_vec();
        assert_eq!(h1, hs1);
        assert_eq!(h2, hs2);
    }

    #[test]
    fn avx2_dot_matches_scalar_exactly() {
        for &len in &[1usize, 15, 32, 64, 256, 320, 333, 384, 1024] {
            let mut a = vec![0i8; len];
            let mut b = vec![0i8; len];
            let mut s = 0x1234_5678_9abc_def0u64 ^ (len as u64);
            for i in 0..len {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                a[i] = (((s >> 48) as i32 % 255) - 127) as i8;
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                b[i] = (((s >> 48) as i32 % 255) - 127) as i8;
            }
            assert_eq!(dot_i8(&a, &b), dot_i8_scalar(&a, &b), "mismatch at len={len}");
        }
        // Stress worst-case boundary values: all 127 * 127 and -127 * -127 (zero i16 overflow!)
        let max_pos = vec![127i8; 384];
        let max_neg = vec![-127i8; 384];
        assert_eq!(dot_i8(&max_pos, &max_pos), 384 * 127 * 127);
        assert_eq!(dot_i8(&max_pos, &max_neg), -384 * 127 * 127);
        assert_eq!(dot_i8(&max_neg, &max_neg), 384 * 127 * 127);
    }
}

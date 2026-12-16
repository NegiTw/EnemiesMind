//! Pure-Rust fp32 CPU forward pass of `EnemiesMindNet` (`1,022,820` params)
//! matching `runs/enemiesmind_v0_1_0/stage1c/model.py` numerically (`max_abs_diff < 1e-4`).

use std::collections::HashMap;

use serde::Deserialize;

use crate::obs_encoder::{
    EncodedEnemyObs, EncoderConfig, CAND_FEAT_DIM, ENEMY_FEAT_DIM, GLOBAL_FEAT_DIM,
    INTEL_CARD_FEAT_DIM, INTEL_RELIC_FEAT_DIM, MAX_CANDIDATES, MAX_ENEMIES, MAX_INTEL_CARDS,
    MAX_INTEL_RELICS,
};

pub const MAGIC: &[u8; 4] = b"EMW1";
pub const VERSION: u32 = 1;
pub const MASK_FILL_VALUE: f32 = -1e9;
const LN_EPS: f32 = 1e-5;

#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    pub d_model: usize,
    pub n_layers: usize,
    pub n_heads: usize,
    pub ffn_dim: usize,
    pub char_emb_dim: usize,
    pub monster_emb_dim: usize,
    pub move_emb_dim: usize,
    pub intel_emb_dim: usize,
    #[serde(default = "default_true")]
    pub use_fair_intel: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
struct TensorEntry {
    name: String,
    shape: Vec<usize>,
    offset: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EmwHeader {
    pub format: String,
    pub version: String,
    pub n_params: usize,
    pub n_tensors: usize,
    pub cfg: ModelConfig,
    pub encoder: EncoderConfig,
    tensors: Vec<TensorEntry>,
    data_bytes: usize,
}

#[derive(Debug, Clone)]
struct Linear {
    n_in: usize,
    n_out: usize,
    /// Row-major `[n_out, n_in]`
    w: Vec<f32>,
    b: Vec<f32>,
}

impl Linear {
    #[inline]
    fn forward_vec(&self, x: &[f32], y: &mut [f32]) {
        debug_assert_eq!(x.len(), self.n_in);
        debug_assert_eq!(y.len(), self.n_out);
        let ni = self.n_in;
        for (o, yo) in y.iter_mut().enumerate() {
            let row = &self.w[o * ni..(o + 1) * ni];
            let mut acc0 = 0.0f32;
            let mut acc1 = 0.0f32;
            let mut acc2 = 0.0f32;
            let mut acc3 = 0.0f32;
            let mut i = 0;
            while i + 4 <= ni {
                acc0 += row[i] * x[i];
                acc1 += row[i + 1] * x[i + 1];
                acc2 += row[i + 2] * x[i + 2];
                acc3 += row[i + 3] * x[i + 3];
                i += 4;
            }
            let mut sum = (acc0 + acc1) + (acc2 + acc3);
            while i < ni {
                sum += row[i] * x[i];
                i += 1;
            }
            *yo = sum + self.b[o];
        }
    }

    fn forward_batch(&self, x: &[f32], n: usize, y: &mut [f32]) {
        let ni = self.n_in;
        let no = self.n_out;
        debug_assert!(x.len() >= n * ni && y.len() >= n * no);
        for t in 0..n {
            self.forward_vec(&x[t * ni..(t + 1) * ni], &mut y[t * no..(t + 1) * no]);
        }
    }
}

#[derive(Debug, Clone)]
struct LayerNorm {
    w: Vec<f32>,
    b: Vec<f32>,
}

impl LayerNorm {
    #[inline]
    fn forward_vec(&self, x: &[f32], y: &mut [f32]) {
        let d = self.w.len();
        debug_assert_eq!(x.len(), d);
        debug_assert_eq!(y.len(), d);
        let mut sum = 0.0f64;
        for &v in x {
            sum += f64::from(v);
        }
        let mean = sum / (d as f64);
        let mut var_sum = 0.0f64;
        for &v in x {
            let diff = f64::from(v) - mean;
            var_sum += diff * diff;
        }
        let inv_std = (1.0 / (var_sum / (d as f64) + f64::from(LN_EPS)).sqrt()) as f32;
        let mean_f32 = mean as f32;
        for i in 0..d {
            y[i] = (x[i] - mean_f32) * inv_std * self.w[i] + self.b[i];
        }
    }

    fn forward_inplace(&self, x: &mut [f32]) {
        let d = self.w.len();
        debug_assert_eq!(x.len(), d);
        let mut sum = 0.0f64;
        for &v in x.iter() {
            sum += f64::from(v);
        }
        let mean = sum / (d as f64);
        let mut var_sum = 0.0f64;
        for &v in x.iter() {
            let diff = f64::from(v) - mean;
            var_sum += diff * diff;
        }
        let inv_std = (1.0 / (var_sum / (d as f64) + f64::from(LN_EPS)).sqrt()) as f32;
        let mean_f32 = mean as f32;
        for i in 0..d {
            x[i] = (x[i] - mean_f32) * inv_std * self.w[i] + self.b[i];
        }
    }
}

/// High-accuracy `erf(x)` (Abramowitz & Stegun 7.1.26, max error < 1.5e-7).
#[inline]
fn erf_f64(x: f64) -> f64 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * ax);
    let poly = t
        * (0.254829592
            + t * (-0.284496736
                + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    let y = 1.0 - poly * (-ax * ax).exp();
    sign * y
}

/// Exact PyTorch `nn.GELU(approximate='none')`: `0.5 * x * (1 + erf(x / sqrt(2)))`.
#[inline]
fn gelu_f32(x: f32) -> f32 {
    let xf = f64::from(x);
    let val = 0.5 * xf * (1.0 + erf_f64(xf * std::f64::consts::FRAC_1_SQRT_2));
    val as f32
}

#[inline]
fn gelu_inplace(buf: &mut [f32]) {
    for v in buf.iter_mut() {
        *v = gelu_f32(*v);
    }
}

#[derive(Debug, Clone)]
struct AttentionPool {
    score0: Linear,
    score2: Linear,
}

impl AttentionPool {
    fn forward(&self, x: &[f32], n_valid: usize, d: usize, out: &mut [f32]) {
        if n_valid == 0 {
            out.fill(0.0);
            return;
        }
        let mut h = vec![0.0f32; self.score0.n_out];
        let mut s1 = [0.0f32; 1];
        let mut scores = Vec::with_capacity(n_valid);
        let mut max_s = f32::NEG_INFINITY;
        for l in 0..n_valid {
            self.score0.forward_vec(&x[l * d..(l + 1) * d], &mut h);
            gelu_inplace(&mut h);
            self.score2.forward_vec(&h, &mut s1);
            let sc = s1[0];
            if sc > max_s {
                max_s = sc;
            }
            scores.push(sc);
        }
        let mut sum_exp = 0.0f64;
        let mut exps = Vec::with_capacity(n_valid);
        for &sc in &scores {
            let e = f64::from(sc - max_s).exp();
            exps.push(e);
            sum_exp += e;
        }
        let inv_sum = 1.0 / sum_exp.max(1e-30);
        out.fill(0.0);
        for (l, &e) in exps.iter().enumerate() {
            let w = (e * inv_sum) as f32;
            let row = &x[l * d..(l + 1) * d];
            for (o, &v) in out.iter_mut().zip(row) {
                *o += w * v;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct PreLNTransformerBlock {
    d_model: usize,
    n_heads: usize,
    head_dim: usize,
    ln1: LayerNorm,
    qkv: Linear,
    proj: Linear,
    ln2: LayerNorm,
    ffn0: Linear,
    ffn2: Linear,
}

impl PreLNTransformerBlock {
    fn forward(&self, x: &mut [f32], n_tok: usize) {
        let d = self.d_model;
        let nh = self.n_heads;
        let hd = self.head_dim;
        let scale = 1.0 / (hd as f32).sqrt();

        // 1. Pre-LN + QKV
        let mut h = vec![0.0f32; n_tok * d];
        for t in 0..n_tok {
            self.ln1
                .forward_vec(&x[t * d..(t + 1) * d], &mut h[t * d..(t + 1) * d]);
        }
        let mut qkv = vec![0.0f32; n_tok * 3 * d];
        self.qkv.forward_batch(&h, n_tok, &mut qkv);

        // 2. Multi-head self-attention (all `n_tok` tokens are valid)
        let mut attn_out = vec![0.0f32; n_tok * d];
        let mut scores = vec![0.0f32; n_tok];
        for head in 0..nh {
            let ho = head * hd;
            for qi in 0..n_tok {
                let q = &qkv[qi * 3 * d + ho..qi * 3 * d + ho + hd];
                let mut max_s = f32::NEG_INFINITY;
                for ki in 0..n_tok {
                    let k = &qkv[ki * 3 * d + d + ho..ki * 3 * d + d + ho + hd];
                    let mut dot = 0.0f32;
                    for j in 0..hd {
                        dot += q[j] * k[j];
                    }
                    let sc = dot * scale;
                    scores[ki] = sc;
                    if sc > max_s {
                        max_s = sc;
                    }
                }
                let mut sum_exp = 0.0f64;
                for sc in scores.iter_mut() {
                    let e = f64::from(*sc - max_s).exp();
                    *sc = e as f32;
                    sum_exp += e;
                }
                let inv = (1.0 / sum_exp.max(1e-30)) as f32;
                let dst = &mut attn_out[qi * d + ho..qi * d + ho + hd];
                dst.fill(0.0);
                for ki in 0..n_tok {
                    let w = scores[ki] * inv;
                    let v = &qkv[ki * 3 * d + 2 * d + ho..ki * 3 * d + 2 * d + ho + hd];
                    for j in 0..hd {
                        dst[j] += w * v[j];
                    }
                }
            }
        }

        // 3. Output projection + residual
        let mut proj_out = vec![0.0f32; n_tok * d];
        self.proj.forward_batch(&attn_out, n_tok, &mut proj_out);
        for (xi, &pi) in x.iter_mut().zip(&proj_out) {
            *xi += pi;
        }

        // 4. Pre-LN2 + FFN + residual
        let ffn_dim = self.ffn0.n_out;
        let mut ffn_h = vec![0.0f32; ffn_dim];
        let mut ffn_o = vec![0.0f32; d];
        for t in 0..n_tok {
            let xt = &mut x[t * d..(t + 1) * d];
            self.ln2.forward_vec(xt, &mut h[t * d..(t + 1) * d]);
            self.ffn0.forward_vec(&h[t * d..(t + 1) * d], &mut ffn_h);
            gelu_inplace(&mut ffn_h);
            self.ffn2.forward_vec(&ffn_h, &mut ffn_o);
            for (xi, &oi) in xt.iter_mut().zip(&ffn_o) {
                *xi += oi;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct CrossAttentionBlock {
    d_model: usize,
    n_heads: usize,
    head_dim: usize,
    ln_q: LayerNorm,
    ln_kv: LayerNorm,
    q_proj: Linear,
    kv_proj: Linear,
    out_proj: Linear,
}

impl CrossAttentionBlock {
    fn forward(&self, q_in: &[f32], n_q: usize, kv_in: &[f32], n_kv: usize, out: &mut [f32]) {
        let d = self.d_model;
        let nh = self.n_heads;
        let hd = self.head_dim;
        let scale = 1.0 / (hd as f32).sqrt();

        let mut q_ln = vec![0.0f32; n_q * d];
        for i in 0..n_q {
            self.ln_q
                .forward_vec(&q_in[i * d..(i + 1) * d], &mut q_ln[i * d..(i + 1) * d]);
        }
        let mut q_all = vec![0.0f32; n_q * d];
        self.q_proj.forward_batch(&q_ln, n_q, &mut q_all);

        let mut kv_ln = vec![0.0f32; n_kv * d];
        for i in 0..n_kv {
            self.ln_kv
                .forward_vec(&kv_in[i * d..(i + 1) * d], &mut kv_ln[i * d..(i + 1) * d]);
        }
        let mut kv_all = vec![0.0f32; n_kv * 2 * d];
        self.kv_proj.forward_batch(&kv_ln, n_kv, &mut kv_all);

        let mut attn = vec![0.0f32; n_q * d];
        let mut scores = vec![0.0f32; n_kv];
        for head in 0..nh {
            let ho = head * hd;
            for qi in 0..n_q {
                let q = &q_all[qi * d + ho..qi * d + ho + hd];
                let mut max_s = f32::NEG_INFINITY;
                for ki in 0..n_kv {
                    let k = &kv_all[ki * 2 * d + ho..ki * 2 * d + ho + hd];
                    let mut dot = 0.0f32;
                    for j in 0..hd {
                        dot += q[j] * k[j];
                    }
                    let sc = dot * scale;
                    scores[ki] = sc;
                    if sc > max_s {
                        max_s = sc;
                    }
                }
                let mut sum_exp = 0.0f64;
                for sc in scores.iter_mut() {
                    let e = f64::from(*sc - max_s).exp();
                    *sc = e as f32;
                    sum_exp += e;
                }
                let inv = (1.0 / sum_exp.max(1e-30)) as f32;
                let dst = &mut attn[qi * d + ho..qi * d + ho + hd];
                dst.fill(0.0);
                for ki in 0..n_kv {
                    let w = scores[ki] * inv;
                    let v = &kv_all[ki * 2 * d + d + ho..ki * 2 * d + d + ho + hd];
                    for j in 0..hd {
                        dst[j] += w * v[j];
                    }
                }
            }
        }

        self.out_proj.forward_batch(&attn, n_q, out);
        for (o, &qi) in out.iter_mut().zip(q_in) {
            *o += qi;
        }
    }
}

#[derive(Debug, Clone)]
struct MlpProj {
    l0: Linear,
    ln1: LayerNorm,
    l3: Linear,
}

impl MlpProj {
    fn forward_vec(&self, x: &[f32], y: &mut [f32]) {
        let mut h = vec![0.0f32; self.l0.n_out];
        self.l0.forward_vec(x, &mut h);
        self.ln1.forward_inplace(&mut h);
        gelu_inplace(&mut h);
        self.l3.forward_vec(&h, y);
    }
}

#[derive(Debug)]
pub struct EnemiesMindNet {
    pub header: EmwHeader,
    d: usize,
    char_emb: Vec<f32>,
    monster_emb: Vec<f32>,
    move_emb: Vec<f32>,
    card_emb: Vec<f32>,
    relic_emb: Vec<f32>,
    token_type_emb: Vec<f32>,
    global_proj: MlpProj,
    enemy_proj: MlpProj,
    intel_card_proj: Linear,
    intel_card_pool: AttentionPool,
    intel_relic_proj: Linear,
    intel_relic_pool: AttentionPool,
    blocks: Vec<PreLNTransformerBlock>,
    final_ln: LayerNorm,
    cand_proj: MlpProj,
    cand_cross_attn: CrossAttentionBlock,
    cand_scorer: MlpProj,
    value_head: MlpProj,
}

struct TensorReader<'a> {
    data: &'a [u8],
    map: HashMap<&'a str, &'a TensorEntry>,
}

impl<'a> TensorReader<'a> {
    fn get(&self, name: &str, expected_shape: &[usize]) -> Result<Vec<f32>, String> {
        let entry = self
            .map
            .get(name)
            .ok_or_else(|| format!("emw: missing tensor {name:?}"))?;
        if entry.shape != expected_shape {
            return Err(format!(
                "emw: tensor {name:?} shape {:?}, expected {expected_shape:?}",
                entry.shape
            ));
        }
        let n: usize = expected_shape.iter().product();
        let end = entry
            .offset
            .checked_add(n * 4)
            .ok_or_else(|| format!("emw: offset overflow for {name:?}"))?;
        let bytes = self
            .data
            .get(entry.offset..end)
            .ok_or_else(|| format!("emw: tensor {name:?} out of bounds"))?;
        let mut out = Vec::with_capacity(n);
        for chunk in bytes.chunks_exact(4) {
            let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if !v.is_finite() {
                return Err(format!("emw: non-finite value in {name:?}"));
            }
            out.push(v);
        }
        Ok(out)
    }

    fn linear(&self, prefix: &str, n_in: usize, n_out: usize) -> Result<Linear, String> {
        let w = self.get(&format!("{prefix}.weight"), &[n_out, n_in])?;
        let b = self.get(&format!("{prefix}.bias"), &[n_out])?;
        Ok(Linear { n_in, n_out, w, b })
    }

    fn layernorm(&self, prefix: &str, d: usize) -> Result<LayerNorm, String> {
        let w = self.get(&format!("{prefix}.weight"), &[d])?;
        let b = self.get(&format!("{prefix}.bias"), &[d])?;
        Ok(LayerNorm { w, b })
    }

    fn mlp_proj(
        &self,
        prefix: &str,
        n_in: usize,
        n_hid: usize,
        n_out: usize,
    ) -> Result<MlpProj, String> {
        Ok(MlpProj {
            l0: self.linear(&format!("{prefix}.0"), n_in, n_hid)?,
            ln1: self.layernorm(&format!("{prefix}.1"), n_hid)?,
            l3: self.linear(&format!("{prefix}.3"), n_hid, n_out)?,
        })
    }

    fn attn_pool(&self, prefix: &str, d: usize) -> Result<AttentionPool, String> {
        Ok(AttentionPool {
            score0: self.linear(&format!("{prefix}.score.0"), d, d / 2)?,
            score2: self.linear(&format!("{prefix}.score.2"), d / 2, 1)?,
        })
    }
}

impl EnemiesMindNet {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 12 || &bytes[..4] != MAGIC {
            return Err("emw: bad magic (expected EMW1)".to_owned());
        }
        let ver = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if ver != VERSION {
            return Err(format!("emw: unsupported version {ver} (expected {VERSION})"));
        }
        let hl = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        let hb = bytes
            .get(12..12 + hl)
            .ok_or_else(|| "emw: truncated header".to_owned())?;
        let header: EmwHeader =
            serde_json::from_slice(hb).map_err(|e| format!("emw: invalid JSON header: {e}"))?;
        if header.format != "emw/1" {
            return Err(format!("emw: unexpected format {:?}", header.format));
        }
        let data = &bytes[12 + hl..];
        if data.len() != header.data_bytes {
            return Err(format!(
                "emw: data length {} != header data_bytes {}",
                data.len(),
                header.data_bytes
            ));
        }

        let enc = &header.encoder;
        if enc.max_enemies != MAX_ENEMIES
            || enc.max_candidates != MAX_CANDIDATES
            || enc.max_intel_cards != MAX_INTEL_CARDS
            || enc.max_intel_relics != MAX_INTEL_RELICS
            || enc.global_feat_dim != GLOBAL_FEAT_DIM
            || enc.enemy_feat_dim != ENEMY_FEAT_DIM
            || enc.cand_feat_dim != CAND_FEAT_DIM
            || enc.intel_card_feat_dim != INTEL_CARD_FEAT_DIM
            || enc.intel_relic_feat_dim != INTEL_RELIC_FEAT_DIM
        {
            return Err("emw: encoder dimension mismatch".to_owned());
        }

        let cfg = &header.cfg;
        let d = cfg.d_model;
        if cfg.n_heads == 0 || d % cfg.n_heads != 0 {
            return Err(format!("emw: invalid d_model={d} / n_heads={}", cfg.n_heads));
        }
        let hd = d / cfg.n_heads;

        let mut map = HashMap::with_capacity(header.tensors.len());
        for t in &header.tensors {
            map.insert(t.name.as_str(), t);
        }
        let r = TensorReader { data, map };

        let char_emb = r.get("char_emb.weight", &[enc.num_characters, cfg.char_emb_dim])?;
        let monster_emb = r.get(
            "monster_emb.weight",
            &[enc.monster_vocab_size, cfg.monster_emb_dim],
        )?;
        let move_emb = r.get("move_emb.weight", &[enc.move_vocab_size, cfg.move_emb_dim])?;
        let card_emb = r.get("card_emb.weight", &[enc.card_vocab_size, cfg.intel_emb_dim])?;
        let relic_emb = r.get(
            "relic_emb.weight",
            &[enc.relic_vocab_size, cfg.intel_emb_dim],
        )?;
        let token_type_emb = r.get("token_type_emb.weight", &[5, d])?;

        let global_proj = r.mlp_proj("global_proj", GLOBAL_FEAT_DIM + cfg.char_emb_dim, d, d)?;
        let enemy_proj = r.mlp_proj("enemy_proj", ENEMY_FEAT_DIM + cfg.monster_emb_dim, d, d)?;
        let intel_card_proj =
            r.linear("intel_card_proj.0", cfg.intel_emb_dim + INTEL_CARD_FEAT_DIM, d)?;
        let intel_card_pool = r.attn_pool("intel_card_pool", d)?;
        let intel_relic_proj = r.linear(
            "intel_relic_proj.0",
            cfg.intel_emb_dim + INTEL_RELIC_FEAT_DIM,
            d,
        )?;
        let intel_relic_pool = r.attn_pool("intel_relic_pool", d)?;

        let mut blocks = Vec::with_capacity(cfg.n_layers);
        for i in 0..cfg.n_layers {
            let p = format!("blocks.{i}");
            blocks.push(PreLNTransformerBlock {
                d_model: d,
                n_heads: cfg.n_heads,
                head_dim: hd,
                ln1: r.layernorm(&format!("{p}.ln1"), d)?,
                qkv: r.linear(&format!("{p}.qkv"), d, 3 * d)?,
                proj: r.linear(&format!("{p}.proj"), d, d)?,
                ln2: r.layernorm(&format!("{p}.ln2"), d)?,
                ffn0: r.linear(&format!("{p}.ffn.0"), d, cfg.ffn_dim)?,
                ffn2: r.linear(&format!("{p}.ffn.2"), cfg.ffn_dim, d)?,
            });
        }
        let final_ln = r.layernorm("final_ln", d)?;
        let cand_proj = r.mlp_proj("cand_proj", CAND_FEAT_DIM + cfg.move_emb_dim, d, d)?;
        let cand_cross_attn = CrossAttentionBlock {
            d_model: d,
            n_heads: cfg.n_heads,
            head_dim: hd,
            ln_q: r.layernorm("cand_cross_attn.ln_q", d)?,
            ln_kv: r.layernorm("cand_cross_attn.ln_kv", d)?,
            q_proj: r.linear("cand_cross_attn.q_proj", d, d)?,
            kv_proj: r.linear("cand_cross_attn.kv_proj", d, 2 * d)?,
            out_proj: r.linear("cand_cross_attn.out_proj", d, d)?,
        };
        let cand_scorer = r.mlp_proj("cand_scorer", 3 * d, d, 1)?;
        let value_head = r.mlp_proj("value_head", 3 * d, d, 1)?;

        Ok(Self {
            header,
            d,
            char_emb,
            monster_emb,
            move_emb,
            card_emb,
            relic_emb,
            token_type_emb,
            global_proj,
            enemy_proj,
            intel_card_proj,
            intel_card_pool,
            intel_relic_proj,
            intel_relic_pool,
            blocks,
            final_ln,
            cand_proj,
            cand_cross_attn,
            cand_scorer,
            value_head,
        })
    }

    pub fn encoder_cfg(&self) -> &EncoderConfig {
        &self.header.encoder
    }

    /// Exact single-sample forward pass returning `(masked_logits [MAX_CANDIDATES], value)`.
    pub fn forward(&self, obs: &EncodedEnemyObs) -> ([f32; MAX_CANDIDATES], f32) {
        let d = self.d;
        let cfg = &self.header.cfg;
        let enc = &self.header.encoder;

        // Compact list of valid tokens for the Transformer backbone (mathematically identical
        // to masked attention over all 11 slots, since masked keys get weight 0 and masked
        // queries are never read).
        let mut valid_tokens: Vec<f32> = Vec::with_capacity((3 + MAX_ENEMIES) * d);

        // 1. Global / Player Token (always valid, position 0)
        let cid = obs.char_id.min(enc.num_characters - 1);
        let c_emb = &self.char_emb[cid * cfg.char_emb_dim..(cid + 1) * cfg.char_emb_dim];
        let mut g_in = Vec::with_capacity(GLOBAL_FEAT_DIM + cfg.char_emb_dim);
        g_in.extend_from_slice(&obs.global_feats);
        g_in.extend_from_slice(c_emb);
        let mut g_tok = vec![0.0f32; d];
        self.global_proj.forward_vec(&g_in, &mut g_tok);
        for i in 0..d {
            g_tok[i] += self.token_type_emb[i];
        }
        valid_tokens.extend_from_slice(&g_tok);

        // 2. FairIntelMemory Summary Tokens (Cards = type 1, Relics = type 2)
        if cfg.use_fair_intel {
            // Seen Cards
            let n_cards = obs.intel_card_mask.iter().filter(|&&m| m).count();
            if n_cards > 0 {
                let mut ic_h = vec![0.0f32; n_cards * d];
                let mut ic_in = Vec::with_capacity(cfg.intel_emb_dim + INTEL_CARD_FEAT_DIM);
                let mut slot = 0usize;
                for i in 0..MAX_INTEL_CARDS {
                    if !obs.intel_card_mask[i] {
                        continue;
                    }
                    let id = obs.intel_card_ids[i].min(enc.card_vocab_size - 1);
                    let emb = &self.card_emb[id * cfg.intel_emb_dim..(id + 1) * cfg.intel_emb_dim];
                    ic_in.clear();
                    ic_in.extend_from_slice(emb);
                    ic_in.extend_from_slice(&obs.intel_card_feats[i]);
                    let dst = &mut ic_h[slot * d..(slot + 1) * d];
                    self.intel_card_proj.forward_vec(&ic_in, dst);
                    gelu_inplace(dst);
                    slot += 1;
                }
                let mut ic_tok = vec![0.0f32; d];
                self.intel_card_pool.forward(&ic_h, n_cards, d, &mut ic_tok);
                let tt1 = &self.token_type_emb[d..2 * d];
                for i in 0..d {
                    ic_tok[i] += tt1[i];
                }
                valid_tokens.extend_from_slice(&ic_tok);
            }

            // Seen Relics
            let n_relics = obs.intel_relic_mask.iter().filter(|&&m| m).count();
            if n_relics > 0 {
                let mut ir_h = vec![0.0f32; n_relics * d];
                let mut ir_in = Vec::with_capacity(cfg.intel_emb_dim + INTEL_RELIC_FEAT_DIM);
                let mut slot = 0usize;
                for i in 0..MAX_INTEL_RELICS {
                    if !obs.intel_relic_mask[i] {
                        continue;
                    }
                    let id = obs.intel_relic_ids[i].min(enc.relic_vocab_size - 1);
                    let emb = &self.relic_emb[id * cfg.intel_emb_dim..(id + 1) * cfg.intel_emb_dim];
                    ir_in.clear();
                    ir_in.extend_from_slice(emb);
                    ir_in.extend_from_slice(&obs.intel_relic_feats[i]);
                    let dst = &mut ir_h[slot * d..(slot + 1) * d];
                    self.intel_relic_proj.forward_vec(&ir_in, dst);
                    gelu_inplace(dst);
                    slot += 1;
                }
                let mut ir_tok = vec![0.0f32; d];
                self.intel_relic_pool.forward(&ir_h, n_relics, d, &mut ir_tok);
                let tt2 = &self.token_type_emb[2 * d..3 * d];
                for i in 0..d {
                    ir_tok[i] += tt2[i];
                }
                valid_tokens.extend_from_slice(&ir_tok);
            }
        }

        // 3. Arena Enemy Entity Tokens (type 4 if acting, else type 3)
        let enemy_tok_start = valid_tokens.len() / d;
        let mut enemy_slot_to_tok: [Option<usize>; MAX_ENEMIES] = [None; MAX_ENEMIES];
        let mut e_in = Vec::with_capacity(ENEMY_FEAT_DIM + cfg.monster_emb_dim);
        let mut e_tok = vec![0.0f32; d];
        let mut n_valid_enemies = 0usize;
        for e in 0..MAX_ENEMIES {
            if !obs.enemy_mask[e] {
                continue;
            }
            let id = obs.enemy_kind_ids[e].min(enc.monster_vocab_size - 1);
            let emb = &self.monster_emb[id * cfg.monster_emb_dim..(id + 1) * cfg.monster_emb_dim];
            e_in.clear();
            e_in.extend_from_slice(&obs.enemy_feats[e]);
            e_in.extend_from_slice(emb);
            self.enemy_proj.forward_vec(&e_in, &mut e_tok);
            let type_idx = if obs.enemy_feats[e][0] > 0.5 { 4 } else { 3 };
            let tt = &self.token_type_emb[type_idx * d..(type_idx + 1) * d];
            for i in 0..d {
                e_tok[i] += tt[i];
            }
            enemy_slot_to_tok[e] = Some(valid_tokens.len() / d);
            valid_tokens.extend_from_slice(&e_tok);
            n_valid_enemies += 1;
        }

        let n_tok = valid_tokens.len() / d;

        // 4. 3-Layer Pre-LN Transformer Backbone + Final LayerNorm
        for blk in &self.blocks {
            blk.forward(&mut valid_tokens, n_tok);
        }
        for t in 0..n_tok {
            self.final_ln
                .forward_inplace(&mut valid_tokens[t * d..(t + 1) * d]);
        }

        let h_global = &valid_tokens[0..d];

        let acting_slot = obs.acting_slot.min(MAX_ENEMIES - 1);
        let zero_vec = vec![0.0f32; d];
        let h_acting: &[f32] = match enemy_slot_to_tok[acting_slot] {
            Some(tok_idx) => &valid_tokens[tok_idx * d..(tok_idx + 1) * d],
            None => &zero_vec,
        };

        let mut h_enemies_mean = vec![0.0f32; d];
        if n_valid_enemies > 0 {
            let inv = 1.0 / (n_valid_enemies as f32);
            for k in 0..n_valid_enemies {
                let tok_idx = enemy_tok_start + k;
                let he = &valid_tokens[tok_idx * d..(tok_idx + 1) * d];
                for i in 0..d {
                    h_enemies_mean[i] += he[i];
                }
            }
            for v in &mut h_enemies_mean {
                *v *= inv;
            }
        }

        // 5. Candidate Move Scorer Head
        let mut logits = [MASK_FILL_VALUE; MAX_CANDIDATES];
        let mut valid_cand_slots = Vec::with_capacity(MAX_CANDIDATES);
        for c in 0..MAX_CANDIDATES {
            if obs.cand_mask[c] {
                valid_cand_slots.push(c);
            }
        }
        let n_cands = valid_cand_slots.len();
        if n_cands > 0 {
            let mut c_toks = vec![0.0f32; n_cands * d];
            let mut c_in = Vec::with_capacity(CAND_FEAT_DIM + cfg.move_emb_dim);
            for (ci, &slot) in valid_cand_slots.iter().enumerate() {
                let id = obs.cand_move_ids[slot].min(enc.move_vocab_size - 1);
                let emb = &self.move_emb[id * cfg.move_emb_dim..(id + 1) * cfg.move_emb_dim];
                c_in.clear();
                c_in.extend_from_slice(&obs.cand_feats[slot]);
                c_in.extend_from_slice(emb);
                self.cand_proj
                    .forward_vec(&c_in, &mut c_toks[ci * d..(ci + 1) * d]);
            }

            let mut c_ctx = vec![0.0f32; n_cands * d];
            self.cand_cross_attn
                .forward(&c_toks, n_cands, &valid_tokens, n_tok, &mut c_ctx);

            let mut scorer_in = Vec::with_capacity(3 * d);
            let mut out1 = [0.0f32; 1];
            for (ci, &slot) in valid_cand_slots.iter().enumerate() {
                scorer_in.clear();
                scorer_in.extend_from_slice(&c_ctx[ci * d..(ci + 1) * d]);
                scorer_in.extend_from_slice(h_acting);
                scorer_in.extend_from_slice(h_global);
                self.cand_scorer.forward_vec(&scorer_in, &mut out1);
                logits[slot] = out1[0];
            }
        }

        // 6. Value Head
        let mut val_in = Vec::with_capacity(3 * d);
        val_in.extend_from_slice(h_global);
        val_in.extend_from_slice(h_acting);
        val_in.extend_from_slice(&h_enemies_mean);
        let mut val_out = [0.0f32; 1];
        self.value_head.forward_vec(&val_in, &mut val_out);

        (logits, val_out[0])
    }
}

//! Pure-Rust fp32 CPU forward pass + decision rule for the EnemiesMind Ambush Director.
//!
//! Supports:
//!   - **`EMAMB2` (`ambush_v0_2_0.emw`, `v0.2.0`)**: Unified Normal (41) + Elite (12) matchup
//!     model (`SCALAR_DIM=20`, `CARD_FEAT_DIM=3`, `room_kind_emb`, separate `hold_normal` &
//!     `hold_elite` heads) with exact `1x Elite Ambush / Run` Trump Card rules.
//!   - **`EMW1` (`ambush_v0_1_0.emw`, `v0.1.0`)**: Backward-compatible Normal-only model
//!     (`SCALAR_DIM=11`, `CARD_FEAT_DIM=2`, Elite auto-disabled).
//!
//! Matches `runs/enemiesmind_v0_2_0/ambush/ambush_common_v0_2_0.py` numerically
//! (`max_abs_diff < 1e-5`), with 3-tier difficulty scaling and strict third-party mod
//! safety guardrails (zero panics on unknown encounters/chars/cards/relics).

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;

use crate::id_normalizer::{val_bool, val_f64, val_i32, IdNormalizer};
use crate::obs_encoder::stable_hash_id;

pub const MAGIC_V1: &[u8; 4] = b"EMW1";
pub const VERSION_V1: u32 = 1;
pub const MAGIC_V2: &[u8; 6] = b"EMAMB2";
pub const VERSION_V2: u32 = 2;
const LN_EPS: f32 = 1e-5;

pub const MAX_INTEL_CARDS: usize = 64;
pub const MAX_INTEL_RELICS: usize = 16;
pub const SCALAR_DIM_V1: usize = 11;
pub const SCALAR_DIM_V2: usize = 20;
pub const CARD_FEAT_DIM_V1: usize = 2;
pub const CARD_FEAT_DIM_V2: usize = 3;

pub const ROOM_KIND_NORMAL: usize = 0;
pub const ROOM_KIND_ELITE: usize = 1;

/// 3-tier Normal Ambush difficulty parameters (`v0.2.0` balanced defaults).
#[derive(Debug, Clone, Copy)]
pub struct TierParams {
    pub margin_min: f64,
    pub tau_hold_scale: f64,
}

pub fn tier_params(tier: i32) -> TierParams {
    match tier {
        0 => TierParams {
            margin_min: 0.10,
            tau_hold_scale: 1.20,
        },
        2 => TierParams {
            margin_min: 0.055,
            tau_hold_scale: 0.78,
        },
        _ => TierParams {
            margin_min: 0.07,
            tau_hold_scale: 1.00,
        },
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AmbushNetConfig {
    pub card_vocab_size: usize,
    pub relic_vocab_size: usize,
    pub enc_vocab_size: usize,
    pub num_characters: usize,
    #[serde(default = "default_num_room_kinds")]
    pub num_room_kinds: usize,
    #[serde(default = "default_card_feat_dim")]
    pub card_feat_dim: usize,
    #[serde(default = "default_relic_feat_dim")]
    pub relic_feat_dim: usize,
    pub scalar_dim: usize,
    pub card_emb_dim: usize,
    pub relic_emb_dim: usize,
    pub enc_emb_dim: usize,
    pub char_emb_dim: usize,
    #[serde(default)]
    pub room_kind_emb_dim: usize,
    pub card_hidden: usize,
    pub relic_hidden: usize,
    pub scalar_hidden: usize,
    pub state_dim: usize,
    pub matchup_hidden: usize,
    pub hold_hidden: usize,
}

fn default_num_room_kinds() -> usize {
    1
}
fn default_card_feat_dim() -> usize {
    CARD_FEAT_DIM_V1
}
fn default_relic_feat_dim() -> usize {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct DecisionRuleConfig {
    #[serde(default = "default_fair_intel_min_cards")]
    pub fair_intel_min_cards: usize,
    #[serde(default = "default_cooldown")]
    pub cooldown_normal_combats: usize,
    #[serde(default = "default_margin_min")]
    pub margin_min: f64,
    #[serde(default = "default_close_call_delta")]
    pub close_call_delta: f64,
    #[serde(default = "default_timing_temp")]
    pub timing_temp: f64,
    #[serde(default = "default_top2_close_gap")]
    pub top2_close_gap: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EliteTrumpRuleConfig {
    #[serde(default = "default_elite_max_per_run")]
    pub max_per_run: usize,
    #[serde(default = "default_elite_fair_intel_min_cards")]
    pub fair_intel_min_cards: usize,
    #[serde(default = "default_elite_margins_by_act")]
    pub margin_min_by_act: HashMap<String, f64>,
    #[serde(default = "default_elite_close_call_delta")]
    pub close_call_delta: f64,
    #[serde(default = "default_elite_timing_temp")]
    pub timing_temp: f64,
    #[serde(default = "default_elite_top2_close_gap")]
    pub top2_close_gap: f64,
}

impl Default for EliteTrumpRuleConfig {
    fn default() -> Self {
        Self {
            max_per_run: default_elite_max_per_run(),
            fair_intel_min_cards: default_elite_fair_intel_min_cards(),
            margin_min_by_act: default_elite_margins_by_act(),
            close_call_delta: default_elite_close_call_delta(),
            timing_temp: default_elite_timing_temp(),
            top2_close_gap: default_elite_top2_close_gap(),
        }
    }
}

impl EliteTrumpRuleConfig {
    pub fn margin_for_act(&self, act_index: i32) -> f64 {
        let key = act_index.to_string();
        if let Some(&v) = self.margin_min_by_act.get(&key) {
            if v.is_finite() && v >= 0.0 {
                return v;
            }
        }
        match act_index {
            1 => 0.22,
            2 => 0.14,
            3 => 0.08,
            _ => 0.14,
        }
    }
}

fn default_fair_intel_min_cards() -> usize {
    5
}
fn default_cooldown() -> usize {
    2
}
fn default_margin_min() -> f64 {
    0.06
}
fn default_close_call_delta() -> f64 {
    0.04
}
fn default_timing_temp() -> f64 {
    0.02
}
fn default_top2_close_gap() -> f64 {
    0.02
}
fn default_elite_max_per_run() -> usize {
    1
}
fn default_elite_fair_intel_min_cards() -> usize {
    10
}
fn default_elite_margins_by_act() -> HashMap<String, f64> {
    let mut m = HashMap::new();
    m.insert("1".to_owned(), 0.22);
    m.insert("2".to_owned(), 0.14);
    m.insert("3".to_owned(), 0.08);
    m
}
fn default_elite_close_call_delta() -> f64 {
    0.04
}
fn default_elite_timing_temp() -> f64 {
    0.025
}
fn default_elite_top2_close_gap() -> f64 {
    0.025
}

#[derive(Debug, Clone, Deserialize)]
struct TensorEntry {
    name: String,
    shape: Vec<usize>,
    offset: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AmbushEmwHeader {
    pub format: String,
    pub n_params: usize,
    pub n_tensors: usize,
    pub cfg: AmbushNetConfig,
    pub encounter_to_id: HashMap<String, usize>,
    #[serde(default)]
    pub normal_encounters: Vec<String>,
    #[serde(default)]
    pub elite_encounters: Vec<String>,
    pub character_to_id: HashMap<String, usize>,
    pub decision_rule: DecisionRuleConfig,
    #[serde(default)]
    pub elite_trump_rule: EliteTrumpRuleConfig,
    tensors: Vec<TensorEntry>,
    data_bytes: usize,
}

#[derive(Debug, Clone)]
struct Linear {
    n_in: usize,
    n_out: usize,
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
}

#[derive(Debug, Clone)]
struct LayerNorm {
    w: Vec<f32>,
    b: Vec<f32>,
}

impl LayerNorm {
    #[inline]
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

/// Exact PyTorch `F.softplus(x)` (`beta=1, threshold=20`).
#[inline]
fn softplus_f32(x: f32) -> f32 {
    let xf = f64::from(x);
    let y = if xf > 20.0 {
        xf
    } else if xf < -20.0 {
        xf.exp()
    } else {
        (1.0 + xf.exp()).ln()
    };
    y as f32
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

struct TensorReader<'a> {
    data: &'a [u8],
    map: HashMap<&'a str, &'a TensorEntry>,
}

impl<'a> TensorReader<'a> {
    fn get(&self, name: &str, expected_shape: &[usize]) -> Result<Vec<f32>, String> {
        let entry = self
            .map
            .get(name)
            .ok_or_else(|| format!("ambush emw: missing tensor {name:?}"))?;
        if entry.shape != expected_shape {
            return Err(format!(
                "ambush emw: tensor {name:?} shape {:?}, expected {expected_shape:?}",
                entry.shape
            ));
        }
        let n: usize = expected_shape.iter().product();
        let end = entry
            .offset
            .checked_add(n * 4)
            .ok_or_else(|| format!("ambush emw: offset overflow for {name:?}"))?;
        let bytes = self
            .data
            .get(entry.offset..end)
            .ok_or_else(|| format!("ambush emw: tensor {name:?} out of bounds"))?;
        let mut out = Vec::with_capacity(n);
        for chunk in bytes.chunks_exact(4) {
            let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if !v.is_finite() {
                return Err(format!("ambush emw: non-finite value in {name:?}"));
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

    fn attn_pool(&self, prefix: &str, d: usize) -> Result<AttentionPool, String> {
        Ok(AttentionPool {
            score0: self.linear(&format!("{prefix}.score.0"), d, d / 2)?,
            score2: self.linear(&format!("{prefix}.score.2"), d / 2, 1)?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct EncodedAmbushState {
    pub char_id: usize,
    pub room_kind: usize,
    pub scalars: [f32; SCALAR_DIM_V2],
    pub card_ids: [usize; MAX_INTEL_CARDS],
    pub card_feats: [[f32; CARD_FEAT_DIM_V2]; MAX_INTEL_CARDS],
    pub card_mask: [bool; MAX_INTEL_CARDS],
    pub relic_ids: [usize; MAX_INTEL_RELICS],
    pub relic_feats: [[f32; 1]; MAX_INTEL_RELICS],
    pub relic_mask: [bool; MAX_INTEL_RELICS],
}

#[derive(Debug, Clone)]
pub struct AmbushDecision {
    pub should_ambush: bool,
    pub room_kind: usize,
    pub target_slot: i32,
    pub target_encounter_id: String,
    pub advantage: f64,
    pub tau_hold: f64,
    pub effective_tau: f64,
    pub d_default: f64,
    pub best_adv: f64,
    pub delta: f64,
    pub cand_d_hats: Vec<(i32, String, f64)>,
}

#[derive(Debug)]
pub struct AmbushNet {
    pub header: AmbushEmwHeader,
    pub is_v2: bool,
    pub supports_elite: bool,
    encounter_lookup: HashMap<String, usize>,
    elite_encounters: HashSet<String>,
    normal_encounters: HashSet<String>,
    card_emb: Vec<f32>,
    relic_emb: Vec<f32>,
    enc_emb: Vec<f32>,
    char_emb: Vec<f32>,
    room_kind_emb: Option<Vec<f32>>,
    card_proj: Linear,
    card_pool: AttentionPool,
    relic_proj: Linear,
    relic_pool: AttentionPool,
    scalar_proj: Linear,
    state_fc: Linear,
    state_ln: LayerNorm,
    bilinear_proj: Linear,
    matchup_fc1: Linear,
    matchup_fc2: Linear,
    hold_normal_fc1: Linear,
    hold_normal_fc2: Linear,
    hold_elite_fc1: Option<Linear>,
    hold_elite_fc2: Option<Linear>,
}

impl AmbushNet {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() >= 14 && &bytes[..6] == MAGIC_V2 {
            Self::from_bytes_v2(bytes)
        } else if bytes.len() >= 12 && &bytes[..4] == MAGIC_V1 {
            Self::from_bytes_v1(bytes)
        } else {
            Err("ambush emw: bad magic (expected EMAMB2 or EMW1)".to_owned())
        }
    }

    fn from_bytes_v1(bytes: &[u8]) -> Result<Self, String> {
        let ver = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if ver != VERSION_V1 {
            return Err(format!(
                "ambush emw: unsupported EMW1 version {ver} (expected {VERSION_V1})"
            ));
        }
        let hl = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        let hb = bytes
            .get(12..12 + hl)
            .ok_or_else(|| "ambush emw: truncated EMW1 header".to_owned())?;
        let header: AmbushEmwHeader = serde_json::from_slice(hb)
            .map_err(|e| format!("ambush emw: invalid EMW1 JSON header: {e}"))?;
        if header.format != "ambush_v0_1_0" {
            return Err(format!(
                "ambush emw: unexpected EMW1 format {:?}",
                header.format
            ));
        }
        let data = &bytes[12 + hl..];
        if data.len() != header.data_bytes {
            return Err(format!(
                "ambush emw: data length {} != header data_bytes {}",
                data.len(),
                header.data_bytes
            ));
        }

        let c = &header.cfg;
        if c.scalar_dim != SCALAR_DIM_V1 {
            return Err(format!(
                "ambush emw: EMW1 scalar_dim={} != {SCALAR_DIM_V1}",
                c.scalar_dim
            ));
        }

        let mut map = HashMap::with_capacity(header.tensors.len());
        for t in &header.tensors {
            map.insert(t.name.as_str(), t);
        }
        let r = TensorReader { data, map };

        let card_emb = r.get("card_emb.weight", &[c.card_vocab_size, c.card_emb_dim])?;
        let relic_emb = r.get("relic_emb.weight", &[c.relic_vocab_size, c.relic_emb_dim])?;
        let enc_emb = r.get("enc_emb.weight", &[c.enc_vocab_size, c.enc_emb_dim])?;
        let char_emb = r.get("char_emb.weight", &[c.num_characters, c.char_emb_dim])?;

        let card_proj = r.linear("card_proj", c.card_emb_dim + CARD_FEAT_DIM_V1, c.card_hidden)?;
        let card_pool = r.attn_pool("card_pool", c.card_hidden)?;

        let relic_proj = r.linear("relic_proj", c.relic_emb_dim + 1, c.relic_hidden)?;
        let relic_pool = r.attn_pool("relic_pool", c.relic_hidden)?;

        let scalar_proj = r.linear(
            "scalar_proj",
            c.scalar_dim + c.char_emb_dim,
            c.scalar_hidden,
        )?;

        let fusion_in = c.card_hidden + c.relic_hidden + c.scalar_hidden;
        let state_fc = r.linear("state_fc", fusion_in, c.state_dim)?;
        let state_ln = r.layernorm("state_ln", c.state_dim)?;

        let bilinear_proj = r.linear("bilinear_proj", c.state_dim, c.enc_emb_dim)?;
        let matchup_fc1 = r.linear(
            "matchup_fc1",
            c.state_dim + 2 * c.enc_emb_dim,
            c.matchup_hidden,
        )?;
        let matchup_fc2 = r.linear("matchup_fc2", c.matchup_hidden, 1)?;

        let hold_normal_fc1 = r.linear("hold_fc1", c.state_dim + 2, c.hold_hidden)?;
        let hold_normal_fc2 = r.linear("hold_fc2", c.hold_hidden, 1)?;

        let mut encounter_lookup = HashMap::with_capacity(header.encounter_to_id.len());
        let mut normal_encounters = HashSet::with_capacity(header.encounter_to_id.len());
        for (k, &v) in &header.encounter_to_id {
            if v > 0 && v < c.enc_vocab_size {
                let norm = normalize_encounter_key(k);
                encounter_lookup.insert(norm.clone(), v);
                normal_encounters.insert(norm);
            }
        }

        Ok(Self {
            header,
            is_v2: false,
            supports_elite: false,
            encounter_lookup,
            elite_encounters: HashSet::new(),
            normal_encounters,
            card_emb,
            relic_emb,
            enc_emb,
            char_emb,
            room_kind_emb: None,
            card_proj,
            card_pool,
            relic_proj,
            relic_pool,
            scalar_proj,
            state_fc,
            state_ln,
            bilinear_proj,
            matchup_fc1,
            matchup_fc2,
            hold_normal_fc1,
            hold_normal_fc2,
            hold_elite_fc1: None,
            hold_elite_fc2: None,
        })
    }

    fn from_bytes_v2(bytes: &[u8]) -> Result<Self, String> {
        let ver = u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
        if ver != VERSION_V2 {
            return Err(format!(
                "ambush emw: unsupported EMAMB2 version {ver} (expected {VERSION_V2})"
            ));
        }
        let hl = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]) as usize;
        let hb = bytes
            .get(14..14 + hl)
            .ok_or_else(|| "ambush emw: truncated EMAMB2 header".to_owned())?;
        let header: AmbushEmwHeader = serde_json::from_slice(hb)
            .map_err(|e| format!("ambush emw: invalid EMAMB2 JSON header: {e}"))?;
        if header.format != "ambush_v0_2_0" {
            return Err(format!(
                "ambush emw: unexpected EMAMB2 format {:?}",
                header.format
            ));
        }
        let data = &bytes[14 + hl..];
        if data.len() != header.data_bytes {
            return Err(format!(
                "ambush emw: data length {} != header data_bytes {}",
                data.len(),
                header.data_bytes
            ));
        }

        let c = &header.cfg;
        if c.scalar_dim != SCALAR_DIM_V2 {
            return Err(format!(
                "ambush emw: EMAMB2 scalar_dim={} != {SCALAR_DIM_V2}",
                c.scalar_dim
            ));
        }
        if c.card_feat_dim != CARD_FEAT_DIM_V2 {
            return Err(format!(
                "ambush emw: EMAMB2 card_feat_dim={} != {CARD_FEAT_DIM_V2}",
                c.card_feat_dim
            ));
        }
        if c.num_room_kinds < 2 || c.room_kind_emb_dim == 0 {
            return Err(format!(
                "ambush emw: invalid EMAMB2 room_kind config (num={}, dim={})",
                c.num_room_kinds, c.room_kind_emb_dim
            ));
        }

        let mut map = HashMap::with_capacity(header.tensors.len());
        for t in &header.tensors {
            map.insert(t.name.as_str(), t);
        }
        let r = TensorReader { data, map };

        let card_emb = r.get("card_emb.weight", &[c.card_vocab_size, c.card_emb_dim])?;
        let relic_emb = r.get("relic_emb.weight", &[c.relic_vocab_size, c.relic_emb_dim])?;
        let enc_emb = r.get("enc_emb.weight", &[c.enc_vocab_size, c.enc_emb_dim])?;
        let char_emb = r.get("char_emb.weight", &[c.num_characters, c.char_emb_dim])?;
        let room_kind_emb = r.get(
            "room_kind_emb.weight",
            &[c.num_room_kinds, c.room_kind_emb_dim],
        )?;

        let card_proj = r.linear(
            "card_proj",
            c.card_emb_dim + c.card_feat_dim,
            c.card_hidden,
        )?;
        let card_pool = r.attn_pool("card_pool", c.card_hidden)?;

        let relic_proj = r.linear(
            "relic_proj",
            c.relic_emb_dim + c.relic_feat_dim,
            c.relic_hidden,
        )?;
        let relic_pool = r.attn_pool("relic_pool", c.relic_hidden)?;

        let scalar_proj = r.linear(
            "scalar_proj",
            c.scalar_dim + c.char_emb_dim + c.room_kind_emb_dim,
            c.scalar_hidden,
        )?;

        let fusion_in = c.card_hidden + c.relic_hidden + c.scalar_hidden;
        let state_fc = r.linear("state_fc", fusion_in, c.state_dim)?;
        let state_ln = r.layernorm("state_ln", c.state_dim)?;

        let bilinear_proj = r.linear("bilinear_proj", c.state_dim, c.enc_emb_dim)?;
        let matchup_fc1 = r.linear(
            "matchup_fc1",
            c.state_dim + 2 * c.enc_emb_dim + c.room_kind_emb_dim,
            c.matchup_hidden,
        )?;
        let matchup_fc2 = r.linear("matchup_fc2", c.matchup_hidden, 1)?;

        let hold_normal_fc1 = r.linear("hold_normal_fc1", c.state_dim + 2, c.hold_hidden)?;
        let hold_normal_fc2 = r.linear("hold_normal_fc2", c.hold_hidden, 1)?;
        let hold_elite_fc1 = r.linear("hold_elite_fc1", c.state_dim + 2, c.hold_hidden)?;
        let hold_elite_fc2 = r.linear("hold_elite_fc2", c.hold_hidden, 1)?;

        let mut encounter_lookup = HashMap::with_capacity(header.encounter_to_id.len());
        let mut elite_encounters: HashSet<String> = header
            .elite_encounters
            .iter()
            .map(|e| normalize_encounter_key(e))
            .collect();
        let mut normal_encounters: HashSet<String> = header
            .normal_encounters
            .iter()
            .map(|e| normalize_encounter_key(e))
            .collect();

        for (k, &v) in &header.encounter_to_id {
            if v > 0 && v < c.enc_vocab_size {
                let norm = normalize_encounter_key(k);
                encounter_lookup.insert(norm.clone(), v);
                if elite_encounters.is_empty() && norm.ends_with("_ELITE") {
                    elite_encounters.insert(norm);
                } else if normal_encounters.is_empty() && !norm.ends_with("_ELITE") {
                    normal_encounters.insert(norm);
                }
            }
        }

        let supports_elite = !elite_encounters.is_empty();

        Ok(Self {
            header,
            is_v2: true,
            supports_elite,
            encounter_lookup,
            elite_encounters,
            normal_encounters,
            card_emb,
            relic_emb,
            enc_emb,
            char_emb,
            room_kind_emb: Some(room_kind_emb),
            card_proj,
            card_pool,
            relic_proj,
            relic_pool,
            scalar_proj,
            state_fc,
            state_ln,
            bilinear_proj,
            matchup_fc1,
            matchup_fc2,
            hold_normal_fc1,
            hold_normal_fc2,
            hold_elite_fc1: Some(hold_elite_fc1),
            hold_elite_fc2: Some(hold_elite_fc2),
        })
    }

    #[inline]
    pub fn format_magic(&self) -> &'static str {
        if self.is_v2 {
            "EMAMB2"
        } else {
            "EMW1"
        }
    }

    /// Resolve a known encounter ID (returns `None` for any unknown/modded encounter).
    #[inline]
    pub fn lookup_encounter_id(&self, raw: &str) -> Option<usize> {
        let key = normalize_encounter_key(raw);
        self.encounter_lookup.get(&key).copied()
    }

    /// Resolve a known encounter ID strictly matching `room_kind` (`0=Normal`, `1=Elite`).
    #[inline]
    pub fn lookup_encounter_for_room(&self, raw: &str, room_kind: usize) -> Option<usize> {
        let key = normalize_encounter_key(raw);
        let id = self.encounter_lookup.get(&key).copied()?;
        if room_kind == ROOM_KIND_ELITE {
            if self.elite_encounters.contains(&key) {
                Some(id)
            } else {
                None
            }
        } else if self.normal_encounters.is_empty() || self.normal_encounters.contains(&key) {
            if self.elite_encounters.contains(&key) {
                None
            } else {
                Some(id)
            }
        } else {
            None
        }
    }

    /// Encode state features into `z_s` (`[state_dim]`).
    pub fn encode_state(&self, st: &EncodedAmbushState) -> Vec<f32> {
        let c = &self.header.cfg;
        let cf_dim = if self.is_v2 {
            CARD_FEAT_DIM_V2
        } else {
            CARD_FEAT_DIM_V1
        };
        let sc_dim = if self.is_v2 {
            SCALAR_DIM_V2
        } else {
            SCALAR_DIM_V1
        };

        // 1. Seen cards AttentionPool
        let n_cards = st.card_mask.iter().filter(|&&m| m).count();
        let mut cp = vec![0.0f32; c.card_hidden];
        if n_cards > 0 {
            let mut ch = vec![0.0f32; n_cards * c.card_hidden];
            let mut cin = Vec::with_capacity(c.card_emb_dim + cf_dim);
            let mut slot = 0usize;
            for i in 0..MAX_INTEL_CARDS {
                if !st.card_mask[i] {
                    continue;
                }
                let cid = st.card_ids[i].min(c.card_vocab_size - 1);
                let emb = &self.card_emb[cid * c.card_emb_dim..(cid + 1) * c.card_emb_dim];
                cin.clear();
                cin.extend_from_slice(emb);
                cin.extend_from_slice(&st.card_feats[i][..cf_dim]);
                let dst = &mut ch[slot * c.card_hidden..(slot + 1) * c.card_hidden];
                self.card_proj.forward_vec(&cin, dst);
                gelu_inplace(dst);
                slot += 1;
            }
            self.card_pool.forward(&ch, n_cards, c.card_hidden, &mut cp);
        }

        // 2. Seen relics AttentionPool
        let n_relics = st.relic_mask.iter().filter(|&&m| m).count();
        let mut rp = vec![0.0f32; c.relic_hidden];
        if n_relics > 0 {
            let mut rh = vec![0.0f32; n_relics * c.relic_hidden];
            let mut rin = Vec::with_capacity(c.relic_emb_dim + 1);
            let mut slot = 0usize;
            for i in 0..MAX_INTEL_RELICS {
                if !st.relic_mask[i] {
                    continue;
                }
                let rid = st.relic_ids[i].min(c.relic_vocab_size - 1);
                let emb = &self.relic_emb[rid * c.relic_emb_dim..(rid + 1) * c.relic_emb_dim];
                rin.clear();
                rin.extend_from_slice(emb);
                rin.extend_from_slice(&st.relic_feats[i]);
                let dst = &mut rh[slot * c.relic_hidden..(slot + 1) * c.relic_hidden];
                self.relic_proj.forward_vec(&rin, dst);
                gelu_inplace(dst);
                slot += 1;
            }
            self.relic_pool
                .forward(&rh, n_relics, c.relic_hidden, &mut rp);
        }

        // 3. Scalars + Character embedding (+ RoomKind embedding for EMAMB2)
        let unknown_char = if c.num_characters > 5 { 5 } else { 0 };
        let char_idx = if st.char_id < c.num_characters {
            st.char_id
        } else {
            unknown_char
        };
        let che = &self.char_emb[char_idx * c.char_emb_dim..(char_idx + 1) * c.char_emb_dim];
        let mut sin = Vec::with_capacity(sc_dim + c.char_emb_dim + c.room_kind_emb_dim);
        sin.extend_from_slice(&st.scalars[..sc_dim]);
        sin.extend_from_slice(che);
        if let Some(rk_emb) = &self.room_kind_emb {
            let rk = st.room_kind.min(c.num_room_kinds - 1);
            let rke = &rk_emb[rk * c.room_kind_emb_dim..(rk + 1) * c.room_kind_emb_dim];
            sin.extend_from_slice(rke);
        }
        let mut sh = vec![0.0f32; c.scalar_hidden];
        self.scalar_proj.forward_vec(&sin, &mut sh);
        gelu_inplace(&mut sh);

        // 4. Fusion + LayerNorm + GELU
        let mut fused = Vec::with_capacity(c.card_hidden + c.relic_hidden + c.scalar_hidden);
        fused.extend_from_slice(&cp);
        fused.extend_from_slice(&rp);
        fused.extend_from_slice(&sh);

        let mut z_s = vec![0.0f32; c.state_dim];
        self.state_fc.forward_vec(&fused, &mut z_s);
        self.state_ln.forward_inplace(&mut z_s);
        gelu_inplace(&mut z_s);
        z_s
    }

    /// Score normalized danger `d_hat(s, room_kind, e)` for a list of encounter vocab indices.
    pub fn score_encounters(&self, z_s: &[f32], room_kind: usize, enc_ids: &[usize]) -> Vec<f32> {
        let c = &self.header.cfg;
        let mut zp = vec![0.0f32; c.enc_emb_dim];
        self.bilinear_proj.forward_vec(z_s, &mut zp);

        let rke_slice: Option<&[f32]> = self.room_kind_emb.as_ref().map(|rk_emb| {
            let rk = room_kind.min(c.num_room_kinds - 1);
            &rk_emb[rk * c.room_kind_emb_dim..(rk + 1) * c.room_kind_emb_dim]
        });

        let mut h_in = Vec::with_capacity(c.state_dim + 2 * c.enc_emb_dim + c.room_kind_emb_dim);
        let mut h1 = vec![0.0f32; c.matchup_hidden];
        let mut out1 = [0.0f32; 1];
        let mut scores = Vec::with_capacity(enc_ids.len());

        for &raw_eid in enc_ids {
            let eid = raw_eid.min(c.enc_vocab_size - 1);
            let ee = &self.enc_emb[eid * c.enc_emb_dim..(eid + 1) * c.enc_emb_dim];
            h_in.clear();
            h_in.extend_from_slice(z_s);
            h_in.extend_from_slice(ee);
            for j in 0..c.enc_emb_dim {
                h_in.push(zp[j] * ee[j]);
            }
            if let Some(rke) = rke_slice {
                h_in.extend_from_slice(rke);
            }
            self.matchup_fc1.forward_vec(&h_in, &mut h1);
            gelu_inplace(&mut h1);
            self.matchup_fc2.forward_vec(&h1, &mut out1);
            scores.push(out1[0]);
        }
        scores
    }

    /// Predict learned Markov HOLD opportunity-cost threshold `tau_hold(s) >= 0`.
    pub fn predict_hold_tau(
        &self,
        z_s: &[f32],
        quota_rem_norm: f32,
        est_floors_rem_norm: f32,
        room_kind: usize,
    ) -> f32 {
        let c = &self.header.cfg;
        let mut inp = Vec::with_capacity(c.state_dim + 2);
        inp.extend_from_slice(z_s);
        inp.push(quota_rem_norm);
        inp.push(est_floors_rem_norm);

        let (fc1, fc2) = if room_kind == ROOM_KIND_ELITE {
            match (&self.hold_elite_fc1, &self.hold_elite_fc2) {
                (Some(h1), Some(h2)) => (h1, h2),
                _ => (&self.hold_normal_fc1, &self.hold_normal_fc2),
            }
        } else {
            (&self.hold_normal_fc1, &self.hold_normal_fc2)
        };

        let mut h = vec![0.0f32; c.hold_hidden];
        let mut out1 = [0.0f32; 1];
        fc1.forward_vec(&inp, &mut h);
        gelu_inplace(&mut h);
        fc2.forward_vec(&h, &mut out1);
        softplus_f32(out1[0])
    }

    /// Full JSON payload decision entry point supporting both `room_kind=0` (Normal)
    /// and `room_kind=1` (Elite), with 3-tier scaling + third-party mod safety.
    pub fn decide_from_json(&self, normalizer: &IdNormalizer, payload: &Value) -> AmbushDecision {
        let room_kind = parse_room_kind(payload);
        let is_elite = room_kind == ROOM_KIND_ELITE;

        let empty_decision = AmbushDecision {
            should_ambush: false,
            room_kind,
            target_slot: -1,
            target_encounter_id: String::new(),
            advantage: 0.0,
            tau_hold: 0.0,
            effective_tau: 0.0,
            d_default: 0.0,
            best_adv: 0.0,
            delta: 0.0,
            cand_d_hats: Vec::new(),
        };

        // Elite rooms require an EMAMB2 model with Elite support.
        if is_elite && !self.supports_elite {
            return empty_decision;
        }

        let quota_rem = val_i32(payload.get("quota_rem"), 2).max(0);
        let max_quota = val_i32(payload.get("max_quota"), 2).max(1);
        let act_index = val_i32(payload.get("act_index"), 1).clamp(1, 3);
        let total_floor = val_i32(payload.get("total_floor"), 1).max(0);
        let run_seed = parse_seed_i64(payload.get("run_seed"));
        let elite_trump_avail = val_bool(payload.get("elite_trump_avail"), true);

        if !is_elite && quota_rem <= 0 {
            return empty_decision;
        }
        if is_elite && !elite_trump_avail {
            return empty_decision;
        }

        // Difficulty & threshold resolution
        let tier = val_i32(
            payload
                .get("difficulty_tier")
                .or_else(|| payload.get("tier")),
            1,
        );
        let tp = tier_params(tier);

        let default_margin = if is_elite {
            self.header.elite_trump_rule.margin_for_act(act_index)
        } else {
            tp.margin_min
        };
        let default_tau_scale = if is_elite { 1.0 } else { tp.tau_hold_scale };

        let margin_min = payload
            .get("margin_min")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(default_margin);
        let tau_hold_scale = payload
            .get("tau_hold_scale")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(default_tau_scale);

        let (close_call_delta, timing_temp, top2_close_gap, salt_fire, salt_top2) = if is_elite {
            (
                self.header.elite_trump_rule.close_call_delta,
                self.header.elite_trump_rule.timing_temp.max(1e-6),
                self.header.elite_trump_rule.top2_close_gap,
                73,
                89,
            )
        } else {
            (
                self.header.decision_rule.close_call_delta,
                self.header.decision_rule.timing_temp.max(1e-6),
                self.header.decision_rule.top2_close_gap,
                17,
                31,
            )
        };

        // Resolve default encounter ID (if unknown/modded or wrong room_kind -> safely do not ambush)
        let default_raw = payload
            .get("default_encounter_id")
            .or_else(|| payload.get("default_enc_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(default_enc_idx) = self.lookup_encounter_for_room(default_raw, room_kind) else {
            return empty_decision;
        };
        let default_key = normalize_encounter_key(default_raw);

        // Parse and filter candidates: silently ignore unknown/modded/wrong-kind encounter IDs
        let mut known_cands: Vec<(i32, String, usize)> = Vec::new();
        if let Some(arr) = payload.get("candidates").and_then(Value::as_array) {
            for item in arr {
                let parsed = if let Some(obj) = item.as_object() {
                    let slot = val_i32(obj.get("slot").or_else(|| obj.get("slot_idx")), -1);
                    let eid = obj
                        .get("encounter_id")
                        .or_else(|| obj.get("enc_id"))
                        .or_else(|| obj.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if slot >= 0 && !eid.is_empty() {
                        Some((slot, eid.to_owned()))
                    } else {
                        None
                    }
                } else if let Some(tup) = item.as_array() {
                    if tup.len() >= 2 {
                        let slot = val_i32(Some(&tup[0]), -1);
                        let eid = tup[1].as_str().unwrap_or("");
                        if slot >= 0 && !eid.is_empty() {
                            Some((slot, eid.to_owned()))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some((slot, raw_eid)) = parsed {
                    let norm_key = normalize_encounter_key(&raw_eid);
                    if norm_key == default_key {
                        continue;
                    }
                    if let Some(enc_idx) = self.lookup_encounter_for_room(&norm_key, room_kind) {
                        known_cands.push((slot, norm_key, enc_idx));
                    }
                }
            }
        }

        if known_cands.is_empty() {
            return empty_decision;
        }

        // Encode state (either from preencoded_state for parity testing, or from live raw fields)
        let state = if let Some(pre) = payload.get("preencoded_state").and_then(Value::as_object) {
            self.decode_preencoded_state(pre, room_kind)
        } else {
            self.encode_state_from_payload(
                normalizer,
                payload,
                act_index,
                quota_rem,
                max_quota,
                room_kind,
                elite_trump_avail,
            )
        };

        let z_s = self.encode_state(&state);

        let mut all_eids = Vec::with_capacity(1 + known_cands.len());
        all_eids.push(default_enc_idx);
        for &(_, _, enc_idx) in &known_cands {
            all_eids.push(enc_idx);
        }
        let d_hats = self.score_encounters(&z_s, state.room_kind, &all_eids);

        let d_def = f64::from(d_hats[0]);
        let mut cand_d_hats = Vec::with_capacity(known_cands.len());
        let mut cand_advs: Vec<(f64, i32, String)> = Vec::with_capacity(known_cands.len());
        for (i, (slot, eid, _)) in known_cands.into_iter().enumerate() {
            let d_c = f64::from(d_hats[i + 1]);
            cand_d_hats.push((slot, eid.clone(), d_c));
            cand_advs.push((d_c - d_def, slot, eid));
        }

        // Stable descending sort by advantage (exact parity with Python `cand_advs.sort(key=lambda x: x[0], reverse=True)`)
        cand_advs.sort_by(|a, b| b.0.total_cmp(&a.0));

        let (best_adv, best_slot, ref best_eid) = cand_advs[0];
        let (q_norm, f_norm) = if is_elite {
            (1.0f32, state.scalars[12])
        } else {
            (((quota_rem as f32).min(3.0)) / 3.0, state.scalars[6])
        };
        let tau_hold = f64::from(self.predict_hold_tau(&z_s, q_norm, f_norm, state.room_kind));
        let effective_tau = tau_hold * tau_hold_scale;
        let threshold = effective_tau.max(margin_min);
        let delta = best_adv - threshold;

        let mut out = AmbushDecision {
            should_ambush: false,
            room_kind,
            target_slot: -1,
            target_encounter_id: String::new(),
            advantage: best_adv,
            tau_hold,
            effective_tau,
            d_default: d_def,
            best_adv,
            delta,
            cand_d_hats,
        };

        // 1. Anti-fake-ambush hard floor
        if best_adv < margin_min {
            return out;
        }

        // 2. Learned HOLD gate + deterministic close-call timing variance
        if delta <= -close_call_delta {
            return out;
        } else if delta < close_call_delta {
            let p_fire = 1.0 / (1.0 + (-delta / timing_temp).exp());
            let u = deterministic_uniform(run_seed, act_index, total_floor, salt_fire);
            if u >= p_fire {
                return out;
            }
        }

        // 3. Top-2 close-call tie-break softmax
        let mut chosen_slot = best_slot;
        let mut chosen_eid = best_eid.clone();
        let mut chosen_adv = best_adv;
        if cand_advs.len() >= 2 {
            let (second_adv, second_slot, ref second_eid) = cand_advs[1];
            if (best_adv - second_adv) <= top2_close_gap && second_adv >= margin_min {
                let gap = best_adv - second_adv;
                let p_best = 1.0 / (1.0 + (-gap / timing_temp).exp());
                let u2 = deterministic_uniform(run_seed, act_index, total_floor, salt_top2);
                if u2 >= p_best {
                    chosen_slot = second_slot;
                    chosen_eid = second_eid.clone();
                    chosen_adv = second_adv;
                }
            }
        }

        out.should_ambush = true;
        out.target_slot = chosen_slot;
        out.target_encounter_id = chosen_eid;
        out.advantage = chosen_adv;
        out
    }

    fn decode_preencoded_state(
        &self,
        pre: &serde_json::Map<String, Value>,
        fallback_room_kind: usize,
    ) -> EncodedAmbushState {
        let c = &self.header.cfg;
        let unknown_char = if c.num_characters > 5 { 5 } else { 0 };
        let raw_cid = val_i32(pre.get("char_id"), unknown_char as i32);
        let char_id = if raw_cid >= 0 && (raw_cid as usize) < c.num_characters {
            raw_cid as usize
        } else {
            unknown_char
        };
        let room_kind = pre
            .get("room_kind")
            .map(|v| (val_i32(Some(v), fallback_room_kind as i32).clamp(0, 1)) as usize)
            .unwrap_or(fallback_room_kind);

        let mut scalars = [0.0f32; SCALAR_DIM_V2];
        if let Some(arr) = pre.get("scalars").and_then(Value::as_array) {
            for (i, v) in arr.iter().take(SCALAR_DIM_V2).enumerate() {
                let f = val_f64(Some(v), 0.0) as f32;
                scalars[i] = if f.is_finite() { f } else { 0.0 };
            }
        }

        let mut card_ids = [0usize; MAX_INTEL_CARDS];
        if let Some(arr) = pre.get("card_ids").and_then(Value::as_array) {
            for (i, v) in arr.iter().take(MAX_INTEL_CARDS).enumerate() {
                let id = val_i32(Some(v), 0).max(0) as usize;
                card_ids[i] = id.min(c.card_vocab_size - 1);
            }
        }

        let mut card_feats = [[0.0f32; CARD_FEAT_DIM_V2]; MAX_INTEL_CARDS];
        if let Some(arr) = pre.get("card_feats").and_then(Value::as_array) {
            for (i, v) in arr.iter().take(MAX_INTEL_CARDS).enumerate() {
                if let Some(row) = v.as_array() {
                    if !row.is_empty() {
                        card_feats[i][0] = val_f64(Some(&row[0]), 0.0) as f32;
                    }
                    if row.len() >= 2 {
                        card_feats[i][1] = val_f64(Some(&row[1]), 0.0) as f32;
                    }
                    if row.len() >= 3 {
                        card_feats[i][2] = val_f64(Some(&row[2]), 0.0) as f32;
                    }
                }
            }
        }

        let mut card_mask = [false; MAX_INTEL_CARDS];
        if let Some(arr) = pre.get("card_mask").and_then(Value::as_array) {
            for (i, v) in arr.iter().take(MAX_INTEL_CARDS).enumerate() {
                card_mask[i] = v.as_bool().unwrap_or(false) || v.as_i64().is_some_and(|x| x != 0);
            }
        }

        let mut relic_ids = [0usize; MAX_INTEL_RELICS];
        if let Some(arr) = pre.get("relic_ids").and_then(Value::as_array) {
            for (i, v) in arr.iter().take(MAX_INTEL_RELICS).enumerate() {
                let id = val_i32(Some(v), 0).max(0) as usize;
                relic_ids[i] = id.min(c.relic_vocab_size - 1);
            }
        }

        let mut relic_feats = [[0.0f32; 1]; MAX_INTEL_RELICS];
        if let Some(arr) = pre.get("relic_feats").and_then(Value::as_array) {
            for (i, v) in arr.iter().take(MAX_INTEL_RELICS).enumerate() {
                if let Some(pair) = v.as_array() {
                    if !pair.is_empty() {
                        relic_feats[i][0] = val_f64(Some(&pair[0]), 0.0) as f32;
                    }
                } else {
                    relic_feats[i][0] = val_f64(Some(v), 0.0) as f32;
                }
            }
        }

        let mut relic_mask = [false; MAX_INTEL_RELICS];
        if let Some(arr) = pre.get("relic_mask").and_then(Value::as_array) {
            for (i, v) in arr.iter().take(MAX_INTEL_RELICS).enumerate() {
                relic_mask[i] = v.as_bool().unwrap_or(false) || v.as_i64().is_some_and(|x| x != 0);
            }
        }

        EncodedAmbushState {
            char_id,
            room_kind,
            scalars,
            card_ids,
            card_feats,
            card_mask,
            relic_ids,
            relic_feats,
            relic_mask,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_state_from_payload(
        &self,
        normalizer: &IdNormalizer,
        payload: &Value,
        act_index: i32,
        quota_rem: i32,
        max_quota: i32,
        room_kind: usize,
        elite_trump_avail: bool,
    ) -> EncodedAmbushState {
        let c = &self.header.cfg;
        let unknown_char = if c.num_characters > 5 { 5 } else { 0 };

        // Character lookup: map unknown/modded characters safely to unknown slot (5 in v2, 0 in v1).
        let char_id = if let Some(cid_val) = payload.get("char_id").and_then(Value::as_i64) {
            if cid_val >= 0 && (cid_val as usize) < c.num_characters {
                cid_val as usize
            } else {
                unknown_char
            }
        } else {
            let char_raw = payload.get("character").and_then(Value::as_str);
            let char_rs = normalizer.character_to_rust(char_raw);
            self.header
                .character_to_id
                .get(&char_rs)
                .copied()
                .filter(|&id| id < c.num_characters)
                .unwrap_or(unknown_char)
        };

        let base_rooms: f64 = match act_index {
            1 => 15.0,
            2 => 14.0,
            3 => 13.0,
            _ => 14.0,
        };
        let act_floor = val_i32(payload.get("act_floor"), 1).max(0);
        let hp = val_i32(payload.get("hp"), 50).max(0);
        let max_hp = val_i32(payload.get("max_hp"), 80).max(1);
        let n_potions = val_i32(payload.get("n_potions"), 0).max(0);
        let max_potions = val_i32(payload.get("max_potions"), 3).max(1);
        let est_norm_rem = val_f64(payload.get("est_normal_floors_rem"), 3.0).max(0.0);
        let est_elite_rem = val_f64(payload.get("est_elite_floors_rem"), 1.0).max(0.0);
        let ascension = val_i32(payload.get("ascension"), 0).max(0);
        let combats_done = val_i32(
            payload
                .get("combats_done_this_act")
                .or_else(|| payload.get("normal_combats_done")),
            0,
        )
        .max(0);

        let fi = normalizer.normalize_fair_intel(payload.get("fair_intel"));

        let mut card_ids = [0usize; MAX_INTEL_CARDS];
        let mut card_feats = [[0.0f32; CARD_FEAT_DIM_V2]; MAX_INTEL_CARDS];
        let mut card_mask = [false; MAX_INTEL_CARDS];

        let mut w_total = 0.0f64;
        let mut w_atk = 0.0f64;
        let mut w_skl = 0.0f64;
        let mut w_pwr = 0.0f64;
        let mut w_rare = 0.0f64;
        let mut w_upg = 0.0f64;
        let mut w_ench = 0.0f64;

        if !fi.seen_cards.is_empty() {
            // Compute observed ratios over ALL seen cards in FairIntel (matching ambush_common_v0_2_0.py)
            for (cid, upg, cnt) in &fi.seen_cards {
                let w = f64::from((*cnt).max(1)).ln_1p();
                w_total += w;
                if *upg {
                    w_upg += w;
                }
                if fi.seen_enchanted_cards.contains(&(cid.clone(), *upg)) {
                    w_ench += w;
                }
                let (ctype_tag, is_rare) = normalizer.card_type_and_rare(cid);
                match ctype_tag {
                    1 => w_atk += w,
                    2 => w_skl += w,
                    3 => w_pwr += w,
                    _ => {}
                }
                if is_rare {
                    w_rare += w;
                }
            }

            let cards: Vec<&(String, bool, u32)> = if fi.seen_cards.len() > MAX_INTEL_CARDS {
                let mut tmp: Vec<&(String, bool, u32)> = fi.seen_cards.iter().collect();
                tmp.sort_by(|a, b| {
                    b.2.cmp(&a.2)
                        .then_with(|| a.0.cmp(&b.0))
                        .then_with(|| a.1.cmp(&b.1))
                });
                tmp.truncate(MAX_INTEL_CARDS);
                tmp
            } else {
                fi.seen_cards.iter().collect()
            };
            for (i, (cid, upg, cnt)) in cards.into_iter().enumerate() {
                let has_ench = fi.seen_enchanted_cards.contains(&(cid.clone(), *upg));
                card_ids[i] = stable_hash_id(cid, c.card_vocab_size);
                card_feats[i][0] = if *upg { 1.0 } else { 0.0 };
                card_feats[i][1] = (f64::from(*cnt).ln_1p() / 4.0) as f32;
                card_feats[i][2] = if has_ench { 1.0 } else { 0.0 };
                card_mask[i] = true;
            }
        }

        let inv_w = if w_total > 0.0 { 1.0 / w_total } else { 0.0 };

        let mut scalars = [0.0f32; SCALAR_DIM_V2];
        scalars[0] = (f64::from(act_index) / 3.0) as f32;
        scalars[1] = (f64::from(act_floor) / base_rooms) as f32;
        scalars[2] = (f64::from(hp) / f64::from(max_hp)) as f32;
        scalars[3] = (f64::from(max_hp) / 100.0) as f32;
        scalars[4] = (f64::from(n_potions) / f64::from(max_potions)) as f32;
        scalars[5] = (f64::from(quota_rem) / f64::from(max_quota)) as f32;
        scalars[6] = (est_norm_rem.min(15.0) / 10.0) as f32;
        scalars[7] = ((fi.n_unique_cards as f64).min(80.0) / 30.0) as f32;
        scalars[8] = ((fi.n_unique_relics as f64).min(30.0) / 15.0) as f32;
        scalars[9] = (f64::from(ascension) / 10.0) as f32;
        scalars[10] = (f64::from(combats_done) / 10.0) as f32;
        scalars[11] = room_kind as f32;
        scalars[12] = (est_elite_rem.min(6.0) / 5.0) as f32;
        scalars[13] = if elite_trump_avail { 1.0 } else { 0.0 };
        scalars[14] = (w_atk * inv_w) as f32;
        scalars[15] = (w_skl * inv_w) as f32;
        scalars[16] = (w_pwr * inv_w) as f32;
        scalars[17] = (w_rare * inv_w) as f32;
        scalars[18] = (w_upg * inv_w) as f32;
        scalars[19] = (w_ench * inv_w) as f32;

        let mut relic_ids = [0usize; MAX_INTEL_RELICS];
        let mut relic_feats = [[0.0f32; 1]; MAX_INTEL_RELICS];
        let mut relic_mask = [false; MAX_INTEL_RELICS];

        if !fi.seen_relics.is_empty() {
            let relics: Vec<&(String, u32)> = if fi.seen_relics.len() > MAX_INTEL_RELICS {
                let mut tmp: Vec<&(String, u32)> = fi.seen_relics.iter().collect();
                tmp.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                tmp.truncate(MAX_INTEL_RELICS);
                tmp
            } else {
                fi.seen_relics.iter().collect()
            };
            for (i, (rid, cnt)) in relics.into_iter().enumerate() {
                relic_ids[i] = stable_hash_id(rid, c.relic_vocab_size);
                relic_feats[i][0] = (f64::from(*cnt).ln_1p() / 4.0) as f32;
                relic_mask[i] = true;
            }
        }

        EncodedAmbushState {
            char_id,
            room_kind,
            scalars,
            card_ids,
            card_feats,
            card_mask,
            relic_ids,
            relic_feats,
            relic_mask,
        }
    }
}

fn parse_room_kind(payload: &Value) -> usize {
    if let Some(v) = payload.get("room_kind") {
        if let Some(s) = v.as_str() {
            return if s.trim().eq_ignore_ascii_case("elite") {
                ROOM_KIND_ELITE
            } else {
                ROOM_KIND_NORMAL
            };
        }
        return if val_i32(Some(v), 0) == 1 {
            ROOM_KIND_ELITE
        } else {
            ROOM_KIND_NORMAL
        };
    }
    if let Some(rt) = payload.get("room_type").and_then(Value::as_str) {
        if rt.trim().eq_ignore_ascii_case("elite") {
            return ROOM_KIND_ELITE;
        }
    }
    ROOM_KIND_NORMAL
}

/// Normalize encounter IDs from C# (`ENCOUNTER.RUBY_RAIDERS_NORMAL` or `RUBY_RAIDERS_NORMAL`).
pub fn normalize_encounter_key(raw: &str) -> String {
    let s = raw.trim();
    let u = s.to_ascii_uppercase();
    if let Some(stripped) = u.strip_prefix("ENCOUNTER.") {
        stripped.to_owned()
    } else {
        u
    }
}

/// Exact CRC32 deterministic uniform float in `[0, 1)` matching `ambush_common_v0_2_0.py`.
pub fn deterministic_uniform(run_seed: i64, act_index: i32, total_floor: i32, salt: i32) -> f64 {
    let payload = format!("{run_seed}:{act_index}:{total_floor}:{salt}");
    let h = crc32fast::hash(payload.as_bytes());
    f64::from(h) / 4294967296.0
}

fn parse_seed_i64(v: Option<&Value>) -> i64 {
    let Some(v) = v else {
        return 0;
    };
    if let Some(i) = v.as_i64() {
        return i;
    }
    if let Some(u) = v.as_u64() {
        return u as i64;
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if let Ok(i) = trimmed.parse::<i64>() {
            return i;
        }
        return i64::from(crc32fast::hash(trimmed.as_bytes()));
    }
    0
}

//! Pure-Rust Stage 2C Prior-Regularized 1-Ply FairIntel Lookahead (`K=4`, `tau=0.40`,
//! `Boss+Elite` when `FairIntel >= 5C`), parallelized across CPU threads with `rayon`.
//!
//! Zero Python, zero PyO3, zero PyTorch. Reuses `sts2-core`, `sts2-content`, `sts2-wire`,
//! `sts2-workbench::combat_import`, and `sts2-e2e` (`E2eNet` on `allchar.e2ew`).

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use rand::Rng;
use rand::SeedableRng;
use rand_xoshiro::Xoshiro256PlusPlus;
use rayon::prelude::*;
use serde_json::{json, Value};
use sts2_core::cards::{Card, CardId};
use sts2_core::monster_ai::EnemyAiMode;
use sts2_core::potions::CharacterId;
use sts2_core::run_manager::Phase;
use sts2_core::runstate::RoomType;
use sts2_core::{CardUid, CombatPhase, CombatState, EnemyRollStage, FairIntelMemory, RelicId, RelicKind};
use sts2_e2e::net::{E2eNet, PolicyRow};
use sts2_e2e::tokens::{encode_for, TokCache};
use sts2_e2e::train::{TrainEnv, TrainStep};

use crate::id_normalizer::{val_bool, val_f64, val_i32, EnemyObsRow, FairIntelRow};
use crate::model::EnemiesMindNet;
use crate::obs_encoder::{
    bootstrap_enemy_obs_row_from_rm, encode_enemy_obs, enemy_decision_row_from_rm,
};

pub const DEFAULT_TAU: f64 = 0.40;
pub const DEFAULT_K_DET: usize = 4;
pub const DEFAULT_T_ROLLOUT: f64 = 0.40;
pub const DEFAULT_MIN_UNIQUE_CARDS: usize = 5;
pub const GAMMA_TURN: f64 = 0.97;
pub const PROB_FLOOR: f64 = 1e-6;
pub const MAX_LOOKAHEAD_PLAYER_STEPS: usize = 40;
pub const DEFAULT_SOFT_WARN_MS: u64 = 450;
pub const DEFAULT_HARD_TIMEOUT_MS: u64 = 900;

#[derive(Debug, Clone)]
pub struct DecisionOutput {
    pub chosen_idx: usize,
    pub move_id: String,
    pub used_lookahead: bool,
    pub lookahead_k: usize,
    pub probs: Vec<f64>,
    pub raw_logits: Vec<f32>,
    pub value: f32,
    pub fallback_reason: Option<String>,
    pub warning: Option<String>,
}

/// Resolve optional `lookahead_k` from request JSON (defaults to `DEFAULT_K_DET = 4`
/// when `0`, omitted, or invalid for 100% backward compatibility).
pub fn resolve_lookahead_k(payload: &Value) -> usize {
    payload
        .get("lookahead_k")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_K_DET)
        .clamp(1, 16)
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

pub fn make_det_seeds(k: usize, run_seed: u64, floor: i32, turn: i32, enemy_idx: i32) -> Vec<u64> {
    const SALT: u64 = 0x57A6E2B;
    let h = splitmix64(SALT ^ run_seed);
    let coords = ((floor as i64 as u64) << 16)
        ^ ((turn as i64 as u64) << 8)
        ^ (enemy_idx as i64 as u64);
    let h = splitmix64(h ^ coords);
    (0..k)
        .map(|j| splitmix64(h ^ (j as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93)))
        .collect()
}

fn parse_run_seed(v: Option<&Value>) -> u64 {
    let Some(v) = v else {
        return 0;
    };
    if let Some(i) = v.as_i64() {
        return i as u64;
    }
    if let Some(u) = v.as_u64() {
        return u;
    }
    if let Some(s) = v.as_str() {
        if let Ok(i) = s.trim().parse::<i64>() {
            return i as u64;
        }
        return u64::from(crc32fast::hash(s.as_bytes()));
    }
    0
}

fn softmax_f64(scores: &[f64], temp: f64) -> Vec<f64> {
    if scores.is_empty() {
        return Vec::new();
    }
    let inv_t = if temp > 0.0 { 1.0 / temp } else { 1.0 };
    let max_s = scores
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let mut exps = Vec::with_capacity(scores.len());
    let mut sum = 0.0f64;
    for &s in scores {
        let e = ((s - max_s) * inv_t).exp();
        exps.push(e);
        sum += e;
    }
    let denom = sum.max(1e-12);
    for e in &mut exps {
        *e /= denom;
    }
    exps
}

fn argmax_f64(vals: &[f64]) -> usize {
    let mut best_i = 0usize;
    let mut best_v = f64::NEG_INFINITY;
    for (i, &v) in vals.iter().enumerate() {
        if v > best_v {
            best_v = v;
            best_i = i;
        }
    }
    best_i
}

fn argmax_f32(vals: &[f32]) -> usize {
    let mut best_i = 0usize;
    let mut best_v = f32::NEG_INFINITY;
    for (i, &v) in vals.iter().enumerate() {
        if v > best_v {
            best_v = v;
            best_i = i;
        }
    }
    best_i
}

fn sample_categorical<R: Rng + ?Sized>(probs: &[f64], rng: &mut R) -> usize {
    if probs.len() <= 1 {
        return 0;
    }
    let u: f64 = rng.gen::<f64>();
    let mut acc = 0.0f64;
    for (i, &p) in probs.iter().enumerate() {
        acc += p;
        if u < acc {
            return i;
        }
    }
    probs.len() - 1
}

fn sample_logits_f32<R: Rng + ?Sized>(logits: &[f32], temp: f64, rng: &mut R) -> usize {
    if logits.len() <= 1 {
        return 0;
    }
    if temp <= 0.01 {
        return argmax_f32(logits);
    }
    let vals: Vec<f64> = logits.iter().map(|&x| f64::from(x)).collect();
    let probs = softmax_f64(&vals, temp);
    sample_categorical(&probs, rng)
}

fn fair_intel_from_row(fi_row: &FairIntelRow, version: sts2_core::GameVersion) -> FairIntelMemory {
    let mut fi = FairIntelMemory::new();
    for (raw_id, upg, cnt) in &fi_row.seen_cards {
        if *cnt == 0 {
            continue;
        }
        if let Some(cid) = sts2_wire::graft::resolve_card_id(raw_id, version) {
            let slot = fi.seen_cards.entry((cid, *upg)).or_insert(0);
            *slot = slot.saturating_add(*cnt);
            fi.total_card_plays = fi.total_card_plays.saturating_add(*cnt);
        }
    }
    for (raw_id, cnt) in &fi_row.seen_relics {
        if *cnt == 0 {
            continue;
        }
        if let Some(rid) = sts2_wire::graft::resolve_relic_id(raw_id, version) {
            let slot = fi.seen_relics.entry(rid).or_insert(0);
            *slot = slot.saturating_add(*cnt);
            fi.total_relic_triggers = fi.total_relic_triggers.saturating_add(*cnt);
        }
    }
    fi.total_card_plays = fi.total_card_plays.max(fi_row.total_card_plays);
    fi.total_relic_triggers = fi.total_relic_triggers.max(fi_row.total_relic_triggers);
    fi
}

struct BranchJob {
    cand_idx: usize,
    det_seed: u64,
    env: TrainEnv,
    hp_before: i32,
    player_max_hp: i32,
    potions_before: u16,
    initial_n_combats: usize,
    root_round: u16,
    root_is_combat_start: bool,
    active_player_round: u16,
}

fn is_combat_finished(env: &TrainEnv, initial_n_combats: usize) -> bool {
    let rm = env.rm();
    env.done()
        || rm.is_over()
        || rm.phase() != Phase::Combat
        || rm.run_state.combat_telemetry.len() > initial_n_combats
        || rm.combat.as_ref().is_none_or(|c| c.is_over)
}

fn finalize_branch(
    env: &TrainEnv,
    em_net: &EnemiesMindNet,
    job: &BranchJob,
    combat_done: bool,
    open_enemy_bootstrap: bool,
    use_fair_intel: bool,
) -> Result<f64, String> {
    let rm = env.rm();
    let (hp_after, potions_after, player_died) = if combat_done {
        if let Some(t) = rm.run_state.combat_telemetry.get(job.initial_n_combats) {
            let died = !t.won;
            let hp = if died { 0 } else { rm.run_state.current_hp };
            (hp, t.potions_used, died)
        } else if let Some(cs) = rm.combat.as_ref() {
            let died = !cs.player_won;
            let hp = if died { 0 } else { cs.player.current_hp };
            (hp, cs.potions_used_this_combat(), died)
        } else {
            let died = !rm.run_state.player_won;
            let hp = if died { 0 } else { rm.run_state.current_hp };
            (hp, job.potions_before, died)
        }
    } else {
        let cs = rm
            .combat
            .as_ref()
            .ok_or_else(|| "non-terminal branch missing combat".to_owned())?;
        (cs.player.current_hp, cs.potions_used_this_combat(), false)
    };

    let hp_delta = f64::from(job.hp_before - hp_after) / f64::from(job.player_max_hp.max(1));
    let pot_delta = i32::from(potions_after) - i32::from(job.potions_before);
    let death_bonus = if player_died { 2.0 } else { 0.0 };
    let round_reward = hp_delta + 0.15 * f64::from(pot_delta) + death_bonus;

    if combat_done {
        return Ok(round_reward);
    }

    let next_row = if open_enemy_bootstrap {
        enemy_decision_row_from_rm(rm)?
    } else {
        bootstrap_enemy_obs_row_from_rm(rm)?
    };
    let next_eff_turn = i32::from(job.active_player_round.saturating_add(1));
    let obs = encode_enemy_obs(
        em_net.encoder_cfg(),
        &next_row,
        next_eff_turn,
        false,
        i32::from(potions_after),
        use_fair_intel,
    )?;
    let (_, v_next) = em_net.forward(&obs);
    Ok(round_reward + GAMMA_TURN * f64::from(v_next))
}

fn run_single_branch(
    mut job: BranchJob,
    em_net: &EnemiesMindNet,
    allchar_net: &E2eNet,
    rollout_temp: f64,
    use_fair_intel: bool,
    deadline: Option<Instant>,
) -> Result<(usize, f64), String> {
    let mut cache = TokCache::new();
    cache.set_chars(allchar_net.fills("chars"));
    let rng_seed = splitmix64(job.det_seed ^ ((job.cand_idx as u64) << 32) ^ 0xA11C_4A21_5EED_0001);
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(rng_seed);
    let mut player_steps: usize = 0;

    let mut step_res = catch_unwind(AssertUnwindSafe(|| job.env.advance_live_combat()))
        .map_err(|_| "panic in advance_live_combat".to_owned())?;

    loop {
        if let Some(dl) = deadline {
            if Instant::now() > dl {
                return Err("lookahead_timeout".to_owned());
            }
        }

        let step = step_res.map_err(|e| format!("branch step error: {e:?}"))?;

        if is_combat_finished(&job.env, job.initial_n_combats) {
            let q = finalize_branch(&job.env, em_net, &job, true, false, use_fair_intel)?;
            return Ok((job.cand_idx, q));
        }

        match step {
            TrainStep::Terminal(_) => {
                let q = finalize_branch(&job.env, em_net, &job, true, false, use_fair_intel)?;
                return Ok((job.cand_idx, q));
            }
            TrainStep::LookaheadRoundEnd => {
                let done = is_combat_finished(&job.env, job.initial_n_combats);
                let q = finalize_branch(&job.env, em_net, &job, done, false, use_fair_intel)?;
                return Ok((job.cand_idx, q));
            }
            TrainStep::EnemyDecision => {
                let rm = job.env.rm();
                let cs = rm
                    .combat
                    .as_ref()
                    .ok_or_else(|| "EnemyDecision without combat".to_owned())?;
                let pending = cs
                    .pending_enemy_decision()
                    .ok_or_else(|| "EnemyDecision without pending".to_owned())?;
                let is_same_turn = if job.root_is_combat_start {
                    matches!(pending.stage, EnemyRollStage::CombatStart { .. })
                } else {
                    cs.round == job.root_round
                };
                if is_same_turn {
                    let eff_turn = if job.root_is_combat_start {
                        1i32
                    } else {
                        i32::from(job.root_round.saturating_add(1))
                    };
                    let pots = i32::from(cs.potions_used_this_combat());
                    let e_row = enemy_decision_row_from_rm(rm)?;
                    let n_opts = e_row.candidates.len();
                    let obs = encode_enemy_obs(
                        em_net.encoder_cfg(),
                        &e_row,
                        eff_turn,
                        job.root_is_combat_start,
                        pots,
                        use_fair_intel,
                    )?;
                    let (logits, _) = em_net.forward(&obs);
                    let choice = argmax_f32(&logits[..n_opts]);
                    step_res = catch_unwind(AssertUnwindSafe(|| job.env.step_enemy(choice)))
                        .map_err(|_| "panic in step_enemy".to_owned())?;
                } else {
                    let q = finalize_branch(&job.env, em_net, &job, false, true, use_fair_intel)?;
                    return Ok((job.cand_idx, q));
                }
            }
            TrainStep::Decision { .. } => {
                if player_steps >= MAX_LOOKAHEAD_PLAYER_STEPS {
                    let q = finalize_branch(&job.env, em_net, &job, false, false, use_fair_intel)?;
                    return Ok((job.cand_idx, q));
                }
                let d = job
                    .env
                    .decision()
                    .ok_or_else(|| "missing pending player decision".to_owned())?;
                let tok_res = catch_unwind(AssertUnwindSafe(|| {
                    encode_for(allchar_net, d, job.env.rm(), &mut cache)
                }));
                let row: PolicyRow = match tok_res {
                    Ok(Ok(tok)) => tok.into(),
                    _ => {
                        let q =
                            finalize_branch(&job.env, em_net, &job, false, false, use_fair_intel)?;
                        return Ok((job.cand_idx, q));
                    }
                };
                let logits = allchar_net.try_logits(&row)?;
                let choice = sample_logits_f32(&logits, rollout_temp, &mut rng);
                player_steps += 1;
                step_res = catch_unwind(AssertUnwindSafe(|| job.env.step(choice)))
                    .map_err(|_| "panic in step_player".to_owned())?;
            }
        }
    }
}

pub fn decide_with_engine(
    em_net: &EnemiesMindNet,
    allchar_net: Option<&E2eNet>,
    payload: &Value,
    enemy_row: &EnemyObsRow,
) -> Result<DecisionOutput, String> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("raw")
        .trim()
        .to_ascii_lowercase();
    let temperature = val_f64(payload.get("temperature"), 0.0);
    let tau = val_f64(payload.get("tau"), DEFAULT_TAU);
    // Support both `use_fair_intel` (server.py) and `fair_intel_enabled` (C-ABI spec)
    let use_fair_intel = val_bool(
        payload
            .get("use_fair_intel")
            .or_else(|| payload.get("fair_intel_enabled")),
        true,
    );
    let room_type = payload
        .get("room_type")
        .and_then(Value::as_str)
        .unwrap_or("Monster");
    let effective_turn = val_i32(payload.get("effective_turn"), enemy_row.turn);
    let is_initial_roll = val_bool(payload.get("is_initial_roll"), false);
    let potions_used = val_i32(payload.get("potions_used"), 0);

    let n_opts = enemy_row.candidates.len();
    if n_opts == 0 {
        return Ok(DecisionOutput {
            chosen_idx: 0,
            move_id: String::new(),
            used_lookahead: false,
            lookahead_k: 0,
            probs: vec![1.0],
            raw_logits: Vec::new(),
            value: 0.0,
            fallback_reason: Some("no_candidates".to_owned()),
            warning: None,
        });
    }

    // 1. Always compute Raw Neural prior first (needed both for raw mode / fallback and tau*log(pi))
    let (raw_logits, raw_probs_t1, raw_chosen_idx, raw_probs, value) = if n_opts == 1 {
        let obs = encode_enemy_obs(
            em_net.encoder_cfg(),
            enemy_row,
            effective_turn,
            is_initial_roll,
            potions_used,
            use_fair_intel,
        )?;
        let (l, v) = em_net.forward(&obs);
        (vec![l[0]], vec![1.0], 0usize, vec![1.0], v)
    } else {
        let obs = encode_enemy_obs(
            em_net.encoder_cfg(),
            enemy_row,
            effective_turn,
            is_initial_roll,
            potions_used,
            use_fair_intel,
        )?;
        let (logits_all, v) = em_net.forward(&obs);
        let raw_logits = logits_all[..n_opts].to_vec();
        let logits_f64: Vec<f64> = raw_logits.iter().map(|&x| f64::from(x)).collect();
        let probs_t1 = softmax_f64(&logits_f64, 1.0);

        let (chosen, probs) = if temperature <= 0.01 {
            (argmax_f64(&logits_f64), probs_t1.clone())
        } else {
            let probs_t = softmax_f64(&logits_f64, temperature);
            let mut rng = rand::thread_rng();
            let chosen = sample_categorical(&probs_t, &mut rng);
            (chosen, probs_t)
        };
        (raw_logits, probs_t1, chosen, probs, v)
    };

    // 2. Check Lookahead trigger gates
    let unique_cards = enemy_row.fair_intel.n_unique_cards;
    let bridge_board = payload
        .get("bridge_combat_board")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()));

    let k_det = resolve_lookahead_k(payload);
    let allow_normal_lookahead = val_bool(payload.get("allow_normal_lookahead"), false);
    let room_lower = room_type.trim().to_ascii_lowercase();
    let is_boss_or_elite = room_lower == "boss" || room_lower == "elite";
    let is_room_eligible = is_boss_or_elite || allow_normal_lookahead;

    let skip_reason: Option<&'static str> = if mode != "lookahead" {
        Some("mode_not_lookahead")
    } else if allchar_net.is_none() {
        Some("lookahead_not_ready")
    } else if !use_fair_intel {
        Some("fair_intel_disabled")
    } else if n_opts < 2 {
        Some("single_candidate")
    } else if !is_room_eligible {
        Some("non_boss_elite_room")
    } else if unique_cards < DEFAULT_MIN_UNIQUE_CARDS {
        Some("insufficient_fair_intel")
    } else if bridge_board.is_none() {
        Some("missing_bridge_combat_board")
    } else {
        None
    };

    if let Some(reason) = skip_reason {
        return Ok(DecisionOutput {
            chosen_idx: raw_chosen_idx,
            move_id: enemy_row.candidates[raw_chosen_idx].move_id.clone(),
            used_lookahead: false,
            lookahead_k: 0,
            probs: raw_probs,
            raw_logits,
            value,
            fallback_reason: Some(reason.to_owned()),
            warning: None,
        });
    }

    // 3. Run Parallel 1-Ply FairIntel Lookahead
    let allchar = allchar_net.expect("checked above");
    let board = bridge_board.expect("checked above");
    let timeout_ms = payload
        .get("lookahead_timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_HARD_TIMEOUT_MS);
    let la_start = Instant::now();
    let deadline = if timeout_ms > 0 {
        Some(la_start + Duration::from_millis(timeout_ms))
    } else {
        None
    };

    let q_res = match catch_unwind(AssertUnwindSafe(|| {
        run_1ply_rollouts(
            em_net,
            allchar,
            payload,
            enemy_row,
            board,
            room_type,
            effective_turn,
            is_initial_roll,
            use_fair_intel,
            k_det,
            DEFAULT_T_ROLLOUT,
            deadline,
        )
    })) {
        Ok(res) => res,
        Err(_) => Err("lookahead_panic_mod_fallback".to_owned()),
    };

    match q_res {
        Ok(q_means) => {
            let elapsed_ms = la_start.elapsed().as_secs_f64() * 1000.0;
            let warning = if elapsed_ms > DEFAULT_SOFT_WARN_MS as f64 {
                Some(format!(
                    "lookahead_slow:{elapsed_ms:.1}ms_gt_{DEFAULT_SOFT_WARN_MS}ms"
                ))
            } else {
                None
            };

            let mut reg_scores = Vec::with_capacity(n_opts);
            for c in 0..n_opts {
                let p_prior = raw_probs_t1[c].max(PROB_FLOOR);
                reg_scores.push(q_means[c] + tau * p_prior.ln());
            }

            let eff_la_temp = if tau > 0.0 {
                temperature * tau
            } else {
                temperature
            };
            let (chosen_idx, probs) = if temperature <= 0.01 {
                let idx = argmax_f64(&reg_scores);
                let probs_temp = if tau > 0.0 { tau } else { 1.0 };
                let probs = softmax_f64(&reg_scores, probs_temp);
                (idx, probs)
            } else {
                let probs = softmax_f64(&reg_scores, eff_la_temp);
                let mut rng = rand::thread_rng();
                let idx = sample_categorical(&probs, &mut rng);
                (idx, probs)
            };

            Ok(DecisionOutput {
                chosen_idx,
                move_id: enemy_row.candidates[chosen_idx].move_id.clone(),
                used_lookahead: true,
                lookahead_k: k_det,
                probs,
                raw_logits,
                value,
                fallback_reason: None,
                warning,
            })
        }
        Err(reason) => Ok(DecisionOutput {
            chosen_idx: raw_chosen_idx,
            move_id: enemy_row.candidates[raw_chosen_idx].move_id.clone(),
            used_lookahead: false,
            lookahead_k: 0,
            probs: raw_probs,
            raw_logits,
            value,
            fallback_reason: Some(format!("lookahead_fallback:{reason}")),
            warning: Some(reason),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_1ply_rollouts(
    em_net: &EnemiesMindNet,
    allchar_net: &E2eNet,
    payload: &Value,
    enemy_row: &EnemyObsRow,
    bridge_board: &Value,
    room_type: &str,
    effective_turn: i32,
    is_initial_roll: bool,
    use_fair_intel: bool,
    k_det: usize,
    rollout_temp: f64,
    deadline: Option<Instant>,
) -> Result<Vec<f64>, String> {
    sts2_content::cards::dispatch::install_default_registry();
    sts2_content::relics::dispatch::ensure_installed();
    sts2_content::potions::dispatch::ensure_installed();

    let char_rs = &enemy_row.character;
    if !matches!(
        char_rs.as_str(),
        "Ironclad" | "Silent" | "Defect" | "Regent" | "Necrobinder"
    ) {
        return Err(format!("unsupported_modded_character:{char_rs}"));
    }
    let ascension = val_i32(
        payload
            .get("ascension")
            .or_else(|| bridge_board.get("ascension")),
        0,
    )
    .clamp(0, 20) as u8;
    let act = enemy_row.act.clamp(1, 4) as u8;
    let floor = enemy_row.floor.max(1);
    let deciding_idx = enemy_row.enemy_idx.max(0) as usize;
    let n_opts = enemy_row.candidates.len();

    let mut board_for_wire = bridge_board.clone();
    if let Some(obj) = board_for_wire.as_object_mut() {
        obj.entry("game_version".to_owned())
            .or_insert_with(|| json!("v0.111.0"));
        obj.entry("room_type".to_owned())
            .or_insert_with(|| json!(room_type));
    }

    let (mut wire, _warnings) =
        sts2_workbench::combat_import::combat_wire_from_bridge(&board_for_wire, char_rs, ascension)
            .map_err(|e| format!("combat_wire_from_bridge: {}", e.0))?;
    wire["combat_id"] = json!(0);
    wire["rng"]["seed"] = json!(0);
    wire["game_version"] = json!("v0.111.0");

    let parsed = sts2_wire::parse_json(&wire).map_err(|e| format!("parse_json: {e}"))?;
    let mut base_cs: CombatState =
        sts2_wire::state_from_dict_impl(&parsed).map_err(|e| format!("state_from_dict: {e}"))?;

    if deciding_idx >= base_cs.enemy_uids.len() {
        return Err(format!(
            "deciding_enemy_idx {deciding_idx} out of range (n_enemies={})",
            base_cs.enemy_uids.len()
        ));
    }

    let fi = fair_intel_from_row(&enemy_row.fair_intel, base_cs.game_version);
    if fi.unique_cards_seen() == 0 {
        return Err("no_recognized_fair_intel_cards".to_owned());
    }
    base_cs.em_mut().fair_intel = fi.clone();
    base_cs.enemy_ai_mode = EnemyAiMode::FairCycleBagExternal;

    // Move any placeholder hand cards into draw so `start_player_turn` draws a fresh 5-card
    // belief hand strictly from FairIntelMemory.
    base_cs.player.draw.append(&mut base_cs.player.hand);

    let min_deck_slots = fi.unique_cards_seen().clamp(10, 25);
    let current_slots = base_cs.player.draw.len() + base_cs.player.discard.len();
    if current_slots < min_deck_slots {
        let to_add = min_deck_slots - current_slots;
        for _ in 0..to_add {
            let next_id = u32::try_from(base_cs.cards.len() + 1).unwrap_or(u32::MAX);
            let uid = CardUid(NonZeroU32::new(next_id).ok_or("nonzero card uid")?);
            let mut placeholder = Card {
                uid,
                card_id: CardId::StrikeIronclad,
                ..Card::pod_defaults()
            };
            placeholder.normalize_for_version(base_cs.game_version);
            base_cs.cards.push(placeholder);
            base_cs.player.draw.push(uid);
        }
    }

    if is_initial_roll {
        base_cs.round = 1;
    } else {
        base_cs.round = base_cs.round.saturating_add(1).max(2);
    }

    let hp_before = base_cs.player.current_hp;
    let player_max_hp = base_cs.player.max_hp.max(1);
    let potions_before = base_cs.potions_used_this_combat();
    let character = base_cs.player.character.unwrap_or(CharacterId::Ironclad);
    let rt = match room_type.trim().to_ascii_lowercase().as_str() {
        "boss" => RoomType::Boss,
        "elite" => RoomType::Elite,
        _ => RoomType::Monster,
    };

    let mut template_rm = sts2_e2e::env::new_run_for(0, character, parsed.ascension);
    template_rm.run_state.game_version = base_cs.game_version;
    template_rm.run_state.act_index = act.max(1);
    template_rm.run_state.total_floor = floor.max(1);
    template_rm.run_state.current_hp = base_cs.player.current_hp;
    template_rm.run_state.max_hp = base_cs.player.max_hp;
    template_rm.run_state.ascension_level = parsed.ascension;
    template_rm.run_state.enemy_ai_mode = EnemyAiMode::FairCycleBagExternal;
    template_rm.run_state.fair_intel = fi.clone();
    template_rm.debug_set_room_type(rt);

    let run_seed = parse_run_seed(payload.get("run_seed"));
    let det_seeds = make_det_seeds(k_det, run_seed, floor, effective_turn, deciding_idx as i32);

    let mut jobs: Vec<BranchJob> = Vec::with_capacity(n_opts * k_det);

    for &det_seed in &det_seeds {
        // Common Random Numbers: construct the blindfolded belief root ONCE per det_seed.
        let mut belief_cs = base_cs.clone();
        sts2_core::fair_intel::blindfold_fair_intel_combat(&mut belief_cs, det_seed);

        let mut belief_deck: Vec<Card> = Vec::with_capacity(
            belief_cs.player.draw.len()
                + belief_cs.player.hand.len()
                + belief_cs.player.discard.len()
                + belief_cs.player.exhaust.len()
                + belief_cs.player.play.len(),
        );
        for &uid in belief_cs
            .player
            .discard
            .iter()
            .chain(belief_cs.player.exhaust.iter())
            .chain(belief_cs.player.play.iter())
            .chain(belief_cs.player.hand.iter())
            .chain(belief_cs.player.draw.iter())
        {
            if let Some(c) = belief_cs.cards.get(uid.0.get() as usize - 1) {
                belief_deck.push(*c);
            }
        }

        let kept_kinds: HashSet<RelicKind> = belief_cs.relics.iter().map(|r| r.kind).collect();
        let mut belief_relics: Vec<RelicId> = fi.seen_relics.keys().copied().collect();
        for rid in RelicId::all_for(belief_cs.game_version) {
            if !fi.has_seen_relic(rid)
                && rid.to_relic_kind().is_some_and(|k| kept_kinds.contains(&k))
            {
                belief_relics.push(rid);
            }
        }

        for (cand_idx, cand) in enemy_row.candidates.iter().enumerate() {
            let mut branch_cs = belief_cs.clone();
            let deciding_uid = *branch_cs
                .enemy_uids
                .get(deciding_idx)
                .ok_or_else(|| format!("deciding_enemy_idx {deciding_idx} out of range"))?;
            let creature_idx = branch_cs
                .creatures
                .iter()
                .position(|c| c.id == deciding_uid.0)
                .ok_or_else(|| format!("deciding enemy uid {deciding_uid:?} missing"))?;

            {
                let species_opt = branch_cs.creatures[creature_idx].species;
                if branch_cs.creatures[creature_idx].ai.is_none() {
                    if let Some(species) = species_opt {
                        let mut fresh_ai = sts2_content::monster_dispatch::build_ai_for_mode(
                            species,
                            sts2_content::monster_dispatch::MonsterSpawnArgs::default(),
                            sts2_content::monster_dispatch::SpawnPosition::default(),
                            parsed.ascension,
                            parsed.game_version,
                            parsed.game_mode,
                        );
                        fresh_ai.set_owner(deciding_uid);
                        branch_cs.creatures[creature_idx].ai = Some(fresh_ai);
                    }
                }
                let ai = branch_cs.creatures[creature_idx]
                    .ai
                    .as_mut()
                    .ok_or_else(|| format!("deciding enemy {deciding_idx} has no MonsterAi"))?;
                ai.set_owner(deciding_uid);
                if !ai.force_current_state_by_name_relaxed(&cand.move_id) {
                    let kind_dbg = species_opt
                        .map_or_else(|| "Unknown".to_owned(), |s| format!("{s:?}"));
                    return Err(format!(
                        "unknown candidate move_id {:?} for enemy {kind_dbg} (idx={deciding_idx})",
                        cand.move_id
                    ));
                }
            }
            branch_cs.creatures[creature_idx].intent =
                sts2_core::combat_loop::compute_creature_intent(&branch_cs, creature_idx);

            branch_cs.phase = CombatPhase::PlayerTurnStart;
            let _ = sts2_core::combat_loop::start_player_turn(&mut branch_cs);

            let active_player_round = branch_cs.round.max(1);
            let root_round = if is_initial_roll {
                active_player_round
            } else {
                active_player_round.saturating_sub(1)
            };

            let mut branch_rm = template_rm.clone();
            branch_rm.run_state.master_deck = belief_deck.clone();
            branch_rm.run_state.relics = belief_relics.clone();
            branch_rm.run_state.rng = branch_cs.run_rng.clone();
            branch_rm.debug_enter_combat(branch_cs, rt);

            let branch_env =
                TrainEnv::new_for_live_lookahead(branch_rm, det_seed as i64, active_player_round);

            jobs.push(BranchJob {
                cand_idx,
                det_seed,
                env: branch_env,
                hp_before,
                player_max_hp,
                potions_before,
                initial_n_combats: 0,
                root_round,
                root_is_combat_start: is_initial_roll,
                active_player_round,
            });
        }
    }

    // Parallelize all `M * K` branches across CPU cores with `rayon`!
    let results: Vec<Result<(usize, f64), String>> = jobs
        .into_par_iter()
        .map(|job| {
            run_single_branch(
                job,
                em_net,
                allchar_net,
                rollout_temp,
                use_fair_intel,
                deadline,
            )
        })
        .collect();

    let mut q_sums = vec![0.0f64; n_opts];
    let mut counts = vec![0usize; n_opts];
    for res in results {
        let (c_idx, q_j) = res?;
        q_sums[c_idx] += q_j;
        counts[c_idx] += 1;
    }

    let mut q_means = Vec::with_capacity(n_opts);
    for c in 0..n_opts {
        q_means.push(q_sums[c] / (counts[c].max(1) as f64));
    }
    Ok(q_means)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_lookahead_k_defaults_and_overrides() {
        assert_eq!(resolve_lookahead_k(&json!({})), 4);
        assert_eq!(resolve_lookahead_k(&json!({"lookahead_k": 0})), 4);
        assert_eq!(resolve_lookahead_k(&json!({"lookahead_k": -2})), 4);
        assert_eq!(resolve_lookahead_k(&json!({"lookahead_k": null})), 4);
        assert_eq!(resolve_lookahead_k(&json!({"lookahead_k": 2})), 2);
        assert_eq!(resolve_lookahead_k(&json!({"lookahead_k": 4})), 4);
        assert_eq!(resolve_lookahead_k(&json!({"lookahead_k": 32})), 16);
    }

    #[test]
    fn test_lookahead_tau_temperature_scale_parity() {
        let raw_logits = [2.4f64, 0.9, -0.5];
        let raw_probs_t1 = softmax_f64(&raw_logits, 1.0);
        let tau = DEFAULT_TAU;
        let q_const = [0.15f64, 0.15, 0.15];
        let reg_scores: Vec<f64> = (0..raw_logits.len())
            .map(|c| q_const[c] + tau * raw_probs_t1[c].max(PROB_FLOOR).ln())
            .collect();

        for &temp in &[0.75, 1.25, 3.0] {
            let p_raw = softmax_f64(&raw_logits, temp);
            let p_la = softmax_f64(&reg_scores, temp * tau);
            for (a, b) in p_raw.iter().zip(p_la.iter()) {
                assert!(
                    (a - b).abs() < 1e-9,
                    "temp={temp}: raw={p_raw:?} vs la={p_la:?}"
                );
            }
        }
    }
}

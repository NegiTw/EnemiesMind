//! Exact pure-Rust port of `runs/enemiesmind_v0_1_0/stage1c/obs_encoder.py`
//! plus direct zero-JSON `RunManager -> EnemyObsRow` extraction for 1-ply lookahead.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use sts2_core::monsters::Intent;
use sts2_core::monster_ai::{EnemyOptionSource, MonsterState};
use sts2_core::run_manager::RunManager;
use sts2_core::{CombatState, FairIntelMemory};

use crate::id_normalizer::{
    CandidateInfo, CommittedIntentInfo, EnemyObsRow, EnemyPublicInfo, FairIntelRow, IntentInfo,
    PlayerPublicInfo,
};

pub const MAX_ENEMIES: usize = 8;
pub const MAX_CANDIDATES: usize = 6;
pub const MAX_INTEL_CARDS: usize = 64;
pub const MAX_INTEL_RELICS: usize = 16;

pub const GLOBAL_FEAT_DIM: usize = 36;
pub const ENEMY_FEAT_DIM: usize = 28;
pub const CAND_FEAT_DIM: usize = 24;
pub const INTEL_CARD_FEAT_DIM: usize = 2;
pub const INTEL_RELIC_FEAT_DIM: usize = 1;

#[derive(Debug, Clone, Deserialize)]
pub struct EncoderConfig {
    pub max_enemies: usize,
    pub max_candidates: usize,
    pub max_intel_cards: usize,
    pub max_intel_relics: usize,
    pub monster_vocab_size: usize,
    pub move_vocab_size: usize,
    pub card_vocab_size: usize,
    pub relic_vocab_size: usize,
    pub num_characters: usize,
    pub global_feat_dim: usize,
    pub enemy_feat_dim: usize,
    pub cand_feat_dim: usize,
    pub intel_card_feat_dim: usize,
    pub intel_relic_feat_dim: usize,
    pub global_intel_slice: [usize; 2],
    pub character_to_id: HashMap<String, usize>,
    pub player_power_slots: HashMap<String, usize>,
    pub enemy_power_slots: HashMap<String, usize>,
    pub negative_powers: HashSet<String>,
}

#[derive(Debug, Clone)]
pub struct EncodedEnemyObs {
    pub char_id: usize,
    pub acting_slot: usize,
    pub global_feats: [f32; GLOBAL_FEAT_DIM],
    pub enemy_kind_ids: [usize; MAX_ENEMIES],
    pub enemy_feats: [[f32; ENEMY_FEAT_DIM]; MAX_ENEMIES],
    pub enemy_mask: [bool; MAX_ENEMIES],
    pub cand_move_ids: [usize; MAX_CANDIDATES],
    pub cand_feats: [[f32; CAND_FEAT_DIM]; MAX_CANDIDATES],
    pub cand_mask: [bool; MAX_CANDIDATES],
    pub intel_card_ids: [usize; MAX_INTEL_CARDS],
    pub intel_card_feats: [[f32; INTEL_CARD_FEAT_DIM]; MAX_INTEL_CARDS],
    pub intel_card_mask: [bool; MAX_INTEL_CARDS],
    pub intel_relic_ids: [usize; MAX_INTEL_RELICS],
    pub intel_relic_feats: [[f32; INTEL_RELIC_FEAT_DIM]; MAX_INTEL_RELICS],
    pub intel_relic_mask: [bool; MAX_INTEL_RELICS],
}

#[inline]
pub fn stable_hash_id(text: &str, vocab_size: usize) -> usize {
    if text.is_empty() || vocab_size <= 1 {
        return 0;
    }
    let h = crc32fast::hash(text.as_bytes());
    1 + ((h as usize) % (vocab_size - 1))
}

#[inline]
fn signed_log(x: f64, scale: f64) -> f64 {
    if x == 0.0 {
        return 0.0;
    }
    let s = if x > 0.0 { 1.0 } else { -1.0 };
    s * x.abs().ln_1p() / scale
}

struct IntentSummary {
    total_dmg: f64,
    max_per_hit: f64,
    total_hits: f64,
    has_attack: f64,
    has_multi: f64,
    has_death_blow: f64,
    total_block: f64,
    has_defend: f64,
    has_buff: f64,
    buff_amt: f64,
    has_debuff: f64,
    debuff_amt: f64,
    has_debuff_strong: f64,
    has_status: f64,
    has_summon: f64,
    has_heal: f64,
    has_passive: f64,
}

fn summarize_intents(intents: &[IntentInfo]) -> IntentSummary {
    let mut s = IntentSummary {
        total_dmg: 0.0,
        max_per_hit: 0.0,
        total_hits: 0.0,
        has_attack: 0.0,
        has_multi: 0.0,
        has_death_blow: 0.0,
        total_block: 0.0,
        has_defend: 0.0,
        has_buff: 0.0,
        buff_amt: 0.0,
        has_debuff: 0.0,
        debuff_amt: 0.0,
        has_debuff_strong: 0.0,
        has_status: 0.0,
        has_summon: 0.0,
        has_heal: 0.0,
        has_passive: 0.0,
    };

    for it in intents {
        match it.kind.as_str() {
            "attack" => {
                let d = f64::from(it.damage);
                let h = f64::from(it.hits);
                s.total_dmg += d * h;
                if d > s.max_per_hit {
                    s.max_per_hit = d;
                }
                s.total_hits += h;
                s.has_attack = 1.0;
            }
            "multi_attack" => {
                let d = f64::from(it.damage);
                let h = f64::from(it.hits);
                s.total_dmg += d * h;
                if d > s.max_per_hit {
                    s.max_per_hit = d;
                }
                s.total_hits += h;
                s.has_attack = 1.0;
                s.has_multi = 1.0;
            }
            "death_blow" => {
                let d = f64::from(it.damage);
                let h = f64::from(it.hits);
                s.total_dmg += d * h;
                if d > s.max_per_hit {
                    s.max_per_hit = d;
                }
                s.total_hits += h;
                s.has_attack = 1.0;
                s.has_death_blow = 1.0;
            }
            "defend" => {
                s.total_block += f64::from(it.block);
                s.has_defend = 1.0;
            }
            "buff" => {
                s.has_buff = 1.0;
                s.buff_amt += f64::from(it.amount);
            }
            "debuff" => {
                s.has_debuff = 1.0;
                s.debuff_amt += f64::from(it.amount);
            }
            "debuff_strong" => {
                s.has_debuff = 1.0;
                s.has_debuff_strong = 1.0;
            }
            "status_card" => {
                s.has_debuff = 1.0;
                s.has_status = 1.0;
            }
            "summon" => {
                s.has_summon = 1.0;
            }
            "heal" => {
                s.has_heal = 1.0;
            }
            _ => {
                s.has_passive = 1.0;
            }
        }
    }
    s
}

pub fn encode_enemy_obs(
    cfg: &EncoderConfig,
    row: &EnemyObsRow,
    effective_turn: i32,
    is_initial_roll: bool,
    potions_used_this_combat: i32,
    use_fair_intel: bool,
) -> Result<EncodedEnemyObs, String> {
    let n_opts = row.candidates.len();
    if n_opts == 0 || n_opts > MAX_CANDIDATES {
        return Err(format!(
            "Unsupported n_options={n_opts} (MAX_CANDIDATES={MAX_CANDIDATES})"
        ));
    }

    let mut committed_by_idx: HashMap<i32, &[IntentInfo]> = HashMap::new();
    for cm in &row.committed_intents {
        committed_by_idx.insert(cm.enemy_idx, &cm.intents);
    }

    // 1. Global / Player features
    let char_id = *cfg.character_to_id.get(&row.character).unwrap_or(&5);
    let act = row.act;
    let floor = row.floor;
    let p_hp = f64::from(row.player.hp);
    let p_max_hp = f64::from(row.player.max_hp.max(1));
    let p_block = f64::from(row.player.block);
    let p_energy = f64::from(row.player.energy);
    let n_potions = row.player.n_potions as f64;

    let n_total_enemies = row.enemies.len();
    let n_alive_enemies = row.enemies.iter().filter(|e| !e.is_dead).count();

    let mut global_feats = [0.0f32; GLOBAL_FEAT_DIM];
    global_feats[0] = (f64::from(act) / 3.0) as f32;
    if (1..=3).contains(&act) {
        global_feats[act as usize] = 1.0;
    }
    global_feats[4] = (f64::from(floor.min(60)) / 50.0) as f32;
    global_feats[5] = (f64::from(effective_turn.min(30)) / 15.0) as f32;
    global_feats[6] = if is_initial_roll { 1.0 } else { 0.0 };
    global_feats[7] = (p_hp / 100.0) as f32;
    global_feats[8] = (p_max_hp / 100.0) as f32;
    global_feats[9] = (p_hp / p_max_hp) as f32;
    global_feats[10] = (p_block.min(150.0) / 50.0) as f32;
    global_feats[11] = (p_energy.min(10.0) / 5.0) as f32;
    global_feats[12] = (n_potions.min(6.0) / 5.0) as f32;
    global_feats[13] = (f64::from(potions_used_this_combat).min(6.0) / 5.0) as f32;
    global_feats[14] = ((n_alive_enemies as f64).min(8.0) / 5.0) as f32;
    global_feats[15] = ((n_total_enemies as f64).min(8.0) / 5.0) as f32;

    if use_fair_intel {
        global_feats[16] = ((row.fair_intel.n_unique_cards as f64).min(80.0) / 50.0) as f32;
        global_feats[17] = ((row.fair_intel.n_unique_relics as f64).min(25.0) / 15.0) as f32;
        global_feats[18] = (f64::from(row.fair_intel.total_card_plays).ln_1p() / 5.0) as f32;
        global_feats[19] = (f64::from(row.fair_intel.total_relic_triggers).ln_1p() / 5.0) as f32;
    }

    let mut pos_cnt = 0usize;
    let mut neg_cnt = 0usize;
    for (pk, amt) in &row.player.powers {
        let amt_f = f64::from(*amt);
        if let Some(&slot) = cfg.player_power_slots.get(pk) {
            if 20 + slot < GLOBAL_FEAT_DIM {
                global_feats[20 + slot] += signed_log(amt_f, 4.0) as f32;
            }
        }
        if cfg.negative_powers.contains(pk) || amt_f < 0.0 {
            neg_cnt += 1;
        } else {
            pos_cnt += 1;
        }
    }
    global_feats[34] = ((pos_cnt as f64).min(15.0) / 10.0) as f32;
    global_feats[35] = ((neg_cnt as f64).min(10.0) / 5.0) as f32;

    // 2. Arena Enemy Entity Tokens
    let selected_enemies: Vec<&EnemyPublicInfo> = if row.enemies.len() <= MAX_ENEMIES {
        row.enemies.iter().collect()
    } else {
        let mut prioritized: Vec<&EnemyPublicInfo> = row.enemies.iter().collect();
        prioritized.sort_by_key(|e| {
            (
                if e.idx == row.enemy_idx { 0u8 } else { 1u8 },
                if !e.is_dead { 0u8 } else { 1u8 },
                e.idx,
            )
        });
        prioritized.truncate(MAX_ENEMIES);
        prioritized.sort_by_key(|e| e.idx);
        prioritized
    };

    let mut enemy_kind_ids = [0usize; MAX_ENEMIES];
    let mut enemy_feats = [[0.0f32; ENEMY_FEAT_DIM]; MAX_ENEMIES];
    let mut enemy_mask = [false; MAX_ENEMIES];
    let mut acting_slot = 0usize;

    for (slot_i, e) in selected_enemies.iter().enumerate() {
        let is_acting = e.idx == row.enemy_idx;
        if is_acting {
            acting_slot = slot_i;
        }
        let e_hp = f64::from(e.hp.max(0));
        let e_max_hp = f64::from(e.max_hp.max(1));
        let e_block = f64::from(e.block);

        enemy_mask[slot_i] = true;
        enemy_kind_ids[slot_i] = stable_hash_id(&e.kind, cfg.monster_vocab_size);

        let ef = &mut enemy_feats[slot_i];
        ef[0] = if is_acting { 1.0 } else { 0.0 };
        ef[1] = if e.is_dead { 0.0 } else { 1.0 };
        ef[2] = (e_hp.min(600.0) / 200.0) as f32;
        ef[3] = (e_max_hp.min(600.0) / 200.0) as f32;
        ef[4] = (e_hp / e_max_hp) as f32;
        ef[5] = (e_block.min(150.0) / 50.0) as f32;
        ef[6] = (f64::from(e.idx).min(8.0) / 5.0) as f32;

        let s = if let Some(&committed_intents) = committed_by_idx.get(&e.idx) {
            ef[7] = 1.0;
            summarize_intents(committed_intents)
        } else {
            ef[7] = 0.0;
            if let Some(prev_it) = &e.intent {
                summarize_intents(std::slice::from_ref(prev_it))
            } else {
                summarize_intents(&[])
            }
        };

        ef[8] = (s.total_dmg.min(120.0) / 40.0) as f32;
        ef[9] = (s.max_per_hit.min(80.0) / 30.0) as f32;
        ef[10] = (s.total_hits.min(8.0) / 5.0) as f32;
        ef[11] = s.has_attack as f32;
        ef[12] = (s.total_block.min(80.0) / 30.0) as f32;
        ef[13] = s.has_defend as f32;
        ef[14] = s.has_buff as f32;
        ef[15] = signed_log(s.buff_amt, 4.0) as f32;
        ef[16] = s.has_debuff as f32;
        ef[17] = signed_log(s.debuff_amt, 4.0) as f32;
        ef[18] = s.has_summon as f32;
        ef[19] = s.has_heal as f32;
        ef[20] = s.has_passive.max(s.has_death_blow) as f32;

        for (pk, amt) in &e.powers {
            if let Some(&ps) = cfg.enemy_power_slots.get(pk) {
                if 21 + ps < ENEMY_FEAT_DIM {
                    ef[21 + ps] += signed_log(f64::from(*amt), 4.0) as f32;
                }
            }
        }
    }

    // 3. Candidate Moves
    let mut cand_move_ids = [0usize; MAX_CANDIDATES];
    let mut cand_feats = [[0.0f32; CAND_FEAT_DIM]; MAX_CANDIDATES];
    let mut cand_mask = [false; MAX_CANDIDATES];

    let w_sum: f64 = row.candidates.iter().map(|c| c.weight).sum();
    for (ci, cand) in row.candidates.iter().enumerate() {
        cand_mask[ci] = true;
        let move_key = format!("{}:{}", row.enemy_kind, cand.move_id);
        cand_move_ids[ci] = stable_hash_id(&move_key, cfg.move_vocab_size);

        let cf = &mut cand_feats[ci];
        let is_bag = cand.source == "cycle_bag";
        cf[0] = if is_bag { 1.0 } else { 0.0 };
        cf[1] = if cand.refilled { 1.0 } else { 0.0 };
        cf[2] = if !is_bag && w_sum > 0.0 {
            (cand.weight / w_sum) as f32
        } else {
            0.0
        };
        cf[3] = (f64::from(cand.phase_idx).min(5.0) / 4.0) as f32;
        cf[4] = (f64::from(cand.block_idx).min(6.0) / 5.0) as f32;
        cf[5] = ((cand.intents.len() as f64).min(4.0) / 3.0) as f32;

        let s = summarize_intents(&cand.intents);
        cf[6] = (s.total_dmg.min(120.0) / 40.0) as f32;
        cf[7] = (s.max_per_hit.min(80.0) / 30.0) as f32;
        cf[8] = (s.total_hits.min(8.0) / 5.0) as f32;
        cf[9] = s.has_attack as f32;
        cf[10] = s.has_multi as f32;
        cf[11] = s.has_death_blow as f32;
        cf[12] = (s.total_block.min(80.0) / 30.0) as f32;
        cf[13] = s.has_defend as f32;
        cf[14] = s.has_buff as f32;
        cf[15] = signed_log(s.buff_amt, 4.0) as f32;
        cf[16] = s.has_debuff as f32;
        cf[17] = signed_log(s.debuff_amt, 4.0) as f32;
        cf[18] = s.has_debuff_strong as f32;
        cf[19] = s.has_status as f32;
        cf[20] = s.has_summon as f32;
        cf[21] = s.has_heal as f32;
        cf[22] = s.has_passive as f32;
        let unblocked_est = (s.total_dmg - p_block).max(0.0);
        cf[23] = (unblocked_est / p_hp.max(1.0)).min(2.0) as f32;
    }

    // 4. FairIntelMemory (strictly zero-cheat)
    let mut intel_card_ids = [0usize; MAX_INTEL_CARDS];
    let mut intel_card_feats = [[0.0f32; INTEL_CARD_FEAT_DIM]; MAX_INTEL_CARDS];
    let mut intel_card_mask = [false; MAX_INTEL_CARDS];

    let mut intel_relic_ids = [0usize; MAX_INTEL_RELICS];
    let mut intel_relic_feats = [[0.0f32; INTEL_RELIC_FEAT_DIM]; MAX_INTEL_RELICS];
    let mut intel_relic_mask = [false; MAX_INTEL_RELICS];

    if use_fair_intel {
        if !row.fair_intel.seen_cards.is_empty() {
            let cards: Vec<&(String, bool, u32)> =
                if row.fair_intel.seen_cards.len() > MAX_INTEL_CARDS {
                    let mut tmp: Vec<&(String, bool, u32)> =
                        row.fair_intel.seen_cards.iter().collect();
                    tmp.sort_by(|a, b| {
                        b.2.cmp(&a.2)
                            .then_with(|| a.0.cmp(&b.0))
                            .then_with(|| a.1.cmp(&b.1))
                    });
                    tmp.truncate(MAX_INTEL_CARDS);
                    tmp
                } else {
                    row.fair_intel.seen_cards.iter().collect()
                };
            for (i, (cid, upg, cnt)) in cards.into_iter().enumerate() {
                intel_card_ids[i] = stable_hash_id(cid, cfg.card_vocab_size);
                intel_card_feats[i][0] = if *upg { 1.0 } else { 0.0 };
                intel_card_feats[i][1] = (f64::from(*cnt).ln_1p() / 4.0) as f32;
                intel_card_mask[i] = true;
            }
        }

        if !row.fair_intel.seen_relics.is_empty() {
            let relics: Vec<&(String, u32)> =
                if row.fair_intel.seen_relics.len() > MAX_INTEL_RELICS {
                    let mut tmp: Vec<&(String, u32)> =
                        row.fair_intel.seen_relics.iter().collect();
                    tmp.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    tmp.truncate(MAX_INTEL_RELICS);
                    tmp
                } else {
                    row.fair_intel.seen_relics.iter().collect()
                };
            for (i, (rid, cnt)) in relics.into_iter().enumerate() {
                intel_relic_ids[i] = stable_hash_id(rid, cfg.relic_vocab_size);
                intel_relic_feats[i][0] = (f64::from(*cnt).ln_1p() / 4.0) as f32;
                intel_relic_mask[i] = true;
            }
        }
    }

    Ok(EncodedEnemyObs {
        char_id,
        acting_slot,
        global_feats,
        enemy_kind_ids,
        enemy_feats,
        enemy_mask,
        cand_move_ids,
        cand_feats,
        cand_mask,
        intel_card_ids,
        intel_card_feats,
        intel_card_mask,
        intel_relic_ids,
        intel_relic_feats,
        intel_relic_mask,
    })
}

// ---------------------------------------------------------------------------
// Direct zero-JSON `RunManager -> EnemyObsRow` builders for 1-ply Lookahead
// (exact parity with `sts2-py/src/e2e_train.rs`)
// ---------------------------------------------------------------------------

fn intent_info_from_core(intent: Intent) -> IntentInfo {
    match intent {
        Intent::Attack { damage } => IntentInfo {
            kind: "attack".to_owned(),
            damage,
            hits: 1,
            block: 0,
            amount: 1,
        },
        Intent::MultiAttack { damage, hits } => IntentInfo {
            kind: "multi_attack".to_owned(),
            damage,
            hits: i32::from(hits),
            block: 0,
            amount: 1,
        },
        Intent::Defend { block } => IntentInfo {
            kind: "defend".to_owned(),
            damage: 0,
            hits: 1,
            block,
            amount: 1,
        },
        Intent::Buff { amount, .. } => IntentInfo {
            kind: "buff".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount,
        },
        Intent::Debuff { amount, .. } => IntentInfo {
            kind: "debuff".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount,
        },
        Intent::DebuffStrong => IntentInfo {
            kind: "debuff_strong".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount: 1,
        },
        Intent::StatusCard => IntentInfo {
            kind: "status_card".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount: 1,
        },
        Intent::Summon => IntentInfo {
            kind: "summon".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount: 1,
        },
        Intent::Heal => IntentInfo {
            kind: "heal".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount: 1,
        },
        Intent::Stun => IntentInfo {
            kind: "stun".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount: 1,
        },
        Intent::Sleep => IntentInfo {
            kind: "sleep".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount: 1,
        },
        Intent::Escape => IntentInfo {
            kind: "escape".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount: 1,
        },
        Intent::DeathBlow { damage } => IntentInfo {
            kind: "death_blow".to_owned(),
            damage,
            hits: 1,
            block: 0,
            amount: 1,
        },
        _ => IntentInfo {
            kind: "unknown".to_owned(),
            damage: 0,
            hits: 1,
            block: 0,
            amount: 1,
        },
    }
}

fn fair_intel_row_from_core(fi: &FairIntelMemory) -> FairIntelRow {
    let seen_cards = fi
        .seen_cards
        .iter()
        .map(|(&(cid, upg), &cnt)| (format!("{cid:?}"), upg, cnt))
        .collect();
    let seen_relics = fi
        .seen_relics
        .iter()
        .map(|(&rid, &cnt)| (format!("{rid:?}"), cnt))
        .collect();
    let seen_enchanted_cards = fi
        .seen_card_enchantments
        .iter()
        .filter(|(_, s)| !s.is_empty())
        .map(|(&(cid, upg), _)| (format!("{cid:?}"), upg))
        .collect();
    FairIntelRow {
        seen_cards,
        seen_enchanted_cards,
        seen_relics,
        n_unique_cards: fi.unique_cards_seen(),
        n_unique_relics: fi.unique_relics_seen(),
        total_card_plays: fi.total_card_plays,
        total_relic_triggers: fi.total_relic_triggers,
    }
}

fn public_player_and_enemies(
    cs: &CombatState,
    energy_override: Option<i32>,
) -> (PlayerPublicInfo, Vec<EnemyPublicInfo>) {
    let mut p_powers = Vec::with_capacity(cs.player.powers.len());
    for pu in &cs.player.powers {
        if let Some(p) = cs.powers.iter().find(|p| p.id == pu.0) {
            p_powers.push((format!("{:?}", p.kind), p.amount));
        }
    }
    let player = PlayerPublicInfo {
        hp: cs.player.current_hp,
        max_hp: cs.player.max_hp.max(1),
        block: cs.player.block,
        energy: energy_override.unwrap_or(cs.player.energy),
        powers: p_powers,
        n_potions: cs.player.potions.len(),
    };

    let mut enemies = Vec::with_capacity(cs.enemy_uids.len());
    for (k, &uid) in cs.enemy_uids.iter().enumerate() {
        if let Some(c) = cs.creatures.iter().find(|c| c.id == uid.0) {
            let mut ep = Vec::with_capacity(c.powers.len());
            for pu in &c.powers {
                if let Some(p) = cs.powers.iter().find(|p| p.id == pu.0) {
                    ep.push((format!("{:?}", p.kind), p.amount));
                }
            }
            enemies.push(EnemyPublicInfo {
                idx: k as i32,
                kind: c
                    .species
                    .map_or_else(|| "Unknown".to_owned(), |s| format!("{s:?}")),
                hp: c.current_hp,
                max_hp: c.max_hp.max(1),
                block: c.block,
                is_dead: c.current_hp <= 0,
                powers: ep,
                intent: c.intent.map(intent_info_from_core),
            });
        }
    }
    (player, enemies)
}

pub fn enemy_decision_row_from_rm(rm: &RunManager) -> Result<EnemyObsRow, String> {
    let cs = rm
        .combat
        .as_ref()
        .ok_or_else(|| "enemy decision without active combat".to_owned())?;
    let pending = cs
        .pending_enemy_decision()
        .ok_or_else(|| "missing pending_enemy_decision".to_owned())?;
    let deciding_c = cs
        .creatures
        .iter()
        .find(|c| c.id == pending.enemy_uid.0)
        .ok_or_else(|| "deciding enemy missing from creatures".to_owned())?;
    let ai = deciding_c
        .ai
        .as_ref()
        .ok_or_else(|| "deciding enemy has no MonsterAi".to_owned())?;

    let mut candidates = Vec::with_capacity(pending.candidates.len());
    for (i, cand) in pending.candidates.iter().enumerate() {
        let (source, phase_idx, block_idx, refilled, weight) = match cand.source {
            EnemyOptionSource::CycleBag {
                phase_idx,
                block_idx,
                refilled,
            } => (
                "cycle_bag".to_owned(),
                i32::from(phase_idx),
                i32::from(block_idx),
                refilled,
                0.0,
            ),
            EnemyOptionSource::RandomBranch { branch_idx, weight } => (
                "random_branch".to_owned(),
                0,
                branch_idx as i32,
                false,
                f64::from(weight),
            ),
        };
        let intents = if let Some(MonsterState::Move(m)) = ai.states.get(cand.move_id) {
            m.intents.iter().copied().map(intent_info_from_core).collect()
        } else {
            Vec::new()
        };
        candidates.push(CandidateInfo {
            option_idx: i,
            source,
            move_id: cand.move_id.to_owned(),
            weight,
            phase_idx,
            block_idx,
            refilled,
            intents,
        });
    }

    let mut committed_intents = Vec::new();
    for (k, &uid) in cs.enemy_uids.iter().enumerate().take(pending.enemy_idx) {
        if let Some(c) = cs.creatures.iter().find(|c| c.id == uid.0) {
            let intents = if let Some(m) = c.ai.as_ref().and_then(|a| a.current_move_opt()) {
                m.intents.iter().copied().map(intent_info_from_core).collect()
            } else if let Some(intent) = c.intent {
                vec![intent_info_from_core(intent)]
            } else {
                Vec::new()
            };
            committed_intents.push(CommittedIntentInfo {
                enemy_idx: k as i32,
                intents,
            });
        }
    }

    let (player, enemies) = public_player_and_enemies(cs, None);
    let fi = cs.fair_intel().unwrap_or(&rm.run_state.fair_intel);

    Ok(EnemyObsRow {
        enemy_idx: pending.enemy_idx as i32,
        enemy_kind: deciding_c
            .species
            .map_or_else(|| "Unknown".to_owned(), |s| format!("{s:?}")),
        turn: i32::from(cs.round),
        floor: rm.run_state.total_floor,
        act: i32::from(rm.run_state.act_index),
        character: format!("{:?}", rm.character_id),
        player,
        enemies,
        candidates,
        committed_intents,
        fair_intel: fair_intel_row_from_core(fi),
    })
}

pub fn bootstrap_enemy_obs_row_from_rm(rm: &RunManager) -> Result<EnemyObsRow, String> {
    let cs = rm
        .combat
        .as_ref()
        .ok_or_else(|| "bootstrap obs without active combat".to_owned())?;

    let mut acting_idx: usize = 0;
    let mut acting_creature: Option<&sts2_core::Creature> = None;
    for (k, &uid) in cs.enemy_uids.iter().enumerate() {
        if let Some(c) = cs.creatures.iter().find(|c| c.id == uid.0) {
            if acting_creature.is_none() || c.current_hp > 0 {
                acting_idx = k;
                acting_creature = Some(c);
                if c.current_hp > 0 {
                    break;
                }
            }
        }
    }

    let move_id = acting_creature
        .and_then(|c| c.ai.as_ref())
        .and_then(|a| a.current_move_opt())
        .map_or("DETERMINISTIC", |m| m.id)
        .to_owned();

    let intents = if let Some(c) = acting_creature {
        if let Some(m) = c.ai.as_ref().and_then(|a| a.current_move_opt()) {
            m.intents.iter().copied().map(intent_info_from_core).collect()
        } else if let Some(intent) = c.intent {
            vec![intent_info_from_core(intent)]
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let candidates = vec![CandidateInfo {
        option_idx: 0,
        source: "cycle_bag".to_owned(),
        move_id,
        weight: 0.0,
        phase_idx: 0,
        block_idx: 0,
        refilled: false,
        intents,
    }];

    let (player, enemies) = public_player_and_enemies(cs, Some(0));
    let fi = cs.fair_intel().unwrap_or(&rm.run_state.fair_intel);

    Ok(EnemyObsRow {
        enemy_idx: acting_idx as i32,
        enemy_kind: acting_creature
            .and_then(|c| c.species)
            .map_or_else(|| "Unknown".to_owned(), |s| format!("{s:?}")),
        turn: i32::from(cs.round),
        floor: rm.run_state.total_floor,
        act: i32::from(rm.run_state.act_index),
        character: format!("{:?}", rm.character_id),
        player,
        enemies,
        candidates,
        committed_intents: Vec::new(),
        fair_intel: fair_intel_row_from_core(fi),
    })
}

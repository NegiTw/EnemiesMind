//! The e2e training env (`sts2_e2e::train::TrainEnv`) for the rollout worker.
//!
//! `ppo.e2e.rsenv.RsE2EEnv` wraps [`PyE2eTrainEnv`] behind `E2EEnv`'s
//! interface: every `reset` / `step` returns either a stored row (its
//! decision fields, the reward and, unless `encode=False`, the tokenized row
//! as bytes, see [`crate::e2e::tokrow_dict`]) or the segment's end. The
//! practice captures and the F9-sampled states queue up here until the host
//! drains them.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use pyo3::create_exception;
use pyo3::exceptions::{PyIndexError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use sts2_e2e::contracts as ct;
use sts2_e2e::tokens::{self, RareMap, TokCache};
use sts2_e2e::train::{Caps, SegmentSpec, StepError, TrainEnv, TrainStep, TrainTerminal};

create_exception!(
    sts2_rs_em,
    E2eEnvRaise,
    PyRuntimeError,
    "An error `E2eTrainEnv.reset` / `step` raises where the Python `E2EEnv`\n\
     raises instead of ending the segment: `args == (etype, msg)`, the Python\n\
     exception type's name and its message. `ppo.e2e.rsenv` re-raises it as\n\
     that type (`SchemaError`, `GameVersionMismatch`, ...)."
);

use crate::run_manager::PyRunManager;
use crate::value_to_py;

/// One training segment over its own run (`E2EEnv`'s Rust twin).
#[pyclass(name = "E2eTrainEnv", module = "sts2_rs_em", unsendable)]
#[derive(Debug)]
pub struct PyE2eTrainEnv {
    env: TrainEnv,
    cache: TokCache,
    encode: bool,
    priv_: bool,
    detail: bool,
    rare: Option<Arc<RareMap>>,
}

/// The combat teacher's `RareMap` (`RareMap.to_json()`), parsed once per
/// worker and shared by its envs.
#[pyclass(name = "E2eRareMap", module = "sts2_rs_em", frozen)]
#[derive(Debug)]
pub struct PyE2eRareMap {
    map: Arc<RareMap>,
}

#[pymethods]
impl PyE2eRareMap {
    /// From `RareMap.to_json()` (`{slot: [row, ...]}`).
    ///
    /// Raises:
    ///     ValueError: not a rare map.
    #[new]
    fn new(maps: &Bound<'_, PyAny>) -> PyResult<Self> {
        let v: serde_json::Value = pythonize::depythonize(maps)
            .map_err(|e| PyValueError::new_err(format!("E2eRareMap: {e}")))?;
        Ok(Self {
            map: Arc::new(RareMap::from_value(&v).map_err(PyValueError::new_err)?),
        })
    }
}

fn panic_msg(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "Rust panic".to_owned())
}

fn intent_summary_dict<'py>(
    py: Python<'py>,
    intent: sts2_core::monsters::Intent,
) -> PyResult<Bound<'py, PyDict>> {
    use sts2_core::monsters::Intent;
    let d = PyDict::new(py);
    match intent {
        Intent::Attack { damage } => {
            d.set_item("kind", "attack")?;
            d.set_item("damage", damage)?;
            d.set_item("hits", 1)?;
        }
        Intent::MultiAttack { damage, hits } => {
            d.set_item("kind", "multi_attack")?;
            d.set_item("damage", damage)?;
            d.set_item("hits", hits)?;
        }
        Intent::Defend { block } => {
            d.set_item("kind", "defend")?;
            d.set_item("block", block)?;
        }
        Intent::Buff { kind, amount } => {
            d.set_item("kind", "buff")?;
            d.set_item("power", format!("{kind:?}"))?;
            d.set_item("amount", amount)?;
        }
        Intent::Debuff { kind, amount } => {
            d.set_item("kind", "debuff")?;
            d.set_item("power", format!("{kind:?}"))?;
            d.set_item("amount", amount)?;
        }
        Intent::DebuffStrong => {
            d.set_item("kind", "debuff_strong")?;
        }
        Intent::StatusCard => {
            d.set_item("kind", "status_card")?;
        }
        Intent::Summon => {
            d.set_item("kind", "summon")?;
        }
        Intent::Heal => {
            d.set_item("kind", "heal")?;
        }
        Intent::Stun => {
            d.set_item("kind", "stun")?;
        }
        Intent::Sleep => {
            d.set_item("kind", "sleep")?;
        }
        Intent::Escape => {
            d.set_item("kind", "escape")?;
        }
        Intent::DeathBlow { damage } => {
            d.set_item("kind", "death_blow")?;
            d.set_item("damage", damage)?;
            d.set_item("hits", 1)?;
        }
        Intent::Unknown | _ => {
            d.set_item("kind", "unknown")?;
        }
    }
    Ok(d)
}

pub(crate) fn fair_intel_dict<'py>(
    py: Python<'py>,
    fi: &sts2_core::FairIntelMemory,
) -> PyResult<Bound<'py, PyDict>> {
    let o = PyDict::new(py);
    let cards = PyList::empty(py);
    for (&(cid, upg), &cnt) in &fi.seen_cards {
        cards.append((format!("{cid:?}"), upg, cnt))?;
    }
    let relics = PyList::empty(py);
    for (&rid, &cnt) in &fi.seen_relics {
        relics.append((format!("{rid:?}"), cnt))?;
    }
    let enchantments = PyList::empty(py);
    for (&(cid, upg), eids) in &fi.seen_card_enchantments {
        let ench_names: Vec<&'static str> = eids.iter().map(|e| e.python_name()).collect();
        let ench_cnt = fi
            .seen_enchanted_card_plays
            .get(&(cid, upg))
            .copied()
            .unwrap_or(1);
        enchantments.append((format!("{cid:?}"), upg, ench_names, ench_cnt))?;
    }
    o.set_item("seen_cards", cards)?;
    o.set_item("seen_relics", relics)?;
    o.set_item("seen_enchantments", enchantments)?;
    o.set_item("n_unique_cards", fi.unique_cards_seen())?;
    o.set_item("n_unique_relics", fi.unique_relics_seen())?;
    o.set_item("n_unique_enchanted_cards", fi.unique_enchanted_cards_seen())?;
    o.set_item("total_card_plays", fi.total_card_plays)?;
    o.set_item("total_relic_triggers", fi.total_relic_triggers)?;
    o.set_item("total_enchanted_card_plays", fi.total_enchanted_card_plays)?;
    Ok(o)
}

pub(crate) fn combat_telemetry_list<'py>(
    py: Python<'py>,
    rows: &[sts2_core::CombatTelemetry],
) -> PyResult<Bound<'py, PyList>> {
    let out = PyList::empty(py);
    for t in rows {
        let d = PyDict::new(py);
        d.set_item("floor", t.floor)?;
        d.set_item("act", t.act)?;
        d.set_item("won", t.won)?;
        d.set_item("player_hp_lost", t.player_hp_lost)?;
        d.set_item("unblocked_damage_received", t.unblocked_damage_received)?;
        d.set_item("potions_used", t.potions_used)?;
        d.set_item("enemy_decisions_count", t.enemy_decisions_count)?;
        out.append(d)?;
    }
    Ok(out)
}

fn terminal_dict<'py>(py: Python<'py>, t: &TrainTerminal) -> PyResult<Bound<'py, PyDict>> {
    let o = PyDict::new(py);
    o.set_item("kind", "terminal")?;
    o.set_item("turn_owner", "terminal")?;
    o.set_item("outcome", t.outcome)?;
    o.set_item("won", t.won)?;
    o.set_item("cap", t.cap)?;
    o.set_item("reward", t.reward)?;
    o.set_item("total_reward", t.total_reward)?;
    o.set_item("unassigned_reward", t.unassigned_reward)?;
    o.set_item("rows", t.rows)?;
    o.set_item("steps", t.steps)?;
    o.set_item("floor", t.floor)?;
    o.set_item("act", t.act)?;
    o.set_item("bosses", t.bosses)?;
    o.set_item("reached_boss2", t.reached_boss2)?;
    let c = PyDict::new(py);
    for (k, v) in &t.counts {
        c.set_item(k, v)?;
    }
    o.set_item("counts", c)?;
    o.set_item("etype", t.etype.as_deref())?;
    o.set_item("error", t.error.as_deref())?;
    Ok(o)
}

fn enemy_decision_dict_from_rm<'py>(
    py: Python<'py>,
    rm: &sts2_core::run_manager::RunManager,
) -> PyResult<Bound<'py, PyDict>> {
    let cs = rm
        .combat
        .as_ref()
        .ok_or_else(|| PyRuntimeError::new_err("enemy decision without active combat"))?;
    let pending = cs
        .pending_enemy_decision()
        .ok_or_else(|| PyRuntimeError::new_err("missing pending_enemy_decision"))?;
    let deciding_c = cs
        .creatures
        .iter()
        .find(|c| c.id == pending.enemy_uid.0)
        .ok_or_else(|| PyRuntimeError::new_err("deciding enemy missing from creatures"))?;
    let ai = deciding_c
        .ai
        .as_ref()
        .ok_or_else(|| PyRuntimeError::new_err("deciding enemy has no MonsterAi"))?;

    let o = PyDict::new(py);
    o.set_item("kind", "enemy_decision")?;
    o.set_item("turn_owner", "enemy")?;
    o.set_item("enemy_idx", pending.enemy_idx)?;
    o.set_item(
        "enemy_kind",
        deciding_c
            .species
            .map_or_else(|| "Unknown".to_owned(), |s| format!("{s:?}")),
    )?;
    o.set_item("n_options", pending.candidates.len())?;

    // Additive v0.2.0: Deciding monster's own remaining Fair Cycle-Bag state (100% fair).
    let phases_opt = ai.cycle_bags();
    let (bag_size, bag_remaining_count, bag_cycle_index) = match pending.candidates.first().map(|c| c.source) {
        Some(sts2_core::monster_ai::EnemyOptionSource::CycleBag {
            phase_idx,
            refilled,
            ..
        }) => {
            if let Some(phase) = phases_opt.and_then(|ps| ps.get(usize::from(phase_idx))) {
                let sz = phase.blocks.len();
                let rem = if refilled {
                    sz
                } else {
                    (pending.base_bag.remaining_mask.count_ones() as usize).min(sz)
                };
                let cyc = if refilled {
                    pending.base_bag.bags_started
                } else {
                    pending.base_bag.bags_started.saturating_sub(1)
                };
                (sz, rem, cyc)
            } else {
                (0usize, 0usize, 0u16)
            }
        }
        _ => (0usize, 0usize, 0u16),
    };
    o.set_item("bag_size", bag_size)?;
    o.set_item("bag_remaining_count", bag_remaining_count)?;
    o.set_item("bag_cycle_index", bag_cycle_index)?;

    // Legal candidate blocks / branches with full intent summaries
    let cands = PyList::empty(py);
    for (i, cand) in pending.candidates.iter().enumerate() {
        let cd = PyDict::new(py);
        cd.set_item("option_idx", i)?;
        match cand.source {
            sts2_core::monster_ai::EnemyOptionSource::CycleBag {
                phase_idx,
                block_idx,
                refilled,
            } => {
                cd.set_item("source", "cycle_bag")?;
                cd.set_item("phase_idx", phase_idx)?;
                cd.set_item("block_idx", block_idx)?;
                cd.set_item("refilled", refilled)?;
                let is_atomic = phases_opt
                    .and_then(|ps| ps.get(usize::from(phase_idx)))
                    .and_then(|ph| ph.blocks.get(usize::from(block_idx)))
                    .is_some_and(|blk| blk.len() > 1);
                cd.set_item("is_in_current_bag", true)?;
                cd.set_item("is_atomic_coupled", is_atomic)?;
            }
            sts2_core::monster_ai::EnemyOptionSource::RandomBranch { branch_idx, weight } => {
                cd.set_item("source", "random_branch")?;
                cd.set_item("block_idx", branch_idx)?;
                cd.set_item("weight", weight)?;
                cd.set_item("is_in_current_bag", false)?;
                cd.set_item("is_atomic_coupled", false)?;
            }
        }
        cd.set_item("move_id", cand.move_id)?;
        let intents = PyList::empty(py);
        if let Some(sts2_core::monster_ai::MonsterState::Move(m)) = ai.states.get(cand.move_id) {
            for &intent in &m.intents {
                intents.append(intent_summary_dict(py, intent)?)?;
            }
        }
        cd.set_item("intents", intents)?;
        cands.append(cd)?;
    }
    o.set_item("candidates", cands)?;

    // Already-committed intents of earlier monsters 0..enemy_idx (for autoregressive coordination)
    let committed = PyList::empty(py);
    for (k, &uid) in cs.enemy_uids.iter().enumerate().take(pending.enemy_idx) {
        if let Some(c) = cs.creatures.iter().find(|c| c.id == uid.0) {
            let cd = PyDict::new(py);
            cd.set_item("enemy_idx", k)?;
            cd.set_item(
                "enemy_kind",
                c.species
                    .map_or_else(|| "Unknown".to_owned(), |s| format!("{s:?}")),
            )?;
            cd.set_item("is_dead", c.current_hp <= 0)?;
            let move_id = c
                .ai
                .as_ref()
                .and_then(|a| a.current_move_opt())
                .map(|m| m.id);
            cd.set_item("move_id", move_id)?;
            let intents = PyList::empty(py);
            if let Some(m) = c.ai.as_ref().and_then(|a| a.current_move_opt()) {
                for &intent in &m.intents {
                    intents.append(intent_summary_dict(py, intent)?)?;
                }
            } else if let Some(intent) = c.intent {
                intents.append(intent_summary_dict(py, intent)?)?;
            }
            cd.set_item("intents", intents)?;
            committed.append(cd)?;
        }
    }
    o.set_item("committed_intents", committed)?;

    // Compact public combat state (Zero-Cheat: NO draw_pile / unplayed hand!)
    o.set_item("combat", public_combat_dict(py, rm, cs, None)?)?;

    // Current FairIntelMemory snapshot (Strictly 0 Cheat)
    let fi = cs.fair_intel().unwrap_or(&rm.run_state.fair_intel);
    o.set_item("fair_intel", fair_intel_dict(py, fi)?)?;
    Ok(o)
}

fn public_combat_dict<'py>(
    py: Python<'py>,
    rm: &sts2_core::run_manager::RunManager,
    cs: &sts2_core::CombatState,
    energy_override: Option<i32>,
) -> PyResult<Bound<'py, PyDict>> {
    let combat_d = PyDict::new(py);
    combat_d.set_item("turn", cs.round)?;
    combat_d.set_item("floor", rm.run_state.total_floor)?;
    combat_d.set_item("act", rm.run_state.act_index)?;
    combat_d.set_item("character", format!("{:?}", rm.character_id))?;

    let player_d = PyDict::new(py);
    player_d.set_item("hp", cs.player.current_hp)?;
    player_d.set_item("max_hp", cs.player.max_hp)?;
    player_d.set_item("block", cs.player.block)?;
    player_d.set_item("energy", energy_override.unwrap_or(cs.player.energy))?;
    let p_powers = PyList::empty(py);
    for pu in &cs.player.powers {
        if let Some(p) = cs.powers.iter().find(|p| p.id == pu.0) {
            p_powers.append((format!("{:?}", p.kind), p.amount))?;
        }
    }
    player_d.set_item("powers", p_powers)?;
    let p_potions = PyList::empty(py);
    for &pk in &cs.player.potions {
        p_potions.append(format!("{pk:?}"))?;
    }
    player_d.set_item("potions", p_potions)?;

    // Additive v0.2.0: Public Status/Curse Deck Pollution (100% 0-cheat: strictly
    // discard_pile + exhaust_pile + publicly observed monster status additions;
    // NEVER inspects draw_pile or unplayed hand!).
    let mut discard_status_count: u32 = 0;
    let mut discard_curse_count: u32 = 0;
    for &uid in &cs.player.discard {
        if let Some(c) = cs.cards.get(uid.0.get() as usize - 1) {
            match c.card_type {
                sts2_core::cards::CardType::Status => discard_status_count += 1,
                sts2_core::cards::CardType::Curse => discard_curse_count += 1,
                _ => {}
            }
        }
    }
    let mut exhaust_status_count: u32 = 0;
    let mut exhaust_curse_count: u32 = 0;
    for &uid in &cs.player.exhaust {
        if let Some(c) = cs.cards.get(uid.0.get() as usize - 1) {
            match c.card_type {
                sts2_core::cards::CardType::Status => exhaust_status_count += 1,
                sts2_core::cards::CardType::Curse => exhaust_curse_count += 1,
                _ => {}
            }
        }
    }
    player_d.set_item("discard_status_count", discard_status_count)?;
    player_d.set_item("discard_curse_count", discard_curse_count)?;
    player_d.set_item("exhaust_status_count", exhaust_status_count)?;
    player_d.set_item("exhaust_curse_count", exhaust_curse_count)?;
    player_d.set_item(
        "status_cards_added_this_combat",
        cs.status_cards_added_this_combat(),
    )?;

    combat_d.set_item("player", player_d)?;

    let enemies_list = PyList::empty(py);
    for (k, &uid) in cs.enemy_uids.iter().enumerate() {
        if let Some(c) = cs.creatures.iter().find(|c| c.id == uid.0) {
            let ed = PyDict::new(py);
            ed.set_item("idx", k)?;
            ed.set_item(
                "kind",
                c.species
                    .map_or_else(|| "Unknown".to_owned(), |s| format!("{s:?}")),
            )?;
            ed.set_item("hp", c.current_hp)?;
            ed.set_item("max_hp", c.max_hp)?;
            ed.set_item("block", c.block)?;
            ed.set_item("is_dead", c.current_hp <= 0)?;
            let ep = PyList::empty(py);
            for pu in &c.powers {
                if let Some(p) = cs.powers.iter().find(|p| p.id == pu.0) {
                    ep.append((format!("{:?}", p.kind), p.amount))?;
                }
            }
            ed.set_item("powers", ep)?;
            if let Some(intent) = c.intent {
                ed.set_item("intent", intent_summary_dict(py, intent)?)?;
            } else {
                ed.set_item("intent", py.None())?;
            }
            enemies_list.append(ed)?;
        }
    }
    combat_d.set_item("enemies", enemies_list)?;
    Ok(combat_d)
}

/// Build a Value-Head bootstrap observation dict when 1-ply lookahead finishes a round
/// and the next enemy turn is deterministic (no open >=2-option pause).
fn bootstrap_enemy_obs_dict_from_rm<'py>(
    py: Python<'py>,
    rm: &sts2_core::run_manager::RunManager,
) -> PyResult<Bound<'py, PyDict>> {
    let cs = rm
        .combat
        .as_ref()
        .ok_or_else(|| PyRuntimeError::new_err("bootstrap obs without active combat"))?;

    // Pick the first alive enemy as the acting-slot anchor (fallback to 0).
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

    let o = PyDict::new(py);
    o.set_item("kind", "enemy_decision")?;
    o.set_item("turn_owner", "enemy")?;
    o.set_item("enemy_idx", acting_idx)?;
    o.set_item(
        "enemy_kind",
        acting_creature
            .and_then(|c| c.species)
            .map_or_else(|| "Unknown".to_owned(), |s| format!("{s:?}")),
    )?;
    o.set_item("n_options", 1usize)?;

    // Additive v0.2.0: Acting monster's own Fair Cycle-Bag state for Value Head bootstrap.
    let (boot_bag_size, boot_bag_rem, boot_bag_cyc, boot_in_bag, boot_atomic) =
        if let Some(ai) = acting_creature.and_then(|c| c.ai.as_ref()) {
            let rt = ai.bag_runtime();
            if let (Some(phases), Some(pi)) = (ai.cycle_bags(), rt.phase_idx) {
                if let Some(phase) = phases.get(usize::from(pi)) {
                    let sz = phase.blocks.len();
                    let rem = (rt.remaining_mask.count_ones() as usize).min(sz);
                    let cyc = rt.bags_started.saturating_sub(1);
                    let is_atomic = rt.active_block.is_some();
                    (sz, rem, cyc, true, is_atomic)
                } else {
                    (0usize, 0usize, 0u16, false, false)
                }
            } else {
                (0usize, 0usize, 0u16, false, false)
            }
        } else {
            (0usize, 0usize, 0u16, false, false)
        };
    o.set_item("bag_size", boot_bag_size)?;
    o.set_item("bag_remaining_count", boot_bag_rem)?;
    o.set_item("bag_cycle_index", boot_bag_cyc)?;

    // Single deterministic option placeholder (Value Head only reads global + arena tokens).
    let cands = PyList::empty(py);
    let cd = PyDict::new(py);
    cd.set_item("option_idx", 0usize)?;
    cd.set_item("source", "cycle_bag")?;
    cd.set_item("phase_idx", 0usize)?;
    cd.set_item("block_idx", 0usize)?;
    cd.set_item("refilled", false)?;
    cd.set_item("is_in_current_bag", boot_in_bag)?;
    cd.set_item("is_atomic_coupled", boot_atomic)?;
    let move_id = acting_creature
        .and_then(|c| c.ai.as_ref())
        .and_then(|a| a.current_move_opt())
        .map_or("DETERMINISTIC", |m| m.id);
    cd.set_item("move_id", move_id)?;
    let intents = PyList::empty(py);
    if let Some(c) = acting_creature {
        if let Some(m) = c.ai.as_ref().and_then(|a| a.current_move_opt()) {
            for &intent in &m.intents {
                intents.append(intent_summary_dict(py, intent)?)?;
            }
        } else if let Some(intent) = c.intent {
            intents.append(intent_summary_dict(py, intent)?)?;
        }
    }
    cd.set_item("intents", intents)?;
    cands.append(cd)?;
    o.set_item("candidates", cands)?;
    o.set_item("committed_intents", PyList::empty(py))?;
    // Match the TurnEnd observation convention (leftover energy = 0 before player turn).
    o.set_item("combat", public_combat_dict(py, rm, cs, Some(0))?)?;
    let fi = cs.fair_intel().unwrap_or(&rm.run_state.fair_intel);
    o.set_item("fair_intel", fair_intel_dict(py, fi)?)?;
    Ok(o)
}

const MAX_LOOKAHEAD_PLAYER_STEPS: usize = 40;

/// One strictly zero-cheat 1-ply belief lookahead branch (`(candidate_idx, det_idx)`).
#[pyclass(name = "LookaheadBranch", module = "sts2_rs_em", unsendable)]
#[derive(Debug)]
pub struct PyLookaheadBranch {
    env: TrainEnv,
    cache: TokCache,
    encode: bool,
    priv_: bool,
    rare: Option<Arc<RareMap>>,
    candidate_idx: usize,
    det_idx: usize,
    hp_before: i32,
    player_max_hp: i32,
    potions_before: u16,
    initial_n_combats: usize,
    root_round: u16,
    root_is_combat_start: bool,
    active_player_round: u16,
    player_steps: usize,
    done: bool,
}

impl PyLookaheadBranch {
    fn is_combat_finished(&self) -> bool {
        let rm = self.env.rm();
        self.env.done()
            || rm.is_over()
            || rm.phase() != sts2_core::run_manager::Phase::Combat
            || rm.run_state.combat_telemetry.len() > self.initial_n_combats
            || rm.combat.as_ref().is_none_or(|c| c.is_over)
    }

    fn finalize_dict<'py>(
        &mut self,
        py: Python<'py>,
        combat_done: bool,
        bootstrap_kind: &str,
    ) -> PyResult<Bound<'py, PyDict>> {
        self.done = true;
        let rm = self.env.rm();
        let (hp_after, potions_after, player_died) = if combat_done {
            if let Some(t) = rm.run_state.combat_telemetry.get(self.initial_n_combats) {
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
                (hp, self.potions_before, died)
            }
        } else {
            let cs = rm
                .combat
                .as_ref()
                .ok_or_else(|| PyRuntimeError::new_err("non-terminal branch missing combat"))?;
            (cs.player.current_hp, cs.potions_used_this_combat(), false)
        };

        let hp_delta = f64::from(self.hp_before - hp_after) / f64::from(self.player_max_hp.max(1));
        let pot_delta = i32::from(potions_after) - i32::from(self.potions_before);
        let death_bonus = if player_died { 2.0 } else { 0.0 };
        let round_reward = hp_delta + 0.15 * f64::from(pot_delta) + death_bonus;

        let o = PyDict::new(py);
        o.set_item("status", "done")?;
        o.set_item("candidate_idx", self.candidate_idx)?;
        o.set_item("det_idx", self.det_idx)?;
        o.set_item("combat_done", combat_done)?;
        o.set_item("player_died", player_died)?;
        o.set_item("round_reward", round_reward)?;
        o.set_item("hp_before", self.hp_before)?;
        o.set_item("hp_after", hp_after)?;
        o.set_item("potions_delta", pot_delta)?;
        o.set_item("bootstrap_kind", bootstrap_kind)?;
        o.set_item("next_effective_turn", self.active_player_round.saturating_add(1))?;
        o.set_item("next_potions_used", potions_after)?;
        if combat_done {
            o.set_item("next_enemy_obs", py.None())?;
        } else if bootstrap_kind == "open_enemy_decision" {
            o.set_item("next_enemy_obs", enemy_decision_dict_from_rm(py, rm)?)?;
        } else {
            o.set_item("next_enemy_obs", bootstrap_enemy_obs_dict_from_rm(py, rm)?)?;
        }
        Ok(o)
    }

    fn handle_step<'py>(
        &mut self,
        py: Python<'py>,
        step_res: Result<TrainStep, StepError>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let step = match step_res {
            Ok(s) => s,
            Err(StepError::Usage(m)) => return Err(PyIndexError::new_err(m)),
            Err(StepError::Raise { etype, msg }) => {
                return Err(E2eEnvRaise::new_err((etype, msg)))
            }
        };

        if self.is_combat_finished() {
            return self.finalize_dict(py, true, "terminal");
        }

        match step {
            TrainStep::Terminal(_) => self.finalize_dict(py, true, "terminal"),
            TrainStep::LookaheadRoundEnd => {
                if self.is_combat_finished() {
                    self.finalize_dict(py, true, "terminal")
                } else {
                    self.finalize_dict(py, false, "deterministic_next_round")
                }
            }
            TrainStep::EnemyDecision => {
                let rm = self.env.rm();
                let cs = rm
                    .combat
                    .as_ref()
                    .ok_or_else(|| PyRuntimeError::new_err("EnemyDecision without combat"))?;
                let pending = cs
                    .pending_enemy_decision()
                    .ok_or_else(|| PyRuntimeError::new_err("EnemyDecision without pending"))?;
                let is_same_turn = if self.root_is_combat_start {
                    matches!(pending.stage, sts2_core::EnemyRollStage::CombatStart { .. })
                } else {
                    cs.round == self.root_round
                };
                if is_same_turn {
                    let o = PyDict::new(py);
                    o.set_item("status", "enemy_same_turn")?;
                    o.set_item("candidate_idx", self.candidate_idx)?;
                    o.set_item("det_idx", self.det_idx)?;
                    o.set_item("enemy_obs", enemy_decision_dict_from_rm(py, rm)?)?;
                    o.set_item(
                        "effective_turn",
                        if self.root_is_combat_start {
                            1u16
                        } else {
                            self.root_round.saturating_add(1)
                        },
                    )?;
                    o.set_item("is_initial_roll", self.root_is_combat_start)?;
                    o.set_item("potions_used", cs.potions_used_this_combat())?;
                    Ok(o)
                } else {
                    self.finalize_dict(py, false, "open_enemy_decision")
                }
            }
            TrainStep::Decision { .. } => {
                if self.player_steps >= MAX_LOOKAHEAD_PLAYER_STEPS {
                    return self.finalize_dict(py, false, "step_cap");
                }
                let d = self
                    .env
                    .decision()
                    .ok_or_else(|| PyRuntimeError::new_err("missing pending player decision"))?;
                let o = PyDict::new(py);
                o.set_item("status", "player")?;
                o.set_item("candidate_idx", self.candidate_idx)?;
                o.set_item("det_idx", self.det_idx)?;
                o.set_item("n_classes", d.n_classes())?;
                if self.encode {
                    let (rm, cache, rare, priv_) = (
                        self.env.rm(),
                        &mut self.cache,
                        self.rare.as_deref(),
                        self.priv_,
                    );
                    let r = catch_unwind(AssertUnwindSafe(|| {
                        tokens::encode_with(d, rm, cache, rare, priv_, true)
                    }))
                    .unwrap_or_else(|p| Err(format!("PanicException: {}", panic_msg(&*p))));
                    match r {
                        Ok(tok) => o.set_item("tok", crate::e2e::tokrow_dict(py, &tok)?)?,
                        Err(_) => return self.finalize_dict(py, false, "tok_error"),
                    }
                }
                Ok(o)
            }
        }
    }

    fn run_guarded<'py>(
        &mut self,
        py: Python<'py>,
        f: impl FnOnce(&mut TrainEnv) -> Result<TrainStep, StepError>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let env = &mut self.env;
        let r = match catch_unwind(AssertUnwindSafe(|| f(env))) {
            Ok(r) => r,
            Err(p) => Ok(self.env.fail("PanicException", panic_msg(&*p))),
        };
        self.handle_step(py, r)
    }
}

#[pymethods]
impl PyLookaheadBranch {
    #[getter]
    fn candidate_idx(&self) -> usize {
        self.candidate_idx
    }

    #[getter]
    fn det_idx(&self) -> usize {
        self.det_idx
    }

    #[getter]
    fn done(&self) -> bool {
        self.done
    }

    /// Step a subsequent monster's open decision on the SAME turn (`status == "enemy_same_turn"`).
    fn step_enemy<'py>(&mut self, py: Python<'py>, choice: usize) -> PyResult<Bound<'py, PyDict>> {
        if self.done {
            return Err(PyRuntimeError::new_err("LookaheadBranch is already done"));
        }
        self.run_guarded(py, |e| e.step_enemy(choice))
    }

    /// Step a player decision inside this 1-ply rollout (`status == "player"`).
    fn step_player<'py>(&mut self, py: Python<'py>, choice: usize) -> PyResult<Bound<'py, PyDict>> {
        if self.done {
            return Err(PyRuntimeError::new_err("LookaheadBranch is already done"));
        }
        self.player_steps += 1;
        self.run_guarded(py, |e| e.step(choice))
    }

    /// Inspect reconstructed belief `(draw_pile_cards, hand_cards)` for zero-cheat auditing.
    fn inspect_belief_cards(&self) -> (Vec<String>, Vec<String>) {
        let Some(cs) = self.env.rm().combat.as_ref() else {
            return (Vec::new(), Vec::new());
        };
        let draw: Vec<String> = cs
            .player
            .draw
            .iter()
            .filter_map(|u| cs.cards.get(u.0.get() as usize - 1))
            .map(|c| format!("{:?}", c.card_id))
            .collect();
        let hand: Vec<String> = cs
            .player
            .hand
            .iter()
            .filter_map(|u| cs.cards.get(u.0.get() as usize - 1))
            .map(|c| format!("{:?}", c.card_id))
            .collect();
        (draw, hand)
    }
}

impl PyE2eTrainEnv {
    /// The pending row as the host reads it. The fields `RsDecision` never
    /// reads (members, classes, kinds, act, floor, phase, surface) cost a
    /// nested copy and Python lists per row; they are emitted only with
    /// `detail` (the lockstep check).
    fn decision_dict<'py>(
        &mut self,
        py: Python<'py>,
        reward: f64,
        bootstrap: bool,
    ) -> PyResult<Bound<'py, PyDict>> {
        let d = self
            .env
            .decision()
            .ok_or_else(|| PyRuntimeError::new_err("a stored row without a pending decision"))?;
        let o = PyDict::new(py);
        o.set_item("kind", "decision")?;
        o.set_item("turn_owner", "player")?;
        o.set_item("row", d.row)?;
        o.set_item("is_combat", d.is_combat())?;
        o.set_item("dtype", d.dtype)?;
        o.set_item("n_classes", d.n_classes())?;
        o.set_item("reward", reward)?;
        o.set_item("bootstrap", bootstrap)?;
        match &d.combat {
            Some(c) => o.set_item("unit", ("fight", c.fight))?,
            None => o.set_item("unit", ("act", d.act))?,
        }
        if self.detail {
            o.set_item("act", d.act)?;
            o.set_item("floor", d.floor)?;
            if let Some(c) = &d.combat {
                o.set_item("turn", c.turn)?;
            }
            o.set_item("members", &d.members)?;
            o.set_item("classes", &d.classes)?;
            o.set_item("kinds", &d.kinds)?;
            o.set_item("dtype_name", ct::dtype_name(d.dtype))?;
            if let Some(oo) = &d.ooc {
                o.set_item("phase", oo.phase)?;
                o.set_item("surface", oo.surface)?;
            }
        }
        if self.encode {
            // A tokenizer panic is a tokenizer error (`tok_error`, which the
            // worker meets as the row's `tok` raising), not an escaped
            // `PanicException`: the step's F9 states and captures are
            // already drained by then, and the segment ends as the Python
            // env ends it on a tokenizer assert.
            let (rm, cache, rare, priv_) = (
                self.env.rm(),
                &mut self.cache,
                self.rare.as_deref(),
                self.priv_,
            );
            let r = catch_unwind(AssertUnwindSafe(|| {
                tokens::encode_with(d, rm, cache, rare, priv_, true)
            }))
            .unwrap_or_else(|p| Err(format!("PanicException: {}", panic_msg(&*p))));
            match r {
                Ok(r) => o.set_item("tok", crate::e2e::tokrow_dict(py, &r)?)?,
                Err(e) => o.set_item("tok_error", e)?,
            }
        }
        Ok(o)
    }

    fn enemy_decision_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        enemy_decision_dict_from_rm(py, self.env.rm())
    }

    fn out<'py>(&mut self, py: Python<'py>, s: TrainStep) -> PyResult<Bound<'py, PyDict>> {
        match s {
            TrainStep::Decision { reward, bootstrap } => self.decision_dict(py, reward, bootstrap),
            TrainStep::EnemyDecision => self.enemy_decision_dict(py),
            TrainStep::LookaheadRoundEnd => Err(PyRuntimeError::new_err(
                "LookaheadRoundEnd encountered on main E2eTrainEnv",
            )),
            TrainStep::Terminal(t) => terminal_dict(py, &t),
        }
    }

    /// Run `f` on the env, then the row or terminal as a dict. A panic once
    /// the segment has started ends it as `error/PanicException`; one
    /// before (inside `reset`'s first advance) raises, as `run.reset()`
    /// does outside `_drive`'s handler.
    fn guarded<'py>(
        &mut self,
        py: Python<'py>,
        f: impl FnOnce(&mut TrainEnv) -> Result<TrainStep, StepError>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let env = &mut self.env;
        let r = match catch_unwind(AssertUnwindSafe(|| f(env))) {
            Ok(r) => r,
            Err(p) if self.env.started() => Ok(self.env.fail("PanicException", panic_msg(&*p))),
            Err(p) => Err(StepError::Raise {
                etype: "PanicException",
                msg: panic_msg(&*p),
            }),
        };
        match r {
            Ok(s) => self.out(py, s),
            Err(StepError::Usage(m)) => Err(PyIndexError::new_err(m)),
            Err(StepError::Raise { etype, msg }) => Err(E2eEnvRaise::new_err((etype, msg))),
        }
    }
}

#[pymethods]
impl PyE2eTrainEnv {
    /// A segment over a copy of `rm`. `seed` is the run's seed; the F9
    /// sampler is `random.Random(f9_seed)` drawn once per applied action at
    /// `f9_rate`; `first_ooc` ends the segment at its first OOC row;
    /// `capture` queues a practice capture at every Move into an elite or
    /// boss node; `encode` tokenizes every row, with `priv_` its PRIV
    /// tokens and `rare` the combat teacher's map
    /// (`tokens.encode(d, rare=rare, priv=priv_)`). `caps` overrides
    /// `EnvConfig`'s caps (`{"run_steps", "fight_turns", "fight_decisions",
    /// "run_decisions"}`, each optional); `game_version` is the build every
    /// fight must simulate (`factory.check_fight`); `f9_queue_max` bounds the
    /// F9 states held between two drains (the rest count `f9/dropped`);
    /// `detail` adds the row fields only a check reads (`members`,
    /// `classes`, `kinds`, `act`, `floor`, `turn`, `phase`, `surface`).
    ///
    /// Raises:
    ///     ValueError: an unknown cap key or build.
    #[new]
    #[pyo3(signature = (rm, seed, *, first_ooc = false, capture = false, f9_seed = 0, f9_rate = 0.0, encode = true, priv_ = false, rare = None, caps = None, game_version = None, f9_queue_max = sts2_e2e::train::F9_QUEUE_MAX, detail = false, chars = false))]
    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    fn new(
        rm: &PyRunManager,
        seed: i64,
        first_ooc: bool,
        capture: bool,
        f9_seed: u64,
        f9_rate: f64,
        encode: bool,
        priv_: bool,
        rare: Option<&PyE2eRareMap>,
        caps: Option<std::collections::HashMap<String, i64>>,
        game_version: Option<&str>,
        f9_queue_max: usize,
        detail: bool,
        chars: bool,
    ) -> PyResult<Self> {
        let mut c = Caps::default();
        for (k, v) in caps.unwrap_or_default() {
            let bad = || PyValueError::new_err(format!("E2eTrainEnv: cap {k} = {v} out of range"));
            match k.as_str() {
                "run_steps" => c.run_steps = u64::try_from(v).map_err(|_| bad())?,
                "fight_turns" => c.fight_turns = v,
                "fight_decisions" => c.fight_decisions = usize::try_from(v).map_err(|_| bad())?,
                "run_decisions" => c.run_decisions = usize::try_from(v).map_err(|_| bad())?,
                _ => {
                    return Err(PyValueError::new_err(format!(
                        "E2eTrainEnv: unknown cap {k:?}"
                    )))
                }
            }
        }
        let game_version = game_version
            .map(|g| {
                g.parse()
                    .map_err(|e| PyValueError::new_err(format!("E2eTrainEnv: {e}")))
            })
            .transpose()?;
        Ok(Self {
            env: TrainEnv::new(
                rm.inner.clone(),
                seed,
                SegmentSpec {
                    first_ooc,
                    capture,
                    f9_seed,
                    f9_rate,
                    caps: c,
                    f9_queue_max,
                    game_version,
                },
            ),
            cache: {
                // `factory.fill_chars()`: Ironclad rows carry the "chars" event.
                let mut cache = TokCache::new();
                cache.set_chars(chars);
                cache
            },
            encode,
            priv_,
            detail,
            rare: rare.map(|r| Arc::clone(&r.map)),
        })
    }

    /// Advance to the first stored row.
    ///
    /// Raises:
    ///     E2eEnvRaise: the advance to the first output failed, or a fight
    ///         simulates another build (the Python env raises both).
    fn reset<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.guarded(py, TrainEnv::reset)
    }

    /// Apply merged class `choice` of the pending row.
    ///
    /// Raises:
    ///     IndexError: no pending row, a bootstrap row, `choice` out of range.
    ///     E2eEnvRaise: a fight simulates another build.
    fn step<'py>(&mut self, py: Python<'py>, choice: usize) -> PyResult<Bound<'py, PyDict>> {
        self.guarded(py, |e| e.step(choice))
    }

    /// Apply member `ai` of the pending row.
    ///
    /// Raises:
    ///     IndexError, E2eEnvRaise: as `step`.
    fn step_action<'py>(&mut self, py: Python<'py>, ai: usize) -> PyResult<Bound<'py, PyDict>> {
        self.guarded(py, |e| e.step_action(ai))
    }

    /// Apply enemy policy `choice` (`0..n_options`) when paused at `turn_owner == "enemy"`.
    fn step_enemy<'py>(&mut self, py: Python<'py>, choice: usize) -> PyResult<Bound<'py, PyDict>> {
        self.guarded(py, |e| e.step_enemy(choice))
    }

    /// Per-combat telemetry accumulated across the run so far.
    fn combat_telemetry<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        combat_telemetry_list(py, &self.env.rm().run_state.combat_telemetry)
    }

    /// Current `FairIntelMemory` snapshot (Option 1 — Strictly 0 Cheat).
    fn fair_intel<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let rm = self.env.rm();
        let fi = rm
            .combat
            .as_ref()
            .and_then(|c| c.fair_intel())
            .unwrap_or(&rm.run_state.fair_intel);
        fair_intel_dict(py, fi)
    }

    /// Total observed player card plays in `FairIntelMemory` (strictly 0-cheat).
    #[getter]
    fn fair_intel_total_seen_cards(&self) -> u32 {
        let rm = self.env.rm();
        let fi = rm
            .combat
            .as_ref()
            .and_then(|c| c.fair_intel())
            .unwrap_or(&rm.run_state.fair_intel);
        fi.total_card_plays
    }

    /// Number of unique `(card_id, upgraded)` entries observed in `FairIntelMemory`.
    #[getter]
    fn fair_intel_unique_seen_cards(&self) -> usize {
        let rm = self.env.rm();
        let fi = rm
            .combat
            .as_ref()
            .and_then(|c| c.fair_intel())
            .unwrap_or(&rm.run_state.fair_intel);
        fi.unique_cards_seen()
    }

    /// Spawn `M * K` strictly 0-cheat FairIntel belief lookahead branches for the current
    /// paused `turn_owner == "enemy"` decision (Common Random Numbers across all `M` legal
    /// options for each `det_seed` in `det_seeds`), immediately committing each `cand_idx`.
    /// Never mutates `self`.
    fn spawn_lookahead_branches<'py>(
        &self,
        py: Python<'py>,
        det_seeds: Vec<u64>,
    ) -> PyResult<Vec<(Py<PyLookaheadBranch>, Py<PyDict>)>> {
        let rm = self.env.rm();
        let cs = rm.combat.as_ref().ok_or_else(|| {
            PyValueError::new_err("spawn_lookahead_branches called outside combat")
        })?;
        let pending = cs.pending_enemy_decision().ok_or_else(|| {
            PyValueError::new_err("spawn_lookahead_branches requires a pending enemy decision")
        })?;
        let n_options = pending.candidates.len();
        let root_round = cs.round;
        let root_is_combat_start =
            matches!(pending.stage, sts2_core::EnemyRollStage::CombatStart { .. });
        let active_player_round = if root_is_combat_start {
            root_round
        } else {
            root_round.saturating_add(1)
        };
        let hp_before = cs.player.current_hp;
        let player_max_hp = cs.player.max_hp.max(1);
        let potions_before = cs.potions_used_this_combat();
        let initial_n_combats = rm.run_state.combat_telemetry.len();

        let mut out: Vec<(Py<PyLookaheadBranch>, Py<PyDict>)> =
            Vec::with_capacity(n_options * det_seeds.len());

        for (det_idx, &det_seed) in det_seeds.iter().enumerate() {
            // Reconstruct the strictly 0-cheat FairIntel belief root ONCE per det_seed
            // so all M candidates share the exact same Common Random Numbers sample!
            let mut belief_root_rm = rm.clone();
            sts2_core::fair_intel::blindfold_fair_intel_run(&mut belief_root_rm, det_seed);

            for cand_idx in 0..n_options {
                let branch_rm = belief_root_rm.clone();
                let branch_env = self
                    .env
                    .clone_for_lookahead(branch_rm, active_player_round);
                let mut branch = PyLookaheadBranch {
                    env: branch_env,
                    cache: self.cache.clone(),
                    encode: self.encode,
                    priv_: self.priv_,
                    rare: self.rare.clone(),
                    candidate_idx: cand_idx,
                    det_idx,
                    hp_before,
                    player_max_hp,
                    potions_before,
                    initial_n_combats,
                    root_round,
                    root_is_combat_start,
                    active_player_round,
                    player_steps: 0,
                    done: false,
                };
                let step_dict = branch.run_guarded(py, |e| e.step_enemy(cand_idx))?;
                let py_branch = Py::new(py, branch)?;
                out.push((py_branch, step_dict.unbind()));
            }
        }
        Ok(out)
    }

    /// A copy of the live run.
    fn rm(&self) -> PyRunManager {
        PyRunManager::from_inner(self.env.rm().clone())
    }

    /// Test-only zero-cheat invariance helper: clones the live `RunManager`, mutates ONLY the
    /// unseen `draw_pile` by injecting `n_status` Status (`Wound`) and `n_curse` Curse (`Parasite`)
    /// cards and overwriting existing unseen `draw_pile` card types, then returns the resulting
    /// `enemy_decision` observation dict WITHOUT mutating `self`.
    fn debug_enemy_obs_with_mutated_draw_pile<'py>(
        &self,
        py: Python<'py>,
        n_status: usize,
        n_curse: usize,
    ) -> PyResult<Bound<'py, PyDict>> {
        let mut cloned_rm = self.env.rm().clone();
        let cs = cloned_rm.combat.as_mut().ok_or_else(|| {
            PyValueError::new_err("debug_enemy_obs_with_mutated_draw_pile called outside combat")
        })?;
        // Overwrite existing unseen draw_pile cards in-place (on the clone) to Status/Curse
        for (idx, &uid) in cs.player.draw.iter().enumerate() {
            if let Some(c) = cs.cards.get_mut(uid.0.get() as usize - 1) {
                if idx % 2 == 0 {
                    c.card_id = sts2_core::cards::CardId::Wound;
                    c.card_type = sts2_core::cards::CardType::Status;
                } else {
                    c.card_id = sts2_core::cards::CardId::Parasite;
                    c.card_type = sts2_core::cards::CardType::Curse;
                }
            }
        }
        // Also append additional unseen Status and Curse cards directly to `cs.player.draw`
        for _ in 0..n_status {
            let c = sts2_core::cards::Card {
                card_id: sts2_core::cards::CardId::Wound,
                cost: sts2_core::CardEnergyCost::new(-1),
                card_type: sts2_core::cards::CardType::Status,
                target_type: sts2_core::cards::TargetType::None,
                ..sts2_core::cards::Card::pod_defaults()
            };
            let _ = cs.add_card_to_draw_pile(c);
        }
        for _ in 0..n_curse {
            let c = sts2_core::cards::Card {
                card_id: sts2_core::cards::CardId::Parasite,
                cost: sts2_core::CardEnergyCost::new(-1),
                card_type: sts2_core::cards::CardType::Curse,
                target_type: sts2_core::cards::TargetType::None,
                ..sts2_core::cards::Card::pod_defaults()
            };
            let _ = cs.add_card_to_draw_pile(c);
        }
        enemy_decision_dict_from_rm(py, &cloned_rm)
    }

    /// The segment ended.
    #[getter]
    fn done(&self) -> bool {
        self.env.done()
    }

    /// Stored rows so far.
    #[getter]
    fn rows(&self) -> usize {
        self.env.rows()
    }

    /// The action log so far.
    #[getter]
    fn log_idx(&self) -> Vec<i64> {
        self.env.log_idx().to_vec()
    }

    /// The env's counters so far (without `forced/<type>`).
    fn counts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let c = PyDict::new(py);
        for (k, v) in self.env.counts() {
            c.set_item(k, v)?;
        }
        Ok(c)
    }

    /// The segment's end (None before it).
    fn terminal<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        self.env
            .terminal()
            .map(|t| terminal_dict(py, t))
            .transpose()
    }

    /// The captures since the last drain: `[{cell, snap, move, steps, rows,
    /// idx}]` (`snap` the run before the Move).
    fn drain_captures<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let out = PyList::empty(py);
        for c in self.env.drain_captures() {
            let o = PyDict::new(py);
            o.set_item("cell", c.cell)?;
            o.set_item("snap", PyRunManager::from_inner(c.snap))?;
            o.set_item("move", value_to_py(py, &c.action)?)?;
            o.set_item("steps", c.steps)?;
            o.set_item("rows", c.rows)?;
            o.set_item("idx", c.idx)?;
            out.append(o)?;
        }
        Ok(out)
    }

    /// The F9-sampled post-action runs since the last drain, in order.
    fn drain_f9(&mut self) -> Vec<PyRunManager> {
        self.env
            .drain_f9()
            .into_iter()
            .map(PyRunManager::from_inner)
            .collect()
    }

    /// Drop the tokenizer's per-run cache (a new run on the same env).
    fn begin_run(&mut self) {
        self.cache.begin_run();
    }

    fn __repr__(&self) -> String {
        format!(
            "E2eTrainEnv(seed={}, rows={}, done={})",
            self.env.seed(),
            self.env.rows(),
            self.env.done()
        )
    }
}

fn pascal_to_upper_snake(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 6);
    let chars: Vec<char> = s.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if i > 0 && ch.is_ascii_uppercase() {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if prev.is_ascii_lowercase() || prev.is_ascii_digit() || (prev.is_ascii_uppercase() && next_is_lower) {
                out.push('_');
            }
        }
        out.push(ch.to_ascii_uppercase());
    }
    out
}

/// Export exact `UPPER_SNAKE -> Rust Debug` ID tables compiled directly from `sts2_core`
/// (v0.111.0 / v0.111.1) so `python/enemiesmind_server/id_normalizer.py` has zero guessing.
#[pyfunction]
pub fn em_id_tables<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
    use sts2_core::cards::CardId;
    use sts2_core::potions::CharacterId;
    use sts2_core::powers::PowerKind;
    use sts2_core::{GameVersion, MonsterKind, RelicId};

    let version = GameVersion::V0_111_0;
    let out = PyDict::new(py);

    let chars_d = PyDict::new(py);
    for ch in [
        CharacterId::Ironclad,
        CharacterId::Silent,
        CharacterId::Defect,
        CharacterId::Regent,
        CharacterId::Necrobinder,
    ] {
        let dbg = format!("{ch:?}");
        chars_d.set_item(pascal_to_upper_snake(&dbg), dbg)?;
    }
    out.set_item("characters", chars_d)?;

    let monsters_d = PyDict::new(py);
    for &mk in MonsterKind::ALL_KNOWN {
        let dbg = format!("{mk:?}");
        monsters_d.set_item(pascal_to_upper_snake(&dbg), dbg)?;
    }
    out.set_item("monsters", monsters_d)?;

    let powers_d = PyDict::new(py);
    for pk in PowerKind::all_for(version) {
        let dbg = format!("{pk:?}");
        powers_d.set_item(pk.python_name(), &dbg)?;
        powers_d.set_item(pascal_to_upper_snake(&dbg), dbg)?;
    }
    out.set_item("powers", powers_d)?;

    let cards_d = PyDict::new(py);
    for cid in CardId::all_for(version) {
        let dbg = format!("{cid:?}");
        cards_d.set_item(cid.to_python_name(), dbg)?;
    }
    out.set_item("cards", cards_d)?;

    let relics_d = PyDict::new(py);
    for rid in RelicId::all_for(version) {
        let dbg = format!("{rid:?}");
        relics_d.set_item(rid.to_python_name(), dbg)?;
    }
    out.set_item("relics", relics_d)?;

    Ok(out)
}

fn parse_fair_intel_dict(
    d: &Bound<'_, PyDict>,
    version: sts2_core::GameVersion,
) -> PyResult<sts2_core::FairIntelMemory> {
    let mut fi = sts2_core::FairIntelMemory::new();

    if let Some(seen_cards_obj) = d.get_item("seen_cards")? {
        for item in seen_cards_obj.try_iter()? {
            let item = item?;
            let (raw_id, upgraded, count): (String, bool, u32) =
                if let Ok(entry) = item.downcast::<PyDict>() {
                    let id: String = entry
                        .get_item("id")?
                        .ok_or_else(|| PyValueError::new_err("fair_intel seen_cards dict missing 'id'"))?
                        .extract()?;
                    let upg: bool = entry
                        .get_item("upgraded")?
                        .map_or(Ok(false), |v| v.extract())?;
                    let cnt: u32 = entry
                        .get_item("count")?
                        .map_or(Ok(1), |v| v.extract())?;
                    (id, upg, cnt)
                } else {
                    item.extract::<(String, bool, u32)>()?
                };
            if count == 0 {
                continue;
            }
            if let Some(cid) = sts2_wire::graft::resolve_card_id(&raw_id, version) {
                let slot = fi.seen_cards.entry((cid, upgraded)).or_insert(0);
                *slot = slot.saturating_add(count);
                fi.total_card_plays = fi.total_card_plays.saturating_add(count);
            }
        }
    }

    if let Some(seen_relics_obj) = d.get_item("seen_relics")? {
        for item in seen_relics_obj.try_iter()? {
            let item = item?;
            let (raw_id, count): (String, u32) = if let Ok(entry) = item.downcast::<PyDict>() {
                let id: String = entry
                    .get_item("id")?
                    .ok_or_else(|| PyValueError::new_err("fair_intel seen_relics dict missing 'id'"))?
                    .extract()?;
                let cnt: u32 = entry
                    .get_item("count")?
                    .map_or(Ok(1), |v| v.extract())?;
                (id, cnt)
            } else {
                item.extract::<(String, u32)>()?
            };
            if count == 0 {
                continue;
            }
            if let Some(rid) = sts2_wire::graft::resolve_relic_id(&raw_id, version) {
                let slot = fi.seen_relics.entry(rid).or_insert(0);
                *slot = slot.saturating_add(count);
                fi.total_relic_triggers = fi.total_relic_triggers.saturating_add(count);
            }
        }
    }

    if let Some(v) = d.get_item("total_card_plays")? {
        if let Ok(n) = v.extract::<u32>() {
            fi.total_card_plays = fi.total_card_plays.max(n);
        }
    }
    if let Some(v) = d.get_item("total_relic_triggers")? {
        if let Ok(n) = v.extract::<u32>() {
            fi.total_relic_triggers = fi.total_relic_triggers.max(n);
        }
    }
    Ok(fi)
}

fn build_live_belief_branch(
    belief_cs: &sts2_core::CombatState,
    template_rm: &sts2_core::run_manager::RunManager,
    belief_deck: &[sts2_core::cards::Card],
    belief_relics: &[sts2_core::RelicId],
    room_type: sts2_core::runstate::RoomType,
    deciding_enemy_idx: usize,
    move_id: &str,
    cand_idx: usize,
    det_idx: usize,
    det_seed: u64,
    hp_before: i32,
    player_max_hp: i32,
    potions_before: u16,
    is_initial_roll: bool,
    chars: bool,
) -> Result<PyLookaheadBranch, String> {
    let mut branch_cs = belief_cs.clone();
    let deciding_uid = *branch_cs
        .enemy_uids
        .get(deciding_enemy_idx)
        .ok_or_else(|| format!("deciding_enemy_idx {deciding_enemy_idx} out of range"))?;
    let creature_idx = branch_cs
        .creatures
        .iter()
        .position(|c| c.id == deciding_uid.0)
        .ok_or_else(|| format!("deciding enemy uid {:?} missing from creatures", deciding_uid))?;

    {
        let ai = branch_cs.creatures[creature_idx]
            .ai
            .as_mut()
            .ok_or_else(|| format!("deciding enemy {deciding_enemy_idx} has no MonsterAi"))?;
        ai.set_owner(deciding_uid);
        if !ai.force_current_state_by_name_relaxed(move_id) {
            let kind_dbg = branch_cs.creatures[creature_idx]
                .species
                .map_or_else(|| "Unknown".to_owned(), |s| format!("{s:?}"));
            return Err(format!(
                "unknown candidate move_id {move_id:?} for enemy {kind_dbg} (idx={deciding_enemy_idx})"
            ));
        }
    }
    branch_cs.creatures[creature_idx].intent =
        sts2_core::combat_loop::compute_creature_intent(&branch_cs, creature_idx);

    // Advance cleanly into the player's upcoming turn (energy refill + 5-card draw from belief draw pile).
    branch_cs.phase = sts2_core::CombatPhase::PlayerTurnStart;
    let _ = sts2_core::combat_loop::start_player_turn(&mut branch_cs);

    let active_player_round = branch_cs.round.max(1);
    let root_round = if is_initial_roll {
        active_player_round
    } else {
        active_player_round.saturating_sub(1)
    };

    let mut branch_rm = template_rm.clone();
    branch_rm.run_state.master_deck = belief_deck.to_vec();
    branch_rm.run_state.relics = belief_relics.to_vec();
    branch_rm.run_state.rng = branch_cs.run_rng.clone();
    branch_rm.debug_enter_combat(branch_cs, room_type);

    let branch_env =
        TrainEnv::new_for_live_lookahead(branch_rm, det_seed as i64, active_player_round);
    let mut cache = TokCache::new();
    cache.set_chars(chars);

    Ok(PyLookaheadBranch {
        env: branch_env,
        cache,
        encode: true,
        priv_: false,
        rare: None,
        candidate_idx: cand_idx,
        det_idx,
        hp_before,
        player_max_hp,
        potions_before,
        initial_n_combats: 0,
        root_round,
        root_is_combat_start: is_initial_roll,
        active_player_round,
        player_steps: 0,
        done: false,
    })
}

/// Spawn `len(candidate_move_ids) * len(det_seeds)` strictly zero-cheat 1-ply FairIntel
/// belief lookahead branches directly from a live combat `wire_dict` (built by
/// `combat_wire_from_bridge`) + `fair_intel_dict`.
///
/// Zero-Cheat Invariant:
/// - Never inspects real unseen `draw_pile` or `hand` card identities.
/// - Moves any incoming hand slots into `draw` and runs `blindfold_fair_intel_combat`
///   to overwrite every hidden slot strictly from `FairIntelMemory` + reseed RNG from
///   `det_seed` (Common Random Numbers across all candidates per `det_seed`).
/// - Forces `candidate_move_id` on `deciding_enemy_idx`, runs `start_player_turn`
///   (energy refill + 5-card draw from belief draw pile), and returns
///   `[(LookaheadBranch, step_dict), ...]` 100% compatible with Stage 2B/2C rollout loops.
#[pyfunction]
#[pyo3(signature = (
    wire_dict,
    fair_intel_dict,
    deciding_enemy_idx,
    candidate_move_ids,
    det_seeds,
    *,
    act = 1,
    floor = 1,
    room_type = "boss",
    is_initial_roll = false,
    chars = true
))]
#[allow(clippy::too_many_arguments)]
pub fn spawn_live_lookahead_branches<'py>(
    py: Python<'py>,
    wire_dict: &Bound<'py, PyDict>,
    fair_intel_dict: &Bound<'py, PyDict>,
    deciding_enemy_idx: usize,
    candidate_move_ids: Vec<String>,
    det_seeds: Vec<u64>,
    act: u8,
    floor: i32,
    room_type: &str,
    is_initial_roll: bool,
    chars: bool,
) -> PyResult<Vec<(Py<PyLookaheadBranch>, Py<PyDict>)>> {
    use std::collections::HashSet;
    use std::num::NonZeroU32;
    use sts2_core::cards::{Card, CardId};
    use sts2_core::monster_ai::EnemyAiMode;
    use sts2_core::potions::CharacterId;
    use sts2_core::runstate::RoomType;
    use sts2_core::{CardUid, RelicId, RelicKind};

    if candidate_move_ids.is_empty() {
        return Err(PyValueError::new_err(
            "spawn_live_lookahead_branches requires at least 1 candidate_move_id",
        ));
    }
    if det_seeds.is_empty() {
        return Err(PyValueError::new_err(
            "spawn_live_lookahead_branches requires at least 1 det_seed",
        ));
    }

    sts2_content::cards::dispatch::install_default_registry();
    sts2_content::relics::dispatch::ensure_installed();
    sts2_content::potions::dispatch::ensure_installed();

    let parsed = crate::state_dict::parse_state_dict(wire_dict)?;
    let mut base_cs = crate::state_dict::state_from_dict_impl(&parsed)?;

    if deciding_enemy_idx >= base_cs.enemy_uids.len() {
        return Err(PyValueError::new_err(format!(
            "deciding_enemy_idx {deciding_enemy_idx} out of range (n_enemies={})",
            base_cs.enemy_uids.len()
        )));
    }

    let fi = parse_fair_intel_dict(fair_intel_dict, base_cs.game_version)?;
    base_cs.em_mut().fair_intel = fi.clone();
    base_cs.enemy_ai_mode = EnemyAiMode::FairCycleBagExternal;

    // Move any incoming placeholder hand cards into draw so `start_player_turn` draws a fresh
    // 5-card belief hand strictly from FairIntelMemory (zero-cheat: identities are overwritten
    // unconditionally by `blindfold_fair_intel_combat` below).
    base_cs.player.draw.append(&mut base_cs.player.hand);

    // Ensure enough placeholder draw slots exist for a full 5+ card belief draw even if the
    // live bridge sent an empty draw pile.
    let min_deck_slots = fi.unique_cards_seen().clamp(10, 25);
    let current_slots = base_cs.player.draw.len() + base_cs.player.discard.len();
    if current_slots < min_deck_slots {
        let to_add = min_deck_slots - current_slots;
        for _ in 0..to_add {
            let next_id = u32::try_from(base_cs.cards.len() + 1).unwrap_or(u32::MAX);
            let uid = CardUid(NonZeroU32::new(next_id).expect("nonzero card uid"));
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

    // Align combat round with the upcoming player turn:
    // - CombatStart (`is_initial_roll == true`): Round 1 (turn_number == 1 keeps opening block).
    // - TurnEnd (`is_initial_roll == false`): Round r -> r + 1 (>= 2, clears previous block).
    if is_initial_roll {
        base_cs.round = 1;
    } else {
        base_cs.round = base_cs.round.saturating_add(1).max(2);
    }

    let hp_before = base_cs.player.current_hp;
    let player_max_hp = base_cs.player.max_hp.max(1);
    let potions_before = base_cs.potions_used_this_combat();
    let character = base_cs.player.character.unwrap_or(CharacterId::Ironclad);
    let rt = match room_type.to_ascii_lowercase().as_str() {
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

    let mut out: Vec<(Py<PyLookaheadBranch>, Py<PyDict>)> =
        Vec::with_capacity(candidate_move_ids.len() * det_seeds.len());

    for (det_idx, &det_seed) in det_seeds.iter().enumerate() {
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

        for (cand_idx, move_id) in candidate_move_ids.iter().enumerate() {
            let mut branch = build_live_belief_branch(
                &belief_cs,
                &template_rm,
                &belief_deck,
                &belief_relics,
                rt,
                deciding_enemy_idx,
                move_id,
                cand_idx,
                det_idx,
                det_seed,
                hp_before,
                player_max_hp,
                potions_before,
                is_initial_roll,
                chars,
            )
            .map_err(PyValueError::new_err)?;

            let step_dict = branch.run_guarded(py, TrainEnv::advance_live_combat)?;
            let py_branch = Py::new(py, branch)?;
            out.push((py_branch, step_dict.unbind()));
        }
    }

    Ok(out)
}

#[cfg(test)]
mod live_lookahead_tests {
    use super::*;

    fn sample_boss_wire_json(hidden_draw_card: &str) -> serde_json::Value {
        let board = serde_json::json!({
            "round": 2,
            "room_type": "Boss",
            "game_version": "v0.111.0",
            "player": {
                "hp": 55,
                "max_hp": 80,
                "block": 0,
                "energy": 0,
                "max_energy": 3,
                "stars": 0,
                "powers": []
            },
            "hand": [],
            "draw_pile": [
                {"id": hidden_draw_card, "upgrade_level": 0},
                {"id": hidden_draw_card, "upgrade_level": 0},
                {"id": hidden_draw_card, "upgrade_level": 0},
                {"id": hidden_draw_card, "upgrade_level": 0},
                {"id": hidden_draw_card, "upgrade_level": 0},
                {"id": hidden_draw_card, "upgrade_level": 0},
                {"id": hidden_draw_card, "upgrade_level": 0},
                {"id": hidden_draw_card, "upgrade_level": 0}
            ],
            "discard_pile": [
                {"id": "BASH", "upgrade_level": 0},
                {"id": "STRIKE_IRONCLAD", "upgrade_level": 0}
            ],
            "exhaust_pile": [],
            "orbs": [],
            "orb_capacity": 0,
            "pets": [],
            "potions": [],
            "relics": [{"id": "BURNING_BLOOD", "status": "normal"}],
            "enemies": [
                {
                    "id": "TEST_SUBJECT",
                    "name": "Test Subject",
                    "hp": 180,
                    "max_hp": 250,
                    "block": 0,
                    "is_alive": true,
                    "is_hittable": true,
                    "powers": [],
                    "next_move_id": "BITE",
                    "intents": [
                        {
                            "kind": "SingleAttackIntent",
                            "intent_type": "Attack",
                            "damage": 15,
                            "hits": 1
                        }
                    ],
                    "move_history": ["BITE"]
                }
            ]
        });
        let (mut wire, _warnings) =
            sts2_workbench::combat_import::combat_wire_from_bridge(&board, "Ironclad", 10)
                .expect("combat_wire_from_bridge");
        wire["combat_id"] = serde_json::json!(1);
        wire["game_version"] = serde_json::json!("v0.111.0");
        wire["rng"]["seed"] = serde_json::json!(12345);
        wire
    }

    #[test]
    fn spawn_live_lookahead_branches_zero_cheat_and_end_to_end() {
        Python::with_gil(|py| {
            let wire_a = crate::value_to_pydict(py, &sample_boss_wire_json("BLUDGEON"))
                .expect("wire_a to pydict");
            let wire_b = crate::value_to_pydict(py, &sample_boss_wire_json("BARRICADE"))
                .expect("wire_b to pydict");

            let fi = PyDict::new(py);
            fi.set_item(
                "seen_cards",
                vec![
                    ("STRIKE_IRONCLAD", false, 4u32),
                    ("DEFEND_IRONCLAD", false, 4u32),
                    ("BASH", false, 2u32),
                    ("POMMEL_STRIKE", true, 1u32),
                    ("SHRUG_IT_OFF", false, 2u32),
                ],
            )
            .unwrap();
            fi.set_item("seen_relics", vec![("BURNING_BLOOD", 1u32)])
                .unwrap();

            let cands = vec!["BITE".to_owned(), "SKULL_BASH".to_owned()];
            let seeds = vec![101u64, 202u64];

            let branches_a = spawn_live_lookahead_branches(
                py,
                &wire_a,
                &fi,
                0,
                cands.clone(),
                seeds.clone(),
                3,
                45,
                "boss",
                false,
                true,
            )
            .expect("spawn_live_lookahead_branches A");
            let branches_b = spawn_live_lookahead_branches(
                py,
                &wire_b,
                &fi,
                0,
                cands,
                seeds,
                3,
                45,
                "boss",
                false,
                true,
            )
            .expect("spawn_live_lookahead_branches B");

            assert_eq!(branches_a.len(), 4);
            assert_eq!(branches_b.len(), 4);

            // Strict 0-cheat check: unseen draw pile ("BLUDGEON" vs "BARRICADE") MUST NEVER leak
            // into belief draw/hand cards, and branches A & B must have IDENTICAL belief hands.
            for ((ba, sa), (bb, _sb)) in branches_a.iter().zip(branches_b.iter()) {
                let (draw_a, hand_a) = ba.borrow(py).inspect_belief_cards();
                let (draw_b, hand_b) = bb.borrow(py).inspect_belief_cards();
                assert_eq!(draw_a, draw_b, "unseen real draw pile leaked into belief draw!");
                assert_eq!(hand_a, hand_b, "unseen real draw pile leaked into belief hand!");
                assert!(!hand_a.is_empty(), "start_player_turn must draw belief hand");
                for c in draw_a.iter().chain(hand_a.iter()) {
                    assert_ne!(c, "Bludgeon", "unseen Bludgeon leaked into belief pile!");
                    assert_ne!(c, "Barricade", "unseen Barricade leaked into belief pile!");
                }

                let status: String = sa.bind(py).get_item("status").unwrap().unwrap().extract().unwrap();
                assert_eq!(status, "player", "expected active player decision at rollout start");
                assert!(sa.bind(py).get_item("tok").unwrap().is_some(), "expected tok for allchar.e2ew");
            }

            // Drive one branch to completion (1-ply round boundary) without panicking.
            let (first_b, mut step_d) = branches_a.into_iter().next().unwrap();
            let mut guard = 0usize;
            loop {
                let status: String = step_d
                    .bind(py)
                    .get_item("status")
                    .unwrap()
                    .unwrap()
                    .extract()
                    .unwrap();
                if status == "done" {
                    let reward: f64 = step_d
                        .bind(py)
                        .get_item("round_reward")
                        .unwrap()
                        .unwrap()
                        .extract()
                        .unwrap();
                    assert!(reward.is_finite(), "round_reward must be finite");
                    break;
                }
                assert!(guard < 45, "rollout did not finish within 1-ply cap");
                guard += 1;
                if status == "player" {
                    let n_classes: usize = step_d
                        .bind(py)
                        .get_item("n_classes")
                        .unwrap()
                        .unwrap()
                        .extract()
                        .unwrap();
                    // Pick last class (typically EndTurn) to finish 1-ply quickly and exercise enemy execution.
                    let next = first_b
                        .borrow_mut(py)
                        .step_player(py, n_classes.saturating_sub(1))
                        .expect("step_player");
                    step_d = next.unbind();
                } else if status == "enemy_same_turn" {
                    let next = first_b
                        .borrow_mut(py)
                        .step_enemy(py, 0)
                        .expect("step_enemy");
                    step_d = next.unbind();
                } else {
                    panic!("unexpected status {status}");
                }
            }
        });
    }
}

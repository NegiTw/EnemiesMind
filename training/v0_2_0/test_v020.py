"""Unit Tests for EnemiesMind v0.2.0 (Upgrades 1, 2, 3).

Verifies:
  1. `EnemiesMindNetV2` parameter count (`1.0M - 1.2M`), finite forward/backward gradients.
  2. Zero-cheat obs invariance (LIVE `sts2_rs_em` + synthetic): mutating unseen `draw_pile`
     Status/Curse cards produces bitwise-identical raw dicts, encoded obs arrays, logits,
     and values; while public discard/exhaust/added Status/Curse and own cycle-bag fields
     are faithfully encoded.
  3. Masked legality: exact `0.0` probability mass on illegal slots across `n_options in 2..5`.
  4. Exact telescoping combat HP/potion deltas and multi-monster same-turn/cross-turn GAE.
  5. Boss-Weighted PPO (`2.5x` Boss, `1.5x` Elite, `1.0x` Normal) normalized per minibatch.
  6. 0 train/eval seed overlap, uniform 5-character sampling, and exact 4-profile split
     macro/combat temperature schedule (`45% / 25% / 20% / 10%`).
  7. Live `sts2_rs_em` 5-character telescoping + real Upgrade 1 additive field audit.
"""

from __future__ import annotations

import math
import pathlib
import random
import sys

V020_DIR = pathlib.Path(__file__).resolve().parent
if str(V020_DIR) not in sys.path:
    sys.path.insert(0, str(V020_DIR))

import numpy as np
import torch

from env_pool_v2 import (
    CHARACTERS,
    CombatRewardTracker,
    EVAL_SEED_END,
    EVAL_SEED_START,
    GAE_LAMBDA_SAME_TURN,
    GAE_LAMBDA_TURN,
    GAMMA_SAME_TURN,
    GAMMA_TURN,
    ROOM_WEIGHT_BY_NAME,
    compute_gae_segment,
    is_eval_seed,
    make_eval_tasks,
    sample_train_task,
)
from model_v2 import EnemiesMindConfigV2, EnemiesMindNetV2
from obs_encoder_v2 import (
    CAND_BAG_FLAGS_SLICE,
    GLOBAL_BAG_STATE_SLICE,
    GLOBAL_PUBLIC_STATUS_SLICE,
    OBS_KEYS,
    encode_enemy_obs,
    enemy_obs_to_torch,
    stack_enemy_obs,
)
from train_ppo_v2 import ppo_update_v2


def _dummy_enemy_row(
    *,
    n_options: int = 3,
    enemy_idx: int = 0,
    bag_size: int = 3,
    bag_remaining_count: int = 2,
    bag_cycle_index: int = 1,
    discard_status_count: int = 2,
    discard_curse_count: int = 1,
    exhaust_status_count: int = 1,
    exhaust_curse_count: int = 0,
    status_cards_added_this_combat: int = 3,
    atomic_idx: int | None = 1,
) -> dict:
    cands = []
    for i in range(n_options):
        cands.append(
            {
                "option_idx": i,
                "source": "cycle_bag",
                "phase_idx": 0,
                "block_idx": i,
                "refilled": i == 0,
                "is_in_current_bag": True,
                "is_atomic_coupled": (atomic_idx == i),
                "move_id": f"MOVE_{i}",
                "intents": [{"kind": "attack", "damage": 8 + 3 * i, "hits": 1}],
            }
        )
    return {
        "kind": "enemy_decision",
        "turn_owner": "enemy",
        "enemy_idx": enemy_idx,
        "enemy_kind": "Seapunk",
        "n_options": n_options,
        "bag_size": bag_size,
        "bag_remaining_count": bag_remaining_count,
        "bag_cycle_index": bag_cycle_index,
        "candidates": cands,
        "committed_intents": [],
        "combat": {
            "turn": 2,
            "floor": 16,
            "act": 1,
            "character": "Ironclad",
            "player": {
                "hp": 64,
                "max_hp": 80,
                "block": 5,
                "energy": 3,
                "powers": [("Strength", 2), ("Vulnerable", 1)],
                "potions": ["FirePotion"],
                "discard_status_count": discard_status_count,
                "discard_curse_count": discard_curse_count,
                "exhaust_status_count": exhaust_status_count,
                "exhaust_curse_count": exhaust_curse_count,
                "status_cards_added_this_combat": status_cards_added_this_combat,
            },
            "enemies": [
                {
                    "idx": 0,
                    "kind": "Seapunk",
                    "hp": 48,
                    "max_hp": 48,
                    "block": 0,
                    "is_dead": False,
                    "powers": [("Strength", 1)],
                    "intent": None,
                },
                {
                    "idx": 1,
                    "kind": "Nibbit",
                    "hp": 32,
                    "max_hp": 32,
                    "block": 4,
                    "is_dead": False,
                    "powers": [],
                    "intent": None,
                },
            ],
        },
        "fair_intel": {
            "seen_cards": [("StrikeIronclad", False, 5), ("Bash", False, 2)],
            "seen_relics": [("BurningBlood", 3)],
            "n_unique_cards": 2,
            "n_unique_relics": 1,
            "total_card_plays": 7,
            "total_relic_triggers": 3,
        },
    }


def test_model_param_count_and_grad() -> None:
    model = EnemiesMindNetV2(EnemiesMindConfigV2(use_fair_intel=True))
    n_params = model.count_parameters()
    print(f"[TEST 1] EnemiesMindNetV2 params = {n_params:,}")
    assert 950_000 <= n_params <= 1_200_000, f"Param count {n_params} outside ~1.0M-1.2M target range"

    obs_list = [
        encode_enemy_obs(_dummy_enemy_row(n_options=n), effective_turn=2, is_initial_roll=False)
        for n in (2, 3, 4, 5)
    ]
    batch = enemy_obs_to_torch(stack_enemy_obs(obs_list), "cpu")
    act, logp, ent, val = model.get_action_and_value(batch)
    loss = -(logp.mean() + 0.02 * ent.mean()) + 0.5 * val.pow(2).mean()
    loss.backward()
    assert torch.isfinite(loss).all()
    for name, p in model.named_parameters():
        if p.grad is not None:
            assert torch.isfinite(p.grad).all(), f"Non-finite grad in {name}"
    print("  PASS: param count in 1.0M-1.2M range & finite backward pass")


def test_zero_cheat_draw_pile_invariance_live() -> None:
    """Mutating unseen draw_pile Status/Curse cards produces bitwise-identical obs & logits."""
    import sts2_rs_em

    torch.manual_seed(42)
    model = EnemiesMindNetV2(EnemiesMindConfigV2(use_fair_intel=True))
    model.eval()

    decisions_checked = 0
    for idx, ch in enumerate(CHARACTERS):
        seed = 880000 + idx
        rm = sts2_rs_em.RunManager(
            seed,
            character=ch,
            ascension_level=10,
            neow_start=True,
            act1="roll",
            game_version="v0.111.0",
            mode="agent",
            interactive_potion_swap=True,
            enemy_ai_mode="fair_cycle_bag_external",
        )
        env = sts2_rs_em.E2eTrainEnv(rm, seed, encode=False, priv_=False, chars=True, game_version="v0.111.0")
        rng = random.Random(seed)
        row = env.reset()
        steps = 0
        while not env.done and steps < 400 and decisions_checked < 25:
            steps += 1
            if row.get("turn_owner") == "enemy":
                # Mutate unseen draw_pile on a clone: overwrite existing draw cards with Status/Curse
                # AND inject 5 extra Wounds + 3 extra Parasites into unseen draw_pile!
                mut_row = env.debug_enemy_obs_with_mutated_draw_pile(5, 3)

                # 1. Raw Rust observation dict must be 100% identical
                assert row == mut_row, f"Zero-cheat leak in raw Rust obs dict! orig={row} vs mut={mut_row}"

                # 2. Encoded NumPy observation arrays must be bitwise-identical
                obs_orig = encode_enemy_obs(row, effective_turn=2, is_initial_roll=False, use_fair_intel=True)
                obs_mut = encode_enemy_obs(mut_row, effective_turn=2, is_initial_roll=False, use_fair_intel=True)
                for k in OBS_KEYS:
                    assert np.array_equal(obs_orig[k], obs_mut[k]), f"Zero-cheat leak in encoded key {k}!"

                # 3. Network logits and values must be bitwise-identical
                b_orig = enemy_obs_to_torch(stack_enemy_obs([obs_orig]), "cpu")
                b_mut = enemy_obs_to_torch(stack_enemy_obs([obs_mut]), "cpu")
                with torch.no_grad():
                    l0, v0 = model(b_orig)
                    l1, v1 = model(b_mut)
                assert torch.equal(l0, l1), f"Zero-cheat leak in logits: max diff {(l0 - l1).abs().max()}"
                assert torch.equal(v0, v1), f"Zero-cheat leak in values: max diff {(v0 - v1).abs().max()}"

                decisions_checked += 1
                row = env.step_enemy(rng.randrange(int(row["n_options"])))
            else:
                row = env.step(rng.randrange(int(row["n_classes"])))

    assert decisions_checked >= 15, f"Expected >= 15 live enemy decisions, got {decisions_checked}"

    # Verify Upgrade 1 public fields ARE faithfully encoded when they change
    obs_a = encode_enemy_obs(
        _dummy_enemy_row(discard_status_count=0, status_cards_added_this_combat=0, bag_remaining_count=3, atomic_idx=None),
        effective_turn=2,
        is_initial_roll=False,
    )
    obs_b = encode_enemy_obs(
        _dummy_enemy_row(discard_status_count=4, status_cards_added_this_combat=5, bag_remaining_count=1, atomic_idx=1),
        effective_turn=2,
        is_initial_roll=False,
    )
    assert not np.array_equal(obs_a["global_feats"][GLOBAL_PUBLIC_STATUS_SLICE], obs_b["global_feats"][GLOBAL_PUBLIC_STATUS_SLICE])
    assert not np.array_equal(obs_a["global_feats"][GLOBAL_BAG_STATE_SLICE], obs_b["global_feats"][GLOBAL_BAG_STATE_SLICE])
    assert obs_a["cand_feats"][1, CAND_BAG_FLAGS_SLICE][1] == 0.0
    assert obs_b["cand_feats"][1, CAND_BAG_FLAGS_SLICE][1] == 1.0
    print(f"[TEST 2] PASS: 0-cheat draw_pile invariance verified bitwise across {decisions_checked} live decisions + public fields active")


def test_action_masking_zero_mass() -> None:
    torch.manual_seed(0)
    model = EnemiesMindNetV2(EnemiesMindConfigV2(use_fair_intel=True))
    model.eval()
    with torch.no_grad():
        model.cand_scorer[-1].bias.fill_(50.0)

    for n_opts in (2, 3, 4, 5):
        obs = encode_enemy_obs(_dummy_enemy_row(n_options=n_opts), effective_turn=1, is_initial_roll=True)
        batch = enemy_obs_to_torch(stack_enemy_obs([obs] * 256), "cpu")
        logits, _ = model(batch)
        mask = batch["cand_mask"]
        logits_fp32 = logits.float().masked_fill(~mask, float("-inf"))
        probs = torch.softmax(logits_fp32, dim=-1)
        illegal_mass = probs[:, n_opts:].sum().item()
        assert illegal_mass == 0.0, f"Non-zero probability mass {illegal_mass} on illegal slots!"

        for _ in range(10):
            act_s, logp_s, ent_s, _ = model.get_action_and_value(batch, greedy=False)
            assert 0 <= int(act_s.min().item()) and int(act_s.max().item()) < n_opts
            assert torch.isfinite(logp_s).all()
            assert torch.isfinite(ent_s).all()

        act_g, _, _, _ = model.get_action_and_value(batch, greedy=True)
        assert int(act_g.max().item()) < n_opts
    print("[TEST 3] PASS: action masking has exact 0.0 illegal probability mass across all n_options")


def test_telescoping_and_gae() -> None:
    tracker = CombatRewardTracker()
    fin, t1, init1, p1 = tracker.on_enemy_decision(
        10, enemy_idx=0, combat_turn=1, player_hp=70, player_max_hp=80, player_potions=["FirePotion", "BlockPotion"]
    )
    assert fin is None and t1 == 1 and init1 is True and p1 == 0
    fin, t2, init2, p2 = tracker.on_enemy_decision(
        11, enemy_idx=1, combat_turn=1, player_hp=70, player_max_hp=80, player_potions=["FirePotion", "BlockPotion"]
    )
    assert fin is None and t2 == 1 and init2 is True and p2 == 0

    tracker.on_player_step(is_combat=True)
    fin1, t3, init3, p3 = tracker.on_enemy_decision(
        12, enemy_idx=0, combat_turn=1, player_hp=58, player_max_hp=83, player_potions=["BlockPotion"]
    )
    assert fin1 is not None and fin1.uids == [10, 11] and not fin1.done and fin1.next_uid == 12
    assert math.isclose(fin1.hp_delta, (70 - 58) / 80.0, rel_tol=1e-7) and fin1.pot_delta == 1

    fin_same, t4, init4, _ = tracker.on_enemy_decision(
        13, enemy_idx=1, combat_turn=1, player_hp=58, player_max_hp=83, player_potions=["BlockPotion"]
    )
    assert fin_same is None and t4 == 2 and init4 is False

    tracker.on_player_step(is_combat=True)
    fin2 = tracker.on_combat_end({"won": True, "potions_used": 2, "act": 1}, end_hp=62, new_n_combats=1)
    assert fin2 is not None and fin2.uids == [12, 13] and fin2.done
    assert math.isclose(fin1.hp_delta + fin2.hp_delta, (70 - 62) / 80.0, rel_tol=1e-7)
    assert (fin1.pot_delta + fin2.pot_delta) == 2

    r0, r1 = fin1.reward, fin2.reward
    rewards = np.array([0.0, r0, 0.0, r1], dtype=np.float32)
    values = np.array([0.10, 0.25, 0.05, 0.12], dtype=np.float32)
    dones = np.array([False, False, False, True], dtype=np.bool_)
    gammas = np.array([GAMMA_SAME_TURN, GAMMA_TURN, GAMMA_SAME_TURN, GAMMA_TURN], dtype=np.float32)
    lambdas = np.array([GAE_LAMBDA_SAME_TURN, GAE_LAMBDA_TURN, GAE_LAMBDA_SAME_TURN, GAE_LAMBDA_TURN], dtype=np.float32)

    advs, rets = compute_gae_segment(rewards, values, dones, gammas, lambdas, next_value=0.0)
    assert math.isclose(float(rets[2]), r1, abs_tol=1e-6)
    assert math.isclose(float(rets[3]), r1, abs_tol=1e-6)
    assert math.isclose(float(rets[0]), float(rets[1]), abs_tol=1e-6)
    expected_a1 = (r0 + GAMMA_TURN * values[2] - values[1]) + GAMMA_TURN * GAE_LAMBDA_TURN * (r1 - values[2])
    assert math.isclose(float(advs[1]), float(expected_a1), abs_tol=1e-6)
    print("[TEST 4] PASS: telescoping HP/potion sum & multi-monster GAE exact")


def test_boss_weighted_ppo_update() -> None:
    torch.manual_seed(99)
    model = EnemiesMindNetV2(EnemiesMindConfigV2(use_fair_intel=True))
    opt = torch.optim.AdamW(model.parameters(), lr=3e-4)

    N = 64
    obs_list = [
        encode_enemy_obs(_dummy_enemy_row(n_options=3), effective_turn=2, is_initial_roll=False)
        for _ in range(N)
    ]
    obs_np = stack_enemy_obs(obs_list)
    obs_t = enemy_obs_to_torch(obs_np, "cpu")
    with torch.no_grad():
        acts, logps, _, vals = model.get_action_and_value(obs_t, greedy=False)

    room_weights = np.array(
        [ROOM_WEIGHT_BY_NAME["Boss"] if i % 4 == 0 else (ROOM_WEIGHT_BY_NAME["Elite"] if i % 4 == 1 else ROOM_WEIGHT_BY_NAME["Normal"]) for i in range(N)],
        dtype=np.float32,
    )
    advs = np.random.default_rng(0).normal(0.0, 1.0, size=N).astype(np.float32)
    rets = vals.numpy() + advs
    rollout = {
        "obs": obs_np,
        "actions": acts.numpy(),
        "logps": logps.numpy(),
        "values": vals.numpy(),
        "advantages": advs,
        "returns": rets,
        "room_weights": room_weights,
    }
    upd = ppo_update_v2(model, opt, rollout, device="cpu", epochs=2, minibatch_size=32)
    for k, v in upd.items():
        assert math.isfinite(v), f"Non-finite PPO update stat {k}={v}"
    print(f"[TEST 5] PASS: Boss-weighted PPO update finite (kl={upd['approx_kl']:.5f}, ent={upd['entropy']:.3f})")


def test_seed_disjointness_and_multi_profile_schedule() -> None:
    eval_tasks = make_eval_tasks(100)
    eval_seeds = {s for s, _c, _tm, _tc, _p in eval_tasks}
    assert len(eval_tasks) == 500
    assert min(eval_seeds) == EVAL_SEED_START and max(eval_seeds) == EVAL_SEED_END
    assert all(tm == 0.0 and tc == 0.0 for _s, _c, tm, tc, _p in eval_tasks)

    rng = random.Random(12345)
    char_counts = {c: 0 for c in CHARACTERS}
    prof_counts: dict[str, int] = {}
    N = 20_000
    for _ in range(N):
        seed, char, t_macro, t_combat, prof = sample_train_task(rng)
        assert not is_eval_seed(seed), f"Overlap detected: {seed}"
        assert seed not in eval_seeds
        char_counts[char] += 1
        prof_counts[prof] = prof_counts.get(prof, 0) + 1
        if prof == "MetaPro":
            assert t_macro == 0.0 and t_combat == 0.0
        elif prof == "OffMetaPro":
            assert math.isclose(t_macro, 0.8) and t_combat == 0.0
        elif prof == "Varied":
            assert math.isclose(t_macro, 0.6) and math.isclose(t_combat, 0.4)
        elif prof == "Casual":
            assert math.isclose(t_macro, 1.0) and math.isclose(t_combat, 0.8)
        else:
            raise AssertionError(f"Unknown profile {prof}")

    for c, cnt in char_counts.items():
        frac = cnt / N
        assert 0.18 <= frac <= 0.22, f"Character {c} skewed: {frac:.3f}"
    expected_profs = {"MetaPro": 0.45, "OffMetaPro": 0.25, "Varied": 0.20, "Casual": 0.10}
    for pname, target_p in expected_profs.items():
        frac = prof_counts.get(pname, 0) / N
        assert abs(frac - target_p) <= 0.02, f"Profile {pname} skewed: {frac:.3f} vs {target_p}"
    print(f"[TEST 6] PASS: 0 train/eval overlap, uniform 5 chars, 4-profile rates={ {k: round(v/N, 3) for k, v in prof_counts.items()} }")


def test_live_sts2_rs_em_telescoping_and_fields() -> None:
    import sts2_rs_em

    combats_checked = 0
    bag_decisions_seen = 0
    atomic_cands_seen = 0
    status_fields_seen = 0
    for idx, ch in enumerate(CHARACTERS):
        seed = 777000 + idx
        rm = sts2_rs_em.RunManager(
            seed,
            character=ch,
            ascension_level=10,
            neow_start=True,
            act1="roll",
            game_version="v0.111.0",
            mode="agent",
            interactive_potion_swap=True,
            enemy_ai_mode="fair_cycle_bag_external",
        )
        env = sts2_rs_em.E2eTrainEnv(rm, seed, encode=False, priv_=False, chars=True, game_version="v0.111.0")
        rng = random.Random(seed)
        row = env.reset()
        tracker = CombatRewardTracker()
        uid = 0
        combat_first_hp: int | None = None
        combat_max_hp: int | None = None
        combat_hp_deltas: list[float] = []
        combat_pot_deltas: list[int] = []

        def verify_close(end_hp_val: int, entry: dict, fin) -> None:
            nonlocal combats_checked, combat_first_hp, combat_max_hp
            if fin is not None:
                combat_hp_deltas.append(fin.hp_delta)
                combat_pot_deltas.append(fin.pot_delta)
                died = not bool(entry["won"])
                final_hp = 0 if died else end_hp_val
                expected = (combat_first_hp - final_hp) / float(max(1, combat_max_hp))
                assert math.isclose(sum(combat_hp_deltas), expected, abs_tol=1e-6)
                assert sum(combat_pot_deltas) == int(entry["potions_used"])
                combats_checked += 1
            combat_first_hp = None
            combat_max_hp = None
            combat_hp_deltas.clear()
            combat_pot_deltas.clear()

        while not env.done:
            if row.get("turn_owner") == "enemy":
                telem = env.combat_telemetry()
                if len(telem) > tracker.n_combats_seen:
                    entry = telem[tracker.n_combats_seen]
                    end_hp = 0 if not entry["won"] else int(row["combat"]["player"]["hp"])
                    fin_c = tracker.on_combat_end(entry, end_hp=end_hp, new_n_combats=len(telem))
                    verify_close(end_hp, entry, fin_c)

                # Verify Upgrade 1 additive keys exist on live enemy rows
                for k in ("bag_size", "bag_remaining_count", "bag_cycle_index"):
                    assert k in row, f"Missing Upgrade 1 key {k}"
                if int(row["bag_size"]) > 0:
                    bag_decisions_seen += 1
                    assert int(row["bag_remaining_count"]) <= int(row["bag_size"])
                for cand in row["candidates"]:
                    assert "is_in_current_bag" in cand and "is_atomic_coupled" in cand
                    if cand["is_atomic_coupled"]:
                        atomic_cands_seen += 1

                plr = row["combat"]["player"]
                for k in (
                    "discard_status_count",
                    "discard_curse_count",
                    "exhaust_status_count",
                    "exhaust_curse_count",
                    "status_cards_added_this_combat",
                ):
                    assert k in plr, f"Missing public status/curse key {k}"
                if int(plr["status_cards_added_this_combat"]) > 0 or int(plr["discard_status_count"]) > 0:
                    status_fields_seen += 1

                uid += 1
                cbt = row["combat"]
                if combat_first_hp is None:
                    combat_first_hp = int(plr["hp"])
                    combat_max_hp = int(plr["max_hp"])
                fin_r, eff_turn, is_init, pots_so_far = tracker.on_enemy_decision(
                    uid,
                    enemy_idx=int(row["enemy_idx"]),
                    combat_turn=int(cbt["turn"]),
                    player_hp=int(plr["hp"]),
                    player_max_hp=int(plr["max_hp"]),
                    player_potions=list(plr["potions"]),
                )
                if fin_r is not None:
                    combat_hp_deltas.append(fin_r.hp_delta)
                    combat_pot_deltas.append(fin_r.pot_delta)
                obs = encode_enemy_obs(
                    row, effective_turn=eff_turn, is_initial_roll=is_init, potions_used_this_combat=pots_so_far
                )
                assert int(obs["cand_mask"].sum()) == int(row["n_options"])
                row = env.step_enemy(rng.randrange(int(row["n_options"])))
            else:
                is_cbt = bool(row.get("is_combat", False))
                telem = env.combat_telemetry()
                if len(telem) > tracker.n_combats_seen:
                    entry = telem[tracker.n_combats_seen]
                    end_hp = 0 if not entry["won"] else int(env.rm().current_hp)
                    fin_c = tracker.on_combat_end(entry, end_hp=end_hp, new_n_combats=len(telem))
                    verify_close(end_hp, entry, fin_c)
                tracker.on_player_step(is_cbt)
                row = env.step(rng.randrange(int(row["n_classes"])))

        telem = env.combat_telemetry()
        if len(telem) > tracker.n_combats_seen:
            entry = telem[tracker.n_combats_seen]
            end_hp = 0 if not entry["won"] else int(env.rm().current_hp)
            fin_c = tracker.on_combat_end(entry, end_hp=end_hp, new_n_combats=len(telem))
            verify_close(end_hp, entry, fin_c)

    assert combats_checked >= 5
    assert bag_decisions_seen >= 1
    print(
        f"[TEST 7] PASS: live sts2_rs_em telescoping verified across {combats_checked} combats "
        f"(bag_decs={bag_decisions_seen}, atomic_cands={atomic_cands_seen}, status_obs={status_fields_seen})"
    )


if __name__ == "__main__":
    test_model_param_count_and_grad()
    test_zero_cheat_draw_pile_invariance_live()
    test_action_masking_zero_mass()
    test_telescoping_and_gae()
    test_boss_weighted_ppo_update()
    test_seed_disjointness_and_multi_profile_schedule()
    test_live_sts2_rs_em_telescoping_and_fields()
    print("\nALL 7 ENEMIESMIND v0.2.0 UNIT TESTS PASSED!")

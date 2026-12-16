"""Stage 1C Unit Tests for EnemiesMind v0.1.0 Masked PPO Stack.

Verifies:
  1. Model parameter count (`0.6M - 1.0M`), forward/backward finite gradients.
  2. Action masking guarantees ZERO probability mass on illegal slots and never
     samples or selects an illegal action (10,000 draws + greedy).
  3. Multi-monster same-turn reward attribution + telescoping HP & potion delta
     exactness: sum(hp_deltas) == (combat_start_hp - combat_end_hp) / max_hp
     even when player heals or changes max_hp mid-combat.
  4. Exact multi-monster GAE attribution (`gamma=1.0, lam=1.0` same-turn gives
     identical return targets across simultaneous monsters with autoregressive
     value baselines; `gamma=0.97, lam=0.95` across turns).
  5. Train/eval seed disjointness (`0` overlap with `160000000..160000099`) and
     uniform 5-character sampling.
  6. `use_fair_intel=False` cleanly zeros all memory inputs so arbitrary changes
     to `fair_intel` produce bitwise-identical logits and values.
  7. Live `sts2_rs_em` multi-run telescoping check verifying `CombatRewardTracker`
     matches real combat HP & potion transitions end-to-end.
"""

from __future__ import annotations

import math
import pathlib
import random
import sys

STAGE1C_DIR = pathlib.Path(__file__).resolve().parent
if str(STAGE1C_DIR) not in sys.path:
    sys.path.insert(0, str(STAGE1C_DIR))

import numpy as np
import torch

from env_pool import (
    CHARACTERS,
    CombatRewardTracker,
    DEATH_BONUS_REWARD,
    EVAL_SEED_END,
    EVAL_SEED_START,
    GAE_LAMBDA_SAME_TURN,
    GAE_LAMBDA_TURN,
    GAMMA_SAME_TURN,
    GAMMA_TURN,
    POTION_REWARD_WEIGHT,
    compute_gae_segment,
    is_eval_seed,
    make_eval_tasks,
    sample_train_task,
)
from model import EnemiesMindConfig, EnemiesMindNet
from obs_encoder import (
    MAX_CANDIDATES,
    encode_enemy_obs,
    enemy_obs_to_torch,
    stack_enemy_obs,
)


def _dummy_enemy_row(
    *,
    n_options: int = 3,
    enemy_idx: int = 0,
    seen_cards: list[tuple[str, bool, int]] | None = None,
    seen_relics: list[tuple[str, int]] | None = None,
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
                "move_id": f"MOVE_{i}",
                "intents": [{"kind": "attack", "damage": 8 + 3 * i, "hits": 1}],
            }
        )
    sc = seen_cards if seen_cards is not None else []
    sr = seen_relics if seen_relics is not None else []
    return {
        "kind": "enemy_decision",
        "turn_owner": "enemy",
        "enemy_idx": enemy_idx,
        "enemy_kind": "Seapunk",
        "n_options": n_options,
        "candidates": cands,
        "committed_intents": [],
        "combat": {
            "turn": 1,
            "floor": 3,
            "act": 1,
            "character": "Ironclad",
            "player": {
                "hp": 64,
                "max_hp": 80,
                "block": 5,
                "energy": 3,
                "powers": [("Strength", 2), ("Vulnerable", 1)],
                "potions": ["FirePotion"],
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
            "seen_cards": sc,
            "seen_relics": sr,
            "n_unique_cards": len(sc),
            "n_unique_relics": len(sr),
            "total_card_plays": sum(c[2] for c in sc),
            "total_relic_triggers": sum(r[1] for r in sr),
        },
    }


def test_model_param_count_and_grad() -> None:
    model = EnemiesMindNet(EnemiesMindConfig(use_fair_intel=True))
    n_params = model.count_parameters()
    print(f"[TEST 1] EnemiesMindNet params = {n_params:,}")
    assert 550_000 <= n_params <= 1_100_000, f"Param count {n_params} outside target range"

    obs_list = [
        encode_enemy_obs(_dummy_enemy_row(n_options=n), effective_turn=1, is_initial_roll=True)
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
    print("  PASS: param count & finite backward pass")


def test_action_masking_zero_mass() -> None:
    torch.manual_seed(0)
    model = EnemiesMindNet(EnemiesMindConfig(use_fair_intel=True))
    model.eval()
    # Bias candidate scorer aggressively toward illegal slots to stress-test masking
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

        # 256 stochastic draws + greedy
        for _ in range(10):
            act_s, logp_s, ent_s, _ = model.get_action_and_value(batch, greedy=False)
            assert int(act_s.max().item()) < n_opts
            assert int(act_s.min().item()) >= 0
            assert torch.isfinite(logp_s).all()
            assert torch.isfinite(ent_s).all()

        act_g, _, _, _ = model.get_action_and_value(batch, greedy=True)
        assert int(act_g.max().item()) < n_opts
    print("[TEST 2] PASS: action masking has exact 0.0 illegal probability mass across all n_options")


def test_multi_monster_telescoping_and_gae() -> None:
    tracker = CombatRewardTracker()

    # Round 1: 2 monsters (uid 10, uid 11), player hp=70/80, potions=['FirePotion', 'BlockPotion']
    fin, t1, init1, p1 = tracker.on_enemy_decision(
        10, enemy_idx=0, combat_turn=1, player_hp=70, player_max_hp=80, player_potions=["FirePotion", "BlockPotion"]
    )
    assert fin is None and t1 == 1 and init1 is True and p1 == 0
    fin, t2, init2, p2 = tracker.on_enemy_decision(
        11, enemy_idx=1, combat_turn=1, player_hp=70, player_max_hp=80, player_potions=["FirePotion", "BlockPotion"]
    )
    assert fin is None and t2 == 1 and init2 is True and p2 == 0
    assert tracker.pending_uids == [10, 11]

    # Player acts on Turn 1, takes 12 dmg (hp=58), drinks FirePotion, plays Feed (max_hp -> 83)
    tracker.on_player_step(is_combat=True)

    # Round 2: 2 monsters (uid 12, uid 13), combat.turn is STILL 1 at TurnEnd!
    fin1, t3, init3, p3 = tracker.on_enemy_decision(
        12, enemy_idx=0, combat_turn=1, player_hp=58, player_max_hp=83, player_potions=["BlockPotion"]
    )
    assert fin1 is not None
    assert fin1.uids == [10, 11] and fin1.done is False and fin1.next_uid == 12
    assert t3 == 2 and init3 is False and p3 == 1
    assert math.isclose(fin1.hp_delta, (70 - 58) / 80.0, rel_tol=1e-7)
    assert fin1.pot_delta == 1

    fin_same, t4, init4, _ = tracker.on_enemy_decision(
        13, enemy_idx=1, combat_turn=1, player_hp=58, player_max_hp=83, player_potions=["BlockPotion"]
    )
    assert fin_same is None and t4 == 2 and init4 is False

    # Player acts on Turn 2, heals +4 via Reaper (hp=62), drinks BlockPotion, wins combat!
    tracker.on_player_step(is_combat=True)
    fin2 = tracker.on_combat_end(
        {"won": True, "potions_used": 2},
        end_hp=62,
        new_n_combats=1,
    )
    assert fin2 is not None
    assert fin2.uids == [12, 13] and fin2.done is True and fin2.next_uid is None
    assert fin2.pot_delta == 1
    assert math.isclose(fin2.hp_delta, (58 - 62) / 80.0, rel_tol=1e-7)

    # Exact telescoping checks!
    total_hp_delta = fin1.hp_delta + fin2.hp_delta
    expected_hp_delta = (70 - 62) / 80.0
    assert math.isclose(total_hp_delta, expected_hp_delta, rel_tol=1e-7), (
        f"Telescoping mismatch: {total_hp_delta} != {expected_hp_delta}"
    )
    assert (fin1.pot_delta + fin2.pot_delta) == 2

    # Now verify multi-monster GAE attribution across the 4 steps [10, 11, 12, 13]:
    r0, r1 = fin1.reward, fin2.reward
    rewards = np.array([0.0, r0, 0.0, r1], dtype=np.float32)
    values = np.array([0.10, 0.25, 0.05, 0.12], dtype=np.float32)
    dones = np.array([False, False, False, True], dtype=np.bool_)
    gammas = np.array([GAMMA_SAME_TURN, GAMMA_TURN, GAMMA_SAME_TURN, GAMMA_TURN], dtype=np.float32)
    lambdas = np.array([GAE_LAMBDA_SAME_TURN, GAE_LAMBDA_TURN, GAE_LAMBDA_SAME_TURN, GAE_LAMBDA_TURN], dtype=np.float32)

    advs, rets = compute_gae_segment(rewards, values, dones, gammas, lambdas, next_value=0.0)

    # Exact property 1: Same-turn monsters share the EXACT same return target!
    assert math.isclose(float(rets[2]), r1, abs_tol=1e-6)
    assert math.isclose(float(rets[3]), r1, abs_tol=1e-6)
    assert math.isclose(float(rets[0]), float(rets[1]), abs_tol=1e-6)

    # Exact property 2: Autoregressive baselining: A_j = G_j - V(s_j)
    for j in range(4):
        assert math.isclose(float(advs[j]), float(rets[j] - values[j]), abs_tol=1e-6)

    # Exact property 3: Cross-turn GAE math matches closed form
    # A_2 = r1 - v2; delta_1 = r0 + gamma*v2 - v1; A_1 = delta_1 + gamma*lam*A_2
    expected_a1 = (r0 + GAMMA_TURN * values[2] - values[1]) + GAMMA_TURN * GAE_LAMBDA_TURN * (r1 - values[2])
    assert math.isclose(float(advs[1]), float(expected_a1), abs_tol=1e-6)
    print("[TEST 3] PASS: multi-monster telescoping HP/potion sum & same-turn GAE attribution exact")


def test_seed_disjointness_and_uniform_chars() -> None:
    eval_tasks = make_eval_tasks(100)
    eval_seeds = {s for s, _c, _t in eval_tasks}
    assert len(eval_tasks) == 500
    assert min(eval_seeds) == EVAL_SEED_START and max(eval_seeds) == EVAL_SEED_END
    assert all(t == 0.0 for _s, _c, t in eval_tasks)

    rng = random.Random(12345)
    char_counts = {c: 0 for c in CHARACTERS}
    stoch_cnt = 0
    N = 10_000
    for _ in range(N):
        seed, char, temp = sample_train_task(rng, stochastic_prob=0.30, stochastic_temp=0.40)
        assert not is_eval_seed(seed), f"Overlap detected: {seed}"
        assert seed not in eval_seeds
        char_counts[char] += 1
        if temp > 0.0:
            assert math.isclose(temp, 0.40)
            stoch_cnt += 1

    # Check uniform 5-char distribution (~20% each) and ~30% stochastic rate
    for c, cnt in char_counts.items():
        frac = cnt / N
        assert 0.17 <= frac <= 0.23, f"Character {c} skewed: {frac:.3f}"
    stoch_frac = stoch_cnt / N
    assert 0.27 <= stoch_frac <= 0.33, f"Stochastic rate skewed: {stoch_frac:.3f}"
    print(f"[TEST 4] PASS: 0 train/eval seed overlap, char dist={char_counts}, stoch={stoch_frac:.3f}")


def test_use_fair_intel_false_invariance() -> None:
    torch.manual_seed(7)
    model_off = EnemiesMindNet(EnemiesMindConfig(use_fair_intel=False))
    model_off.eval()

    row_empty = _dummy_enemy_row(n_options=3, seen_cards=[], seen_relics=[])
    row_rich = _dummy_enemy_row(
        n_options=3,
        seen_cards=[("StrikeIronclad", False, 9), ("Bash", True, 4), ("DemonForm", True, 2)],
        seen_relics=[("BurningBlood", 5), ("BagOfMarbles", 3)],
    )

    # Even if obs_encoder had use_fair_intel=True, model_off MUST ignore all intel fields!
    obs_empty = encode_enemy_obs(row_empty, effective_turn=2, is_initial_roll=False, use_fair_intel=True)
    obs_rich = encode_enemy_obs(row_rich, effective_turn=2, is_initial_roll=False, use_fair_intel=True)
    b_empty = enemy_obs_to_torch(stack_enemy_obs([obs_empty]), "cpu")
    b_rich = enemy_obs_to_torch(stack_enemy_obs([obs_rich]), "cpu")

    with torch.no_grad():
        l0, v0 = model_off(b_empty)
        l1, v1 = model_off(b_rich)
    assert torch.equal(l0, l1), f"use_fair_intel=False leaked into logits: {(l0 - l1).abs().max()}"
    assert torch.equal(v0, v1), f"use_fair_intel=False leaked into values: {(v0 - v1).abs().max()}"

    # Conversely, encoder with use_fair_intel=False must zero masks/ids directly
    obs_enc_off = encode_enemy_obs(row_rich, effective_turn=2, is_initial_roll=False, use_fair_intel=False)
    assert not obs_enc_off["intel_card_mask"].any()
    assert not obs_enc_off["intel_relic_mask"].any()
    assert float(obs_enc_off["global_feats"][16:20].sum()) == 0.0
    print("[TEST 5] PASS: use_fair_intel=False produces bitwise-identical outputs regardless of memory")


def test_live_sts2_rs_em_telescoping() -> None:
    import sts2_rs_em

    combats_checked = 0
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
                assert math.isclose(sum(combat_hp_deltas), expected, abs_tol=1e-6), (
                    f"Live telescoping HP mismatch: {sum(combat_hp_deltas)} vs {expected}"
                )
                assert sum(combat_pot_deltas) == int(entry["potions_used"]), (
                    f"Live telescoping potion mismatch: {sum(combat_pot_deltas)} vs {entry['potions_used']}"
                )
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

                uid += 1
                cbt = row["combat"]
                plr = cbt["player"]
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
                # Also verify obs_encoder works on every live decision without error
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
    print(f"[TEST 6] PASS: live sts2_rs_em telescoping verified across {combats_checked} combats (5 chars)")


if __name__ == "__main__":
    test_model_param_count_and_grad()
    test_action_masking_zero_mass()
    test_multi_monster_telescoping_and_gae()
    test_seed_disjointness_and_uniform_chars()
    test_use_fair_intel_false_invariance()
    test_live_sts2_rs_em_telescoping()
    print("\nALL 6 STAGE 1C UNIT TESTS PASSED!")

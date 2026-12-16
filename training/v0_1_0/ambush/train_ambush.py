"""Step 3: Train `AmbushMatchupNet` + Learned `HOLD` Head & Export `ambush_v0_1_0.emw`.

Two-phase training on RTX 3050 (`0 CU`):
  Phase 1 (Matchup Danger + Pairwise Ranking):
    - 90/10 group split by `run_uid` (zero leakage between train and val runs).
    - Randomizes `scalars[:, 5]` (`quota_rem / max_quota`) so `d_hat(s, e)` is
      strictly invariant to difficulty tier quota.
    - Optimizes Huber danger loss + margin-weighted pairwise logistic ranking loss
      over all candidate pairs `(j, k)` within each state.
  Phase 2 (Learned `HOLD` Opportunity-Cost Head via Per-Act DP Optimal Stopping):
    - Freezes state encoder + matchup head so danger accuracy/calibration is preserved.
    - Computes exact backward DP optimal stopping values `V(t, q)` per `(run_uid, act_index)`
      for all quotas `max_quota in (1, 2, 3)` and cooldown `cursor[t'] - cursor[t] >= 2`
      over the calibrated predicted advantages `best_adv(s_t)`, giving exact opportunity
      cost targets `tau_DP(t, q) = V(t+1, q) - V(next_after_fire, q-1)`.
    - Trains `hold_fc1`, `hold_fc2` to predict `tau_hold(s) >= 0`.
  Export:
    - Saves checkpoint `ambush_ckpt.pt`, exported `ambush_v0_1_0.emw` (`< 0.5 MB`),
      and training metrics `train_ambush_metrics.json`.
"""

from __future__ import annotations

import argparse
import json
import math
import pathlib
import sys
import time
from collections import defaultdict
from typing import Any

AMBUSH_DIR = pathlib.Path(r"D:\SlayTheSpireMind_Sim\runs\enemiesmind_v0_1_0\ambush")
if str(AMBUSH_DIR) not in sys.path:
    sys.path.insert(0, str(AMBUSH_DIR))

import numpy as np
import torch
import torch.nn.functional as F

from ambush_common import (
    COOLDOWN_NORMAL_COMBATS,
    MARGIN_MIN,
    AmbushMatchupNet,
    AmbushNetConfig,
    count_parameters,
    export_ambush_emw,
    load_ambush_emw,
)


def load_dataset(path: pathlib.Path) -> dict[str, np.ndarray]:
    with np.load(path) as z:
        return {k: z[k] for k in z.files}


def build_padded_states(data: dict[str, np.ndarray], state_indices: np.ndarray) -> dict[str, Any]:
    """Build padded `[N, K_max]` candidate tensors for fast batched GPU training & eval."""
    ptr = data["cand_ptr"]
    counts = ptr[state_indices + 1] - ptr[state_indices]
    k_max = int(counts.max()) if len(counts) > 0 else 1
    n = len(state_indices)

    enc_ids = np.zeros((n, k_max), dtype=np.int64)
    dangers = np.zeros((n, k_max), dtype=np.float32)
    hp_lost = np.zeros((n, k_max), dtype=np.float32)
    max_hp = np.ones((n, k_max), dtype=np.float32)
    is_default = np.zeros((n, k_max), dtype=np.bool_)
    cand_mask = np.zeros((n, k_max), dtype=np.bool_)

    c_enc = data["cand_enc_idx"]
    c_dan = data["cand_danger"]
    c_hp = data["cand_hp_lost"]
    c_mhp = data["cand_max_hp"]
    c_def = data["cand_is_default"]

    for out_i, si in enumerate(state_indices):
        lo = int(ptr[si])
        hi = int(ptr[si + 1])
        m = hi - lo
        enc_ids[out_i, :m] = c_enc[lo:hi].astype(np.int64)
        dangers[out_i, :m] = c_dan[lo:hi].astype(np.float32)
        hp_lost[out_i, :m] = c_hp[lo:hi].astype(np.float32)
        max_hp[out_i, :m] = np.maximum(1.0, c_mhp[lo:hi].astype(np.float32))
        is_default[out_i, :m] = c_def[lo:hi]
        cand_mask[out_i, :m] = True

    return {
        "state_indices": state_indices,
        "char_id": data["char_id"][state_indices].astype(np.int64),
        "scalars": data["scalars"][state_indices].astype(np.float32),
        "card_ids": data["card_ids"][state_indices].astype(np.int64),
        "card_feats": data["card_feats"][state_indices].astype(np.float32),
        "card_mask": data["card_mask"][state_indices].astype(np.bool_),
        "relic_ids": data["relic_ids"][state_indices].astype(np.int64),
        "relic_feats": data["relic_feats"][state_indices].astype(np.float32),
        "relic_mask": data["relic_mask"][state_indices].astype(np.bool_),
        "run_uid": data["run_uid"][state_indices].astype(np.int64),
        "act_index": data["act_index"][state_indices].astype(np.int64),
        "act_floor": data["act_floor"][state_indices].astype(np.int64),
        "cursor": data["cursor"][state_indices].astype(np.int64),
        "enc_ids": enc_ids,
        "dangers": dangers,
        "hp_lost": hp_lost,
        "max_hp": max_hp,
        "is_default": is_default,
        "cand_mask": cand_mask,
    }


def compute_matchup_loss(
    d_pred: torch.Tensor,
    d_true: torch.Tensor,
    cand_mask: torch.Tensor,
    rank_weight: float = 0.65,
    rank_temp: float = 0.08,
    min_pair_gap: float = 0.02,
) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor]:
    """Combined Huber danger calibration loss + margin-weighted pairwise logistic ranking loss."""
    # 1. Huber danger loss over valid candidates
    mask_f = cand_mask.to(d_pred.dtype)
    huber_el = F.smooth_l1_loss(d_pred, d_true, reduction="none", beta=0.25) * mask_f
    huber_loss = huber_el.sum() / mask_f.sum().clamp_min(1.0)

    # 2. Pairwise ranking loss over all (j, k) in same state where d_true[j] - d_true[k] > min_pair_gap
    diff_true = d_true.unsqueeze(2) - d_true.unsqueeze(1)  # [B, K, K]
    diff_pred = d_pred.unsqueeze(2) - d_pred.unsqueeze(1)  # [B, K, K]
    pair_valid = (
        cand_mask.unsqueeze(2)
        & cand_mask.unsqueeze(1)
        & (diff_true > min_pair_gap)
    )
    pair_w = (diff_true / 0.15).clamp(min=0.2, max=2.5) * pair_valid.to(d_pred.dtype)
    pair_el = F.softplus(-diff_pred / rank_temp) * pair_w
    rank_loss = pair_el.sum() / pair_w.sum().clamp_min(1.0)

    total = huber_loss + rank_weight * rank_loss
    return total, huber_loss, rank_loss


@torch.inference_mode()
def evaluate_matchup(model: AmbushMatchupNet, split: dict[str, Any], device: str, batch_size: int = 512) -> dict[str, float]:
    model.eval()
    n = len(split["char_id"])
    all_preds = np.zeros_like(split["dangers"])

    for lo in range(0, n, batch_size):
        hi = min(n, lo + batch_size)
        z_s = model.encode_state(
            torch.from_numpy(split["char_id"][lo:hi]).to(device),
            torch.from_numpy(split["scalars"][lo:hi]).to(device),
            torch.from_numpy(split["card_ids"][lo:hi]).to(device),
            torch.from_numpy(split["card_feats"][lo:hi]).to(device),
            torch.from_numpy(split["card_mask"][lo:hi]).to(device),
            torch.from_numpy(split["relic_ids"][lo:hi]).to(device),
            torch.from_numpy(split["relic_feats"][lo:hi]).to(device),
            torch.from_numpy(split["relic_mask"][lo:hi]).to(device),
        )
        preds = model.score_encounters(z_s, torch.from_numpy(split["enc_ids"][lo:hi]).to(device))
        all_preds[lo:hi] = preds.cpu().numpy()

    d_true = split["dangers"]
    mask = split["cand_mask"]
    hp = split["hp_lost"]
    is_def = split["is_default"]

    valid_pred = all_preds[mask]
    valid_true = d_true[mask]
    err = valid_pred - valid_true
    mae = float(np.mean(np.abs(err)))
    rmse = float(np.sqrt(np.mean(err ** 2)))
    bias = float(np.mean(err))
    corr = float(np.corrcoef(valid_pred, valid_true)[0, 1]) if len(valid_pred) > 2 else 0.0

    # Pairwise ranking accuracy & Top-1 capture across states
    pair_correct_02 = 0
    pair_total_02 = 0
    pair_correct_05 = 0
    pair_total_05 = 0

    def_danger_sum = 0.0
    rnd_danger_sum = 0.0
    model_danger_sum = 0.0
    oracle_danger_sum = 0.0

    def_hp_sum = 0.0
    rnd_hp_sum = 0.0
    model_hp_sum = 0.0
    oracle_hp_sum = 0.0
    n_valid_states = 0

    for i in range(n):
        m = int(mask[i].sum())
        if m < 2:
            continue
        dt = d_true[i, :m]
        dp = all_preds[i, :m]
        hi_hp = hp[i, :m]
        idef = is_def[i, :m]

        for a in range(m):
            for b in range(a + 1, m):
                gap = abs(float(dt[a] - dt[b]))
                if gap > 0.02:
                    pair_total_02 += 1
                    if (dt[a] > dt[b] and dp[a] > dp[b]) or (dt[b] > dt[a] and dp[b] > dp[a]):
                        pair_correct_02 += 1
                if gap > 0.05:
                    pair_total_05 += 1
                    if (dt[a] > dt[b] and dp[a] > dp[b]) or (dt[b] > dt[a] and dp[b] > dp[a]):
                        pair_correct_05 += 1

        # Compare ambush candidates (non-default) vs default
        def_idxs = np.where(idef)[0]
        non_def = np.where(~idef)[0]
        if len(def_idxs) == 0 or len(non_def) == 0:
            continue
        n_valid_states += 1
        d_idx = int(def_idxs[0])
        best_pred_idx = int(non_def[np.argmax(dp[non_def])])
        best_true_idx = int(non_def[np.argmax(dt[non_def])])

        def_danger_sum += float(dt[d_idx])
        rnd_danger_sum += float(np.mean(dt[non_def]))
        model_danger_sum += float(dt[best_pred_idx])
        oracle_danger_sum += float(dt[best_true_idx])

        def_hp_sum += float(hi_hp[d_idx])
        rnd_hp_sum += float(np.mean(hi_hp[non_def]))
        model_hp_sum += float(hi_hp[best_pred_idx])
        oracle_hp_sum += float(hi_hp[best_true_idx])

    denom = max(1, n_valid_states)
    return {
        "mae_danger": mae,
        "rmse_danger": rmse,
        "bias_danger": bias,
        "pearson_r": corr,
        "pair_acc_02_pct": 100.0 * pair_correct_02 / max(1, pair_total_02),
        "pair_acc_05_pct": 100.0 * pair_correct_05 / max(1, pair_total_05),
        "mean_default_danger": def_danger_sum / denom,
        "mean_random_danger": rnd_danger_sum / denom,
        "mean_model_top1_danger": model_danger_sum / denom,
        "mean_oracle_top1_danger": oracle_danger_sum / denom,
        "mean_default_hp": def_hp_sum / denom,
        "mean_random_hp": rnd_hp_sum / denom,
        "mean_model_top1_hp": model_hp_sum / denom,
        "mean_oracle_top1_hp": oracle_hp_sum / denom,
        "n_pairs_02": pair_total_02,
        "n_pairs_05": pair_total_05,
    }


@torch.inference_mode()
def build_dp_hold_dataset(
    model: AmbushMatchupNet,
    split: dict[str, Any],
    device: str,
    batch_size: int = 512,
) -> dict[str, np.ndarray]:
    """Compute exact per-Act DP optimal stopping targets `tau_DP(t, q)` over calibrated `best_adv`."""
    model.eval()
    n = len(split["char_id"])
    z_all = np.zeros((n, model.cfg.state_dim), dtype=np.float32)
    best_advs = np.zeros(n, dtype=np.float32)

    for lo in range(0, n, batch_size):
        hi = min(n, lo + batch_size)
        z_s = model.encode_state(
            torch.from_numpy(split["char_id"][lo:hi]).to(device),
            torch.from_numpy(split["scalars"][lo:hi]).to(device),
            torch.from_numpy(split["card_ids"][lo:hi]).to(device),
            torch.from_numpy(split["card_feats"][lo:hi]).to(device),
            torch.from_numpy(split["card_mask"][lo:hi]).to(device),
            torch.from_numpy(split["relic_ids"][lo:hi]).to(device),
            torch.from_numpy(split["relic_feats"][lo:hi]).to(device),
            torch.from_numpy(split["relic_mask"][lo:hi]).to(device),
        )
        preds = model.score_encounters(z_s, torch.from_numpy(split["enc_ids"][lo:hi]).to(device)).cpu().numpy()
        z_all[lo:hi] = z_s.cpu().numpy()

        for j in range(hi - lo):
            gi = lo + j
            m = int(split["cand_mask"][gi].sum())
            idef = split["is_default"][gi, :m]
            def_i = np.where(idef)[0]
            non_i = np.where(~idef)[0]
            if len(def_i) > 0 and len(non_i) > 0:
                adv = float(np.max(preds[j, non_i]) - preds[j, def_i[0]])
                best_advs[gi] = max(0.0, adv)

    # Group by (run_uid, act_index)
    groups: dict[tuple[int, int], list[int]] = defaultdict(list)
    for i in range(n):
        groups[(int(split["run_uid"][i]), int(split["act_index"][i]))].append(i)

    out_z: list[np.ndarray] = []
    out_q_norm: list[float] = []
    out_f_norm: list[float] = []
    out_tau: list[float] = []

    for _key, idxs in groups.items():
        # Sort chronologically along the Act
        idxs.sort(key=lambda idx: (int(split["cursor"][idx]), int(split["act_floor"][idx])))
        T = len(idxs)
        cursors = [int(split["cursor"][idx]) for idx in idxs]
        gains = [float(best_advs[idx]) if best_advs[idx] >= MARGIN_MIN else 0.0 for idx in idxs]

        # Precompute next eligible index after firing at t (cooldown: cursor[t'] - cursor[t] >= 2)
        next_after = [T] * T
        for t in range(T):
            for t2 in range(t + 1, T):
                if cursors[t2] - cursors[t] >= COOLDOWN_NORMAL_COMBATS:
                    next_after[t] = t2
                    break

        # V[t][q] = max total advantage from step t..T-1 with q charges remaining (Markov in q in {1, 2, 3})
        max_q = 3
        V = [[0.0] * (max_q + 1) for _ in range(T + 1)]
        for t in range(T - 1, -1, -1):
            nxt = next_after[t]
            for q in range(1, max_q + 1):
                v_hold = V[t + 1][q]
                v_fire = gains[t] + V[nxt][q - 1]
                V[t][q] = max(v_hold, v_fire)

                tau_dp = max(0.0, v_hold - V[nxt][q - 1])
                si = idxs[t]
                out_z.append(z_all[si])
                out_q_norm.append(float(q) / 3.0)
                out_f_norm.append(float(split["scalars"][si, 6]))
                out_tau.append(tau_dp)

    return {
        "z_s": np.stack(out_z, axis=0) if out_z else np.zeros((0, model.cfg.state_dim), dtype=np.float32),
        "q_norm": np.array(out_q_norm, dtype=np.float32),
        "f_norm": np.array(out_f_norm, dtype=np.float32),
        "tau": np.array(out_tau, dtype=np.float32),
    }


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dataset", type=str, default=str(AMBUSH_DIR / "matchup_dataset.npz"))
    ap.add_argument("--epochs-matchup", type=int, default=35)
    ap.add_argument("--epochs-hold", type=int, default=60)
    ap.add_argument("--batch-size", type=int, default=256)
    ap.add_argument("--lr", type=float, default=1.5e-3)
    ap.add_argument("--weight-decay", type=float, default=1e-3)
    ap.add_argument("--seed", type=int, default=42)
    args = ap.parse_args()

    t_start = time.perf_counter()
    torch.manual_seed(args.seed)
    np.random.seed(args.seed)

    device = "cuda:0" if torch.cuda.is_available() else "cpu"
    ds_path = pathlib.Path(args.dataset)
    data = load_dataset(ds_path)
    n_states = len(data["char_id"])
    n_combats = int(data["cand_ptr"][-1])

    # 90/10 group split by run_uid (zero leakage across runs)
    unique_runs = np.unique(data["run_uid"])
    rng = np.random.default_rng(args.seed)
    perm_runs = rng.permutation(unique_runs)
    n_val_runs = max(1, int(round(0.10 * len(perm_runs))))
    val_run_set = set(int(x) for x in perm_runs[:n_val_runs])

    train_idx = np.array([i for i in range(n_states) if int(data["run_uid"][i]) not in val_run_set], dtype=np.int64)
    val_idx = np.array([i for i in range(n_states) if int(data["run_uid"][i]) in val_run_set], dtype=np.int64)

    train_split = build_padded_states(data, train_idx)
    val_split = build_padded_states(data, val_idx)

    cfg = AmbushNetConfig()
    model = AmbushMatchupNet(cfg).to(device)
    n_params = count_parameters(model)
    print(
        f"[Train] Device={device} | Params={n_params:,} | "
        f"States={n_states} (train={len(train_idx)}, val={len(val_idx)}) | "
        f"Combats={n_combats} | UniqueRuns={len(unique_runs)}",
        flush=True,
    )

    # ------------------------------------------------------------------
    # Phase 1: Matchup Danger + Pairwise Ranking Head
    # ------------------------------------------------------------------
    opt = torch.optim.AdamW(model.parameters(), lr=args.lr, weight_decay=args.weight_decay)
    sched = torch.optim.lr_scheduler.CosineAnnealingLR(opt, T_max=args.epochs_matchup, eta_min=1e-4)

    best_val_score = -1e9
    best_state_dict = None
    best_val_metrics: dict[str, float] = {}
    n_tr = len(train_idx)

    quota_choices = np.array([1.0 / 3.0, 0.5, 2.0 / 3.0, 1.0], dtype=np.float32)

    for epoch in range(1, args.epochs_matchup + 1):
        model.train()
        order = rng.permutation(n_tr)
        tr_loss_sum = 0.0
        tr_huber_sum = 0.0
        tr_rank_sum = 0.0
        n_batches = 0

        for lo in range(0, n_tr, args.batch_size):
            bidx = order[lo : lo + args.batch_size]
            scal_b = train_split["scalars"][bidx].copy()
            # Randomize quota_rem / max_quota so d_hat(s, e) stays strictly quota-invariant
            scal_b[:, 5] = rng.choice(quota_choices, size=len(bidx))

            z_s = model.encode_state(
                torch.from_numpy(train_split["char_id"][bidx]).to(device),
                torch.from_numpy(scal_b).to(device),
                torch.from_numpy(train_split["card_ids"][bidx]).to(device),
                torch.from_numpy(train_split["card_feats"][bidx]).to(device),
                torch.from_numpy(train_split["card_mask"][bidx]).to(device),
                torch.from_numpy(train_split["relic_ids"][bidx]).to(device),
                torch.from_numpy(train_split["relic_feats"][bidx]).to(device),
                torch.from_numpy(train_split["relic_mask"][bidx]).to(device),
            )
            d_pred = model.score_encounters(z_s, torch.from_numpy(train_split["enc_ids"][bidx]).to(device))
            d_true = torch.from_numpy(train_split["dangers"][bidx]).to(device)
            cmask = torch.from_numpy(train_split["cand_mask"][bidx]).to(device)

            loss, h_loss, r_loss = compute_matchup_loss(d_pred, d_true, cmask)
            opt.zero_grad(set_to_none=True)
            loss.backward()
            torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0)
            opt.step()

            tr_loss_sum += float(loss.item())
            tr_huber_sum += float(h_loss.item())
            tr_rank_sum += float(r_loss.item())
            n_batches += 1

        sched.step()
        val_m = evaluate_matchup(model, val_split, device)
        # Composite selection score: prioritize pairwise accuracy + top1 HP gain - Huber error
        score = val_m["pair_acc_02_pct"] + 25.0 * (val_m["mean_model_top1_danger"] - val_m["mean_default_danger"]) - 40.0 * val_m["mae_danger"]
        if score > best_val_score:
            best_val_score = score
            best_state_dict = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}
            best_val_metrics = val_m

        if epoch == 1 or epoch % 5 == 0 or epoch == args.epochs_matchup:
            print(
                f"  [P1 ep {epoch:02d}/{args.epochs_matchup}] "
                f"tr_loss={tr_loss_sum / n_batches:.4f} (huber={tr_huber_sum / n_batches:.4f}, rank={tr_rank_sum / n_batches:.4f}) | "
                f"val_pair02={val_m['pair_acc_02_pct']:.2f}% pair05={val_m['pair_acc_05_pct']:.2f}% | "
                f"val_mae={val_m['mae_danger']:.4f} r={val_m['pearson_r']:.3f} | "
                f"val_HP: def={val_m['mean_default_hp']:.2f} rnd={val_m['mean_random_hp']:.2f} "
                f"model={val_m['mean_model_top1_hp']:.2f} oracle={val_m['mean_oracle_top1_hp']:.2f}",
                flush=True,
            )

    assert best_state_dict is not None
    model.load_state_dict(best_state_dict, strict=True)
    model.to(device)

    # ------------------------------------------------------------------
    # Phase 2: Learned HOLD Opportunity-Cost Head (Per-Act DP Optimal Stopping)
    # ------------------------------------------------------------------
    tr_hold = build_dp_hold_dataset(model, train_split, device)
    va_hold = build_dp_hold_dataset(model, val_split, device)

    hold_params = list(model.hold_fc1.parameters()) + list(model.hold_fc2.parameters())
    opt_hold = torch.optim.AdamW(hold_params, lr=3e-3, weight_decay=1e-4)
    sched_hold = torch.optim.lr_scheduler.CosineAnnealingLR(opt_hold, T_max=args.epochs_hold, eta_min=2e-4)
    n_h = len(tr_hold["tau"])
    best_hold_mae = 1e9
    best_hold_sd = None

    for ep in range(1, args.epochs_hold + 1):
        model.train()
        order = rng.permutation(n_h)
        for lo in range(0, n_h, 256):
            bidx = order[lo : lo + 256]
            zb = torch.from_numpy(tr_hold["z_s"][bidx]).to(device)
            qb = torch.from_numpy(tr_hold["q_norm"][bidx]).to(device)
            fb = torch.from_numpy(tr_hold["f_norm"][bidx]).to(device)
            tb = torch.from_numpy(tr_hold["tau"][bidx]).to(device)
            pred_tau = model.predict_hold_tau(zb, qb, fb)
            loss_h = F.smooth_l1_loss(pred_tau, tb, beta=0.05)
            opt_hold.zero_grad(set_to_none=True)
            loss_h.backward()
            torch.nn.utils.clip_grad_norm_(hold_params, 2.0)
            opt_hold.step()
        sched_hold.step()

        model.eval()
        with torch.inference_mode():
            vz = torch.from_numpy(va_hold["z_s"]).to(device)
            vq = torch.from_numpy(va_hold["q_norm"]).to(device)
            vf = torch.from_numpy(va_hold["f_norm"]).to(device)
            vt = va_hold["tau"]
            vp = model.predict_hold_tau(vz, vq, vf).cpu().numpy()
            v_mae = float(np.mean(np.abs(vp - vt)))
            v_r = float(np.corrcoef(vp, vt)[0, 1]) if len(vt) > 2 else 0.0
            if v_mae < best_hold_mae:
                best_hold_mae = v_mae
                best_hold_sd = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}

        if ep == 1 or ep % 5 == 0 or ep == args.epochs_hold:
            print(
                f"  [P2 HOLD ep {ep:02d}/{args.epochs_hold}] "
                f"val_tau_mae={v_mae:.4f} r={v_r:.3f} | "
                f"tau_mean_true={float(np.mean(vt)):.4f} pred={float(np.mean(vp)):.4f}",
                flush=True,
            )

    assert best_hold_sd is not None
    model.load_state_dict(best_hold_sd, strict=True)
    model.to(device)

    # Final verification of both heads + round-trip `.emw` export parity
    final_matchup_val = evaluate_matchup(model, val_split, device)
    with torch.inference_mode():
        vp_final = model.predict_hold_tau(
            torch.from_numpy(va_hold["z_s"]).to(device),
            torch.from_numpy(va_hold["q_norm"]).to(device),
            torch.from_numpy(va_hold["f_norm"]).to(device),
        ).cpu().numpy()
        hold_metrics = {
            "n_train_dp_samples": int(len(tr_hold["tau"])),
            "n_val_dp_samples": int(len(va_hold["tau"])),
            "val_tau_mae": float(np.mean(np.abs(vp_final - va_hold["tau"]))),
            "val_tau_r": float(np.corrcoef(vp_final, va_hold["tau"])[0, 1]) if len(va_hold["tau"]) > 2 else 0.0,
            "val_tau_mean_true": float(np.mean(va_hold["tau"])),
            "val_tau_mean_pred": float(np.mean(vp_final)),
        }

    ckpt_path = AMBUSH_DIR / "ambush_ckpt.pt"
    torch.save(
        {
            "cfg": cfg.to_dict(),
            "model_state_dict": {k: v.detach().cpu() for k, v in model.state_dict().items()},
            "val_matchup": final_matchup_val,
            "val_hold": hold_metrics,
        },
        ckpt_path,
    )

    emw_path = AMBUSH_DIR / "ambush_v0_1_0.emw"
    emw_info = export_ambush_emw(model, emw_path)
    assert emw_info["size_bytes"] < 512 * 1024, f".emw too large: {emw_info['size_kb']:.1f} KB"

    # Verify exact round-trip load from .emw
    reloaded, _hdr = load_ambush_emw(emw_path, device=device)
    rt_val = evaluate_matchup(reloaded, val_split, device)
    assert abs(rt_val["pair_acc_02_pct"] - final_matchup_val["pair_acc_02_pct"]) < 1e-6

    train_wall_s = time.perf_counter() - t_start
    metrics = {
        "n_params": n_params,
        "train_wall_s": train_wall_s,
        "dataset": {
            "path": str(ds_path),
            "n_states": n_states,
            "n_train_states": int(len(train_idx)),
            "n_val_states": int(len(val_idx)),
            "n_labeled_combats": n_combats,
            "n_unique_runs": int(len(unique_runs)),
        },
        "emw": emw_info,
        "val_matchup": final_matchup_val,
        "val_hold": hold_metrics,
    }
    metrics_path = AMBUSH_DIR / "train_ambush_metrics.json"
    metrics_path.write_text(json.dumps(metrics, indent=2) + "\n", encoding="utf-8")

    print(
        f"[Train DONE] {train_wall_s:.1f}s | {n_params:,} params | "
        f"EMW={emw_info['size_kb']:.1f} KB | "
        f"Val PairAcc(>0.02)={final_matchup_val['pair_acc_02_pct']:.2f}% "
        f"(>0.05)={final_matchup_val['pair_acc_05_pct']:.2f}% | "
        f"Val Top1 HP={final_matchup_val['mean_model_top1_hp']:.2f} "
        f"(vs Default={final_matchup_val['mean_default_hp']:.2f}, Random={final_matchup_val['mean_random_hp']:.2f}, "
        f"Oracle={final_matchup_val['mean_oracle_top1_hp']:.2f}) | "
        f"Val HOLD MAE={hold_metrics['val_tau_mae']:.4f} (r={hold_metrics['val_tau_r']:.3f})",
        flush=True,
    )


if __name__ == "__main__":
    main()

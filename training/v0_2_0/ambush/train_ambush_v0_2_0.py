"""Unified Normal + Elite `AmbushMatchupNetV2` Trainer & `EMAMB2` Exporter (v0.2.0).

Two-phase training on RTX 3050:
  Phase 1 (Unified Normal + Elite Matchup Danger + Pairwise Ranking):
    - 90/10 group split by `run_uid` (zero leakage between train and val runs).
    - Randomizes `scalars[:, 5]` (`quota_rem / max_quota`) for strict quota invariance.
    - Upweights Elite states (`--elite-weight 2.0`) to balance rarer Elite rooms.
    - Reports overall, Normal-only, and Elite-only validation metrics.
  Phase 2 (Separate Calibrated `tau_hold` Heads):
    - Freezes state encoder + matchup head.
    - Trains `hold_normal` via per-Act backward DP optimal stopping on Normal rooms.
    - Trains `hold_elite` via per-Run backward DP optimal stopping (`max_q=1`) on Elite rooms.
  Export:
    - Exports `runs/enemiesmind_v0_2_0/ambush/ambush_v0_2_0.emw` (`EMAMB2`, `< 400 KB` FP32).
    - Benchmarks single-state CPU latency (`< 0.25 ms` target).
    - Saves full metrics + exact input feature dims + `EMAMB2` binary schema summary to
      `runs/enemiesmind_v0_2_0/ambush/train_ambush_v0_2_0_metrics.json`.
"""

from __future__ import annotations

import argparse
import json
import pathlib
import sys
import time
from collections import defaultdict
from typing import Any

AMBUSH_V2_DIR = pathlib.Path(r"D:\SlayTheSpireMind_Sim\runs\enemiesmind_v0_2_0\ambush")
if str(AMBUSH_V2_DIR) not in sys.path:
    sys.path.insert(0, str(AMBUSH_V2_DIR))

import numpy as np
import torch
import torch.nn.functional as F

from ambush_common_v0_2_0 import (
    COOLDOWN_NORMAL_COMBATS,
    ELITE_MARGIN_MIN_BY_ACT,
    MARGIN_MIN,
    ROOM_KIND_ELITE,
    ROOM_KIND_NORMAL,
    AmbushMatchupNetV2,
    AmbushNetV2Config,
    count_parameters,
    export_ambush_emw_v2,
    get_input_schema_summary,
    load_ambush_emw_v2,
)


def load_dataset(path: pathlib.Path) -> dict[str, np.ndarray]:
    with np.load(path) as z:
        return {k: z[k] for k in z.files}


def build_padded_states(data: dict[str, np.ndarray], state_indices: np.ndarray) -> dict[str, Any]:
    """Build padded `[N, K_max]` candidate tensors for fast batched GPU training & eval."""
    ptr = data["cand_ptr"]
    counts = ptr[state_indices + 1] - ptr[state_indices] if len(state_indices) > 0 else np.array([1])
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
        "room_kind": data["room_kind"][state_indices].astype(np.int64),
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
        "total_floor": data["total_floor"][state_indices].astype(np.int64),
        "cursor": data["cursor"][state_indices].astype(np.int64),
        "enc_ids": enc_ids,
        "dangers": dangers,
        "hp_lost": hp_lost,
        "max_hp": max_hp,
        "is_default": is_default,
        "cand_mask": cand_mask,
    }


def compute_matchup_loss_v2(
    d_pred: torch.Tensor,
    d_true: torch.Tensor,
    cand_mask: torch.Tensor,
    room_kind: torch.Tensor,
    elite_weight: float = 2.0,
    rank_weight: float = 0.65,
    rank_temp: float = 0.08,
    min_pair_gap: float = 0.02,
) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor]:
    """Room-weighted Huber danger calibration loss + margin-weighted pairwise logistic ranking loss."""
    row_w = torch.where(room_kind == ROOM_KIND_ELITE, float(elite_weight), 1.0).to(d_pred.dtype)  # [B]

    mask_f = cand_mask.to(d_pred.dtype) * row_w.unsqueeze(1)
    huber_el = F.smooth_l1_loss(d_pred, d_true, reduction="none", beta=0.25) * mask_f
    huber_loss = huber_el.sum() / mask_f.sum().clamp_min(1.0)

    diff_true = d_true.unsqueeze(2) - d_true.unsqueeze(1)
    diff_pred = d_pred.unsqueeze(2) - d_pred.unsqueeze(1)
    pair_valid = (
        cand_mask.unsqueeze(2)
        & cand_mask.unsqueeze(1)
        & (diff_true > min_pair_gap)
    )
    pair_w = (diff_true / 0.15).clamp(min=0.2, max=2.5) * pair_valid.to(d_pred.dtype) * row_w.view(-1, 1, 1)
    pair_el = F.softplus(-diff_pred / rank_temp) * pair_w
    rank_loss = pair_el.sum() / pair_w.sum().clamp_min(1.0)

    total = huber_loss + rank_weight * rank_loss
    return total, huber_loss, rank_loss


def _summarize_matchup_subset(
    all_preds: np.ndarray,
    split: dict[str, Any],
    row_mask: np.ndarray,
) -> dict[str, float]:
    idxs = np.where(row_mask)[0]
    if len(idxs) == 0:
        return {
            "n_states": 0,
            "mae_danger": 0.0,
            "rmse_danger": 0.0,
            "bias_danger": 0.0,
            "pearson_r": 0.0,
            "pair_acc_02_pct": 0.0,
            "pair_acc_05_pct": 0.0,
            "mean_default_danger": 0.0,
            "mean_random_danger": 0.0,
            "mean_model_top1_danger": 0.0,
            "mean_oracle_top1_danger": 0.0,
            "mean_default_hp": 0.0,
            "mean_random_hp": 0.0,
            "mean_model_top1_hp": 0.0,
            "mean_oracle_top1_hp": 0.0,
            "n_pairs_02": 0,
            "n_pairs_05": 0,
        }

    d_true = split["dangers"][idxs]
    preds = all_preds[idxs]
    mask = split["cand_mask"][idxs]
    hp = split["hp_lost"][idxs]
    is_def = split["is_default"][idxs]

    valid_pred = preds[mask]
    valid_true = d_true[mask]
    err = valid_pred - valid_true
    mae = float(np.mean(np.abs(err)))
    rmse = float(np.sqrt(np.mean(err ** 2)))
    bias = float(np.mean(err))
    if len(valid_pred) > 2 and np.std(valid_pred) > 1e-8 and np.std(valid_true) > 1e-8:
        corr = float(np.corrcoef(valid_pred, valid_true)[0, 1])
    else:
        corr = 0.0

    pair_correct_02 = pair_total_02 = 0
    pair_correct_05 = pair_total_05 = 0
    def_danger_sum = rnd_danger_sum = model_danger_sum = oracle_danger_sum = 0.0
    def_hp_sum = rnd_hp_sum = model_hp_sum = oracle_hp_sum = 0.0
    n_valid_states = 0

    for i in range(len(idxs)):
        m = int(mask[i].sum())
        if m < 2:
            continue
        dt = d_true[i, :m]
        dp = preds[i, :m]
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
        "n_states": int(len(idxs)),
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
        "n_pairs_02": int(pair_total_02),
        "n_pairs_05": int(pair_total_05),
    }


@torch.inference_mode()
def evaluate_matchup_v2(
    model: AmbushMatchupNetV2,
    split: dict[str, Any],
    device: str,
    batch_size: int = 512,
) -> tuple[dict[str, float], dict[str, float], dict[str, float]]:
    """Return `(all_metrics, normal_metrics, elite_metrics)`."""
    model.eval()
    n = len(split["char_id"])
    all_preds = np.zeros_like(split["dangers"])

    for lo in range(0, n, batch_size):
        hi = min(n, lo + batch_size)
        rk = torch.from_numpy(split["room_kind"][lo:hi]).to(device)
        z_s = model.encode_state(
            torch.from_numpy(split["char_id"][lo:hi]).to(device),
            rk,
            torch.from_numpy(split["scalars"][lo:hi]).to(device),
            torch.from_numpy(split["card_ids"][lo:hi]).to(device),
            torch.from_numpy(split["card_feats"][lo:hi]).to(device),
            torch.from_numpy(split["card_mask"][lo:hi]).to(device),
            torch.from_numpy(split["relic_ids"][lo:hi]).to(device),
            torch.from_numpy(split["relic_feats"][lo:hi]).to(device),
            torch.from_numpy(split["relic_mask"][lo:hi]).to(device),
        )
        preds = model.score_encounters(z_s, rk, torch.from_numpy(split["enc_ids"][lo:hi]).to(device))
        all_preds[lo:hi] = preds.cpu().numpy()

    rk_np = split["room_kind"]
    m_all = _summarize_matchup_subset(all_preds, split, np.ones(n, dtype=np.bool_))
    m_norm = _summarize_matchup_subset(all_preds, split, rk_np == ROOM_KIND_NORMAL)
    m_elite = _summarize_matchup_subset(all_preds, split, rk_np == ROOM_KIND_ELITE)
    return m_all, m_norm, m_elite


@torch.inference_mode()
def build_dp_hold_datasets_v2(
    model: AmbushMatchupNetV2,
    split: dict[str, Any],
    device: str,
    batch_size: int = 512,
) -> tuple[dict[str, np.ndarray], dict[str, np.ndarray]]:
    """Compute separate DP optimal stopping targets for Normal (per-Act, q=1..3) and Elite (per-Run, q=1)."""
    model.eval()
    n = len(split["char_id"])
    z_all = np.zeros((n, model.cfg.state_dim), dtype=np.float32)
    best_advs = np.zeros(n, dtype=np.float32)

    for lo in range(0, n, batch_size):
        hi = min(n, lo + batch_size)
        rk = torch.from_numpy(split["room_kind"][lo:hi]).to(device)
        z_s = model.encode_state(
            torch.from_numpy(split["char_id"][lo:hi]).to(device),
            rk,
            torch.from_numpy(split["scalars"][lo:hi]).to(device),
            torch.from_numpy(split["card_ids"][lo:hi]).to(device),
            torch.from_numpy(split["card_feats"][lo:hi]).to(device),
            torch.from_numpy(split["card_mask"][lo:hi]).to(device),
            torch.from_numpy(split["relic_ids"][lo:hi]).to(device),
            torch.from_numpy(split["relic_feats"][lo:hi]).to(device),
            torch.from_numpy(split["relic_mask"][lo:hi]).to(device),
        )
        preds = model.score_encounters(z_s, rk, torch.from_numpy(split["enc_ids"][lo:hi]).to(device)).cpu().numpy()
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

    # 1. Normal rooms: per-(run_uid, act_index) DP with max_q = 3 and cooldown = 2
    norm_groups: dict[tuple[int, int], list[int]] = defaultdict(list)
    elite_groups: dict[int, list[int]] = defaultdict(list)
    for i in range(n):
        if int(split["room_kind"][i]) == ROOM_KIND_NORMAL:
            norm_groups[(int(split["run_uid"][i]), int(split["act_index"][i]))].append(i)
        else:
            elite_groups[int(split["run_uid"][i])].append(i)

    nz, nq, nf, nt = [], [], [], []
    for _key, idxs in norm_groups.items():
        idxs.sort(key=lambda idx: (int(split["cursor"][idx]), int(split["act_floor"][idx])))
        T = len(idxs)
        cursors = [int(split["cursor"][idx]) for idx in idxs]
        gains = [float(best_advs[idx]) if best_advs[idx] >= MARGIN_MIN else 0.0 for idx in idxs]

        next_after = [T] * T
        for t in range(T):
            for t2 in range(t + 1, T):
                if cursors[t2] - cursors[t] >= COOLDOWN_NORMAL_COMBATS:
                    next_after[t] = t2
                    break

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
                nz.append(z_all[si])
                nq.append(float(q) / 3.0)
                nf.append(float(split["scalars"][si, 6]))
                nt.append(tau_dp)

    # 2. Elite rooms: per-run DP with max_q = 1 (1x Elite Trump Card per entire run!)
    ez, eq, ef, et = [], [], [], []
    for _ruid, idxs in elite_groups.items():
        idxs.sort(key=lambda idx: (int(split["act_index"][idx]), int(split["total_floor"][idx]), int(split["cursor"][idx])))
        T = len(idxs)
        gains = []
        for idx in idxs:
            act_i = int(split["act_index"][idx])
            m_min = ELITE_MARGIN_MIN_BY_ACT.get(act_i, 0.14)
            gains.append(float(best_advs[idx]) if best_advs[idx] >= m_min else 0.0)

        V_e = [0.0] * (T + 1)
        for t in range(T - 1, -1, -1):
            v_hold = V_e[t + 1]
            v_fire = gains[t]
            V_e[t] = max(v_hold, v_fire)
            tau_dp = max(0.0, v_hold)
            si = idxs[t]
            ez.append(z_all[si])
            eq.append(1.0)
            ef.append(float(split["scalars"][si, 12]))
            et.append(tau_dp)

    def _pack(zs: list[np.ndarray], qs: list[float], fs: list[float], ts: list[float]) -> dict[str, np.ndarray]:
        return {
            "z_s": np.stack(zs, axis=0) if zs else np.zeros((0, model.cfg.state_dim), dtype=np.float32),
            "q_norm": np.array(qs, dtype=np.float32),
            "f_norm": np.array(fs, dtype=np.float32),
            "tau": np.array(ts, dtype=np.float32),
        }

    return _pack(nz, nq, nf, nt), _pack(ez, eq, ef, et)


def _train_hold_head(
    model: AmbushMatchupNetV2,
    head_params: list[torch.nn.Parameter],
    tr_hold: dict[str, np.ndarray],
    va_hold: dict[str, np.ndarray],
    room_kind: int,
    epochs: int,
    device: str,
    rng: np.random.Generator,
    tag: str,
) -> dict[str, float]:
    n_h = len(tr_hold["tau"])
    if n_h == 0:
        return {
            "n_train_dp_samples": 0,
            "n_val_dp_samples": int(len(va_hold["tau"])),
            "val_tau_mae": 0.0,
            "val_tau_r": 0.0,
            "val_tau_mean_true": 0.0,
            "val_tau_mean_pred": 0.0,
        }

    opt_hold = torch.optim.AdamW(head_params, lr=3e-3, weight_decay=1e-4)
    sched_hold = torch.optim.lr_scheduler.CosineAnnealingLR(opt_hold, T_max=max(1, epochs), eta_min=2e-4)
    eval_src = va_hold if len(va_hold["tau"]) > 0 else tr_hold

    best_mae = 1e9
    best_sd = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}

    for ep in range(1, epochs + 1):
        model.train()
        order = rng.permutation(n_h)
        for lo in range(0, n_h, 256):
            bidx = order[lo : lo + 256]
            zb = torch.from_numpy(tr_hold["z_s"][bidx]).to(device)
            qb = torch.from_numpy(tr_hold["q_norm"][bidx]).to(device)
            fb = torch.from_numpy(tr_hold["f_norm"][bidx]).to(device)
            tb = torch.from_numpy(tr_hold["tau"][bidx]).to(device)
            pred_tau = model.predict_hold_tau(zb, qb, fb, room_kind=room_kind)
            loss_h = F.smooth_l1_loss(pred_tau, tb, beta=0.05)
            opt_hold.zero_grad(set_to_none=True)
            loss_h.backward()
            torch.nn.utils.clip_grad_norm_(head_params, 2.0)
            opt_hold.step()
        sched_hold.step()

        model.eval()
        with torch.inference_mode():
            vp = model.predict_hold_tau(
                torch.from_numpy(eval_src["z_s"]).to(device),
                torch.from_numpy(eval_src["q_norm"]).to(device),
                torch.from_numpy(eval_src["f_norm"]).to(device),
                room_kind=room_kind,
            ).cpu().numpy()
            vt = eval_src["tau"]
            v_mae = float(np.mean(np.abs(vp - vt)))
            if v_mae < best_mae:
                best_mae = v_mae
                best_sd = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}

        if ep == 1 or ep % 10 == 0 or ep == epochs:
            v_r = (
                float(np.corrcoef(vp, vt)[0, 1])
                if len(vt) > 2 and np.std(vp) > 1e-8 and np.std(vt) > 1e-8
                else 0.0
            )
            print(
                f"  [P2 HOLD-{tag} ep {ep:02d}/{epochs}] val_tau_mae={v_mae:.4f} r={v_r:.3f} | "
                f"mean_true={float(np.mean(vt)):.4f} pred={float(np.mean(vp)):.4f}",
                flush=True,
            )

    model.load_state_dict(best_sd, strict=True)
    model.to(device)
    model.eval()
    with torch.inference_mode():
        vp_final = model.predict_hold_tau(
            torch.from_numpy(eval_src["z_s"]).to(device),
            torch.from_numpy(eval_src["q_norm"]).to(device),
            torch.from_numpy(eval_src["f_norm"]).to(device),
            room_kind=room_kind,
        ).cpu().numpy()
        vt_final = eval_src["tau"]
        v_r = (
            float(np.corrcoef(vp_final, vt_final)[0, 1])
            if len(vt_final) > 2 and np.std(vp_final) > 1e-8 and np.std(vt_final) > 1e-8
            else 0.0
        )
    return {
        "n_train_dp_samples": int(n_h),
        "n_val_dp_samples": int(len(va_hold["tau"])),
        "val_tau_mae": float(np.mean(np.abs(vp_final - vt_final))),
        "val_tau_r": v_r,
        "val_tau_mean_true": float(np.mean(vt_final)),
        "val_tau_mean_pred": float(np.mean(vp_final)),
    }


@torch.inference_mode()
def benchmark_cpu_latency_ms(model: AmbushMatchupNetV2, n_iters: int = 200) -> float:
    m = model.eval().cpu()
    c = m.cfg
    char_t = torch.zeros(1, dtype=torch.long)
    rk_t = torch.zeros(1, dtype=torch.long)
    scal_t = torch.zeros(1, c.scalar_dim, dtype=torch.float32)
    cids_t = torch.ones(1, 64, dtype=torch.long)
    cfts_t = torch.zeros(1, 64, c.card_feat_dim, dtype=torch.float32)
    cmsk_t = torch.ones(1, 64, dtype=torch.bool)
    rids_t = torch.ones(1, 16, dtype=torch.long)
    rfts_t = torch.zeros(1, 16, c.relic_feat_dim, dtype=torch.float32)
    rmsk_t = torch.ones(1, 16, dtype=torch.bool)
    eids_t = torch.tensor([[1, 2, 3, 4, 5, 6]], dtype=torch.long)
    q_t = torch.tensor([1.0], dtype=torch.float32)
    f_t = torch.tensor([0.5], dtype=torch.float32)

    for _ in range(20):
        z = m.encode_state(char_t, rk_t, scal_t, cids_t, cfts_t, cmsk_t, rids_t, rfts_t, rmsk_t)
        _ = m.score_encounters(z, rk_t, eids_t)
        _ = m.predict_hold_tau(z, q_t, f_t, room_kind=ROOM_KIND_NORMAL)

    t0 = time.perf_counter()
    for _ in range(n_iters):
        z = m.encode_state(char_t, rk_t, scal_t, cids_t, cfts_t, cmsk_t, rids_t, rfts_t, rmsk_t)
        _ = m.score_encounters(z, rk_t, eids_t)
        _ = m.predict_hold_tau(z, q_t, f_t, room_kind=ROOM_KIND_NORMAL)
    return 1000.0 * (time.perf_counter() - t0) / float(n_iters)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dataset", type=str, default=str(AMBUSH_V2_DIR / "matchup_dataset_v0_2_0.npz"))
    ap.add_argument("--epochs", type=int, default=0, help="Override both matchup & hold epochs (for smoke tests)")
    ap.add_argument("--epochs-matchup", type=int, default=35)
    ap.add_argument("--epochs-hold", type=int, default=60)
    ap.add_argument("--batch-size", type=int, default=256)
    ap.add_argument("--lr", type=float, default=1.5e-3)
    ap.add_argument("--weight-decay", type=float, default=1e-3)
    ap.add_argument("--elite-weight", type=float, default=2.0)
    ap.add_argument("--seed", type=int, default=42)
    ap.add_argument("--out-emw", type=str, default=str(AMBUSH_V2_DIR / "ambush_v0_2_0.emw"))
    args = ap.parse_args()

    ep_matchup = args.epochs if args.epochs > 0 else args.epochs_matchup
    ep_hold = args.epochs if args.epochs > 0 else args.epochs_hold

    t_start = time.perf_counter()
    torch.manual_seed(args.seed)
    np.random.seed(args.seed)

    device = "cuda:0" if torch.cuda.is_available() else "cpu"
    ds_path = pathlib.Path(args.dataset)
    data = load_dataset(ds_path)
    n_states = len(data["char_id"])
    n_combats = int(data["cand_ptr"][-1])
    n_norm = int((data["room_kind"] == ROOM_KIND_NORMAL).sum())
    n_elite = int((data["room_kind"] == ROOM_KIND_ELITE).sum())

    # 90/10 group split by run_uid (graceful fallback for tiny smoke datasets)
    unique_runs = np.unique(data["run_uid"])
    rng = np.random.default_rng(args.seed)
    if len(unique_runs) >= 2:
        perm_runs = rng.permutation(unique_runs)
        n_val_runs = max(1, int(round(0.10 * len(perm_runs))))
        val_run_set = set(int(x) for x in perm_runs[:n_val_runs])
        train_idx = np.array([i for i in range(n_states) if int(data["run_uid"][i]) not in val_run_set], dtype=np.int64)
        val_idx = np.array([i for i in range(n_states) if int(data["run_uid"][i]) in val_run_set], dtype=np.int64)
    else:
        perm_s = rng.permutation(n_states)
        split_at = max(1, int(0.8 * n_states))
        train_idx = perm_s[:split_at]
        val_idx = perm_s[split_at:] if split_at < n_states else perm_s[:1]

    train_split = build_padded_states(data, train_idx)
    val_split = build_padded_states(data, val_idx)

    cfg = AmbushNetV2Config()
    model = AmbushMatchupNetV2(cfg).to(device)
    n_params = count_parameters(model)
    print(
        f"[Train v0.2.0] Device={device} | Params={n_params:,} | "
        f"States={n_states} (norm={n_norm}, elite={n_elite}; train={len(train_idx)}, val={len(val_idx)}) | "
        f"Combats={n_combats} | UniqueRuns={len(unique_runs)}",
        flush=True,
    )

    # ------------------------------------------------------------------
    # Phase 1: Unified Normal + Elite Matchup Danger + Pairwise Ranking
    # ------------------------------------------------------------------
    opt = torch.optim.AdamW(model.parameters(), lr=args.lr, weight_decay=args.weight_decay)
    sched = torch.optim.lr_scheduler.CosineAnnealingLR(opt, T_max=max(1, ep_matchup), eta_min=1e-4)

    best_val_score = -1e9
    best_state_dict = None
    n_tr = len(train_idx)
    quota_choices = np.array([1.0 / 3.0, 0.5, 2.0 / 3.0, 1.0], dtype=np.float32)

    for epoch in range(1, ep_matchup + 1):
        model.train()
        order = rng.permutation(n_tr)
        tr_loss_sum = tr_huber_sum = tr_rank_sum = 0.0
        n_batches = 0

        for lo in range(0, n_tr, args.batch_size):
            bidx = order[lo : lo + args.batch_size]
            scal_b = train_split["scalars"][bidx].copy()
            scal_b[:, 5] = rng.choice(quota_choices, size=len(bidx))

            rk_b = torch.from_numpy(train_split["room_kind"][bidx]).to(device)
            z_s = model.encode_state(
                torch.from_numpy(train_split["char_id"][bidx]).to(device),
                rk_b,
                torch.from_numpy(scal_b).to(device),
                torch.from_numpy(train_split["card_ids"][bidx]).to(device),
                torch.from_numpy(train_split["card_feats"][bidx]).to(device),
                torch.from_numpy(train_split["card_mask"][bidx]).to(device),
                torch.from_numpy(train_split["relic_ids"][bidx]).to(device),
                torch.from_numpy(train_split["relic_feats"][bidx]).to(device),
                torch.from_numpy(train_split["relic_mask"][bidx]).to(device),
            )
            d_pred = model.score_encounters(z_s, rk_b, torch.from_numpy(train_split["enc_ids"][bidx]).to(device))
            d_true = torch.from_numpy(train_split["dangers"][bidx]).to(device)
            cmask = torch.from_numpy(train_split["cand_mask"][bidx]).to(device)

            loss, h_loss, r_loss = compute_matchup_loss_v2(
                d_pred, d_true, cmask, rk_b, elite_weight=args.elite_weight
            )
            opt.zero_grad(set_to_none=True)
            loss.backward()
            torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0)
            opt.step()

            tr_loss_sum += float(loss.item())
            tr_huber_sum += float(h_loss.item())
            tr_rank_sum += float(r_loss.item())
            n_batches += 1

        sched.step()
        val_all, val_norm, val_elite = evaluate_matchup_v2(model, val_split, device)
        score = (
            val_all["pair_acc_02_pct"]
            + 25.0 * (val_all["mean_model_top1_danger"] - val_all["mean_default_danger"])
            - 40.0 * val_all["mae_danger"]
        )
        if score > best_val_score or best_state_dict is None:
            best_val_score = score
            best_state_dict = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}

        if epoch == 1 or epoch % 5 == 0 or epoch == ep_matchup:
            print(
                f"  [P1 ep {epoch:02d}/{ep_matchup}] loss={tr_loss_sum / max(1, n_batches):.4f} "
                f"(huber={tr_huber_sum / max(1, n_batches):.4f}, rank={tr_rank_sum / max(1, n_batches):.4f}) | "
                f"val_all_p02={val_all['pair_acc_02_pct']:.1f}% mae={val_all['mae_danger']:.4f} | "
                f"norm_p02={val_norm['pair_acc_02_pct']:.1f}% (n={val_norm['n_states']}) | "
                f"elite_p02={val_elite['pair_acc_02_pct']:.1f}% (n={val_elite['n_states']})",
                flush=True,
            )

    assert best_state_dict is not None
    model.load_state_dict(best_state_dict, strict=True)
    model.to(device)

    # ------------------------------------------------------------------
    # Phase 2: Separate Calibrated HOLD Heads (Normal per-Act + Elite per-Run)
    # ------------------------------------------------------------------
    tr_hold_norm, tr_hold_elite = build_dp_hold_datasets_v2(model, train_split, device)
    va_hold_norm, va_hold_elite = build_dp_hold_datasets_v2(model, val_split, device)

    hold_norm_metrics = _train_hold_head(
        model,
        list(model.hold_normal_fc1.parameters()) + list(model.hold_normal_fc2.parameters()),
        tr_hold_norm,
        va_hold_norm,
        ROOM_KIND_NORMAL,
        ep_hold,
        device,
        rng,
        tag="NORM",
    )
    hold_elite_metrics = _train_hold_head(
        model,
        list(model.hold_elite_fc1.parameters()) + list(model.hold_elite_fc2.parameters()),
        tr_hold_elite,
        va_hold_elite,
        ROOM_KIND_ELITE,
        ep_hold,
        device,
        rng,
        tag="ELITE",
    )

    final_all, final_norm, final_elite = evaluate_matchup_v2(model, val_split, device)

    ckpt_path = AMBUSH_V2_DIR / "ambush_v0_2_0_ckpt.pt"
    torch.save(
        {
            "cfg": cfg.to_dict(),
            "model_state_dict": {k: v.detach().cpu() for k, v in model.state_dict().items()},
            "val_matchup_all": final_all,
            "val_matchup_normal": final_norm,
            "val_matchup_elite": final_elite,
            "val_hold_normal": hold_norm_metrics,
            "val_hold_elite": hold_elite_metrics,
        },
        ckpt_path,
    )

    emw_path = pathlib.Path(args.out_emw)
    emw_info = export_ambush_emw_v2(model, emw_path)
    assert emw_info["size_bytes"] < 400 * 1024, f".emw exceeds 400 KB: {emw_info['size_kb']:.1f} KB"

    reloaded, _hdr = load_ambush_emw_v2(emw_path, device=device)
    rt_all, _, _ = evaluate_matchup_v2(reloaded, val_split, device)
    assert abs(rt_all["pair_acc_02_pct"] - final_all["pair_acc_02_pct"]) < 1e-6

    cpu_lat_ms = benchmark_cpu_latency_ms(reloaded, n_iters=200)

    train_wall_s = time.perf_counter() - t_start
    metrics = {
        "version": "0.2.0",
        "n_params": n_params,
        "train_wall_s": train_wall_s,
        "cpu_latency_ms": cpu_lat_ms,
        "dataset": {
            "path": str(ds_path),
            "n_states": n_states,
            "n_normal_states": n_norm,
            "n_elite_states": n_elite,
            "n_train_states": int(len(train_idx)),
            "n_val_states": int(len(val_idx)),
            "n_labeled_combats": n_combats,
            "n_unique_runs": int(len(unique_runs)),
        },
        "input_schema": get_input_schema_summary(cfg),
        "emw": emw_info,
        "val_matchup_all": final_all,
        "val_matchup_normal": final_norm,
        "val_matchup_elite": final_elite,
        "val_hold_normal": hold_norm_metrics,
        "val_hold_elite": hold_elite_metrics,
    }
    metrics_path = AMBUSH_V2_DIR / "train_ambush_v0_2_0_metrics.json"
    metrics_path.write_text(json.dumps(metrics, indent=2) + "\n", encoding="utf-8")

    print(
        f"[Train v0.2.0 DONE] {train_wall_s:.1f}s | {n_params:,} params | "
        f"EMAMB2={emw_info['size_kb']:.1f} KB | CPU={cpu_lat_ms:.3f} ms | "
        f"Val All p02={final_all['pair_acc_02_pct']:.1f}% | Norm p02={final_norm['pair_acc_02_pct']:.1f}% | "
        f"Elite p02={final_elite['pair_acc_02_pct']:.1f}% | "
        f"HOLD MAE norm={hold_norm_metrics['val_tau_mae']:.4f} elite={hold_elite_metrics['val_tau_mae']:.4f}",
        flush=True,
    )


if __name__ == "__main__":
    main()

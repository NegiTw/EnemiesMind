"""EnemiesMind v0.2.0 — Boss-Weighted Clipped Masked PPO Trainer + Held-Out Evaluator.

Upgrades over v0.1.0 (`stage1c/train_ppo.py`):
  1. `obs_encoder_v2.py` + `EnemiesMindNetV2` (~1.02M params, FairIntelMemory ON) exposing
     deciding monster's own Fair Cycle-Bag state and public Status/Curse deck pollution.
  2. Boss-Weighted PPO (`Boss = 2.5x`, `Elite = 1.5x`, `Normal = 1.0x`), normalized per
     minibatch (`w_norm = w / mean(w)`) so effective learning rate stays identical to v0.1.0.
  3. 100% natural 4-profile split macro/combat temperature opponent pool (`allchar.e2ew` only;
     `ic_60m_ema0996.e2ew` strictly UNSEEN).
  4. Per-Act & per-Room-Type sample counts and kill rates logged in `train_metrics.jsonl`
     and `eval_history.jsonl`.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import pathlib
import random
import sys
import time
from typing import Any

V020_DIR = pathlib.Path(__file__).resolve().parent
if str(V020_DIR) not in sys.path:
    sys.path.insert(0, str(V020_DIR))

import numpy as np
import torch
import torch.nn as nn

from env_pool_v2 import (
    CHARACTERS,
    EnemiesMindWorkerPoolV2,
    ROOM_WEIGHT_BY_NAME,
    WEIGHTS_PATH,
    load_allchar_e2ew,
)
from model_v2 import EnemiesMindConfigV2, EnemiesMindNetV2
from obs_encoder_v2 import OBS_KEYS, enemy_obs_to_torch


def str2bool(v: str | bool) -> bool:
    if isinstance(v, bool):
        return v
    s = v.strip().lower()
    if s in ("true", "1", "yes", "y", "on"):
        return True
    if s in ("false", "0", "no", "n", "off"):
        return False
    raise argparse.ArgumentTypeError(f"Boolean value expected, got {v!r}")


def set_global_seed(seed: int) -> None:
    random.seed(seed)
    np.random.seed(seed)
    torch.manual_seed(seed)
    if torch.cuda.is_available():
        torch.cuda.manual_seed_all(seed)


def compute_explained_variance(y_pred: np.ndarray, y_true: np.ndarray) -> float:
    var_y = float(np.var(y_true))
    if var_y < 1e-12:
        return 0.0
    return float(1.0 - np.var(y_true - y_pred) / var_y)


def ppo_update_v2(
    model: EnemiesMindNetV2,
    optimizer: torch.optim.Optimizer,
    rollout: dict[str, Any],
    *,
    device: str = "cuda:0",
    epochs: int = 4,
    minibatch_size: int = 1024,
    clip_eps: float = 0.2,
    vf_coef: float = 0.5,
    ent_coef: float = 0.02,
    max_grad_norm: float = 0.5,
) -> dict[str, float]:
    """Run room-weighted clipped Masked PPO update epochs over one rollout batch.

    Per-decision weights (`Boss=2.5`, `Elite=1.5`, `Normal=1.0`) are normalized per
    minibatch (`mb_w_norm = mb_w / mb_w.mean()`) so effective LR matches v0.1.0.
    """
    model.train()
    t0 = time.perf_counter()

    obs_gpu = enemy_obs_to_torch(rollout["obs"], device, non_blocking=True)
    actions_gpu = torch.from_numpy(rollout["actions"]).to(device, non_blocking=True)
    old_logps_gpu = torch.from_numpy(rollout["logps"]).to(device, non_blocking=True)
    old_values_gpu = torch.from_numpy(rollout["values"]).to(device, non_blocking=True)
    returns_gpu = torch.from_numpy(rollout["returns"]).to(device, non_blocking=True)
    advs_gpu = torch.from_numpy(rollout["advantages"]).to(device, non_blocking=True)
    weights_gpu = torch.from_numpy(rollout["room_weights"]).to(device, non_blocking=True)

    N = int(actions_gpu.shape[0])
    # Room-weighted advantage normalization (exact zero weighted mean & unit weighted std)
    w_sum = weights_gpu.sum().clamp(min=1e-8)
    adv_mean = (weights_gpu * advs_gpu).sum() / w_sum
    adv_var = (weights_gpu * (advs_gpu - adv_mean).pow(2)).sum() / w_sum
    advs_norm = (advs_gpu - adv_mean) / (torch.sqrt(adv_var.clamp(min=1e-12)) + 1e-8)

    pg_losses: list[float] = []
    v_losses: list[float] = []
    entropies: list[float] = []
    approx_kls: list[float] = []
    clip_fracs: list[float] = []
    grad_norms: list[float] = []

    mb = min(minibatch_size, N)
    for _epoch in range(epochs):
        perm = torch.randperm(N, device=device)
        for start in range(0, N, mb):
            idx = perm[start : start + mb]
            mb_obs = {k: obs_gpu[k][idx] for k in OBS_KEYS}
            mb_act = actions_gpu[idx]
            mb_old_logp = old_logps_gpu[idx]
            mb_old_val = old_values_gpu[idx]
            mb_ret = returns_gpu[idx]
            mb_adv = advs_norm[idx]
            mb_w = weights_gpu[idx]

            # Normalize per minibatch so mean(mb_w_norm) == 1.0 (identical effective LR)
            mb_w_norm = mb_w / mb_w.mean().clamp(min=1e-8)

            _, new_logp, entropy, new_val = model.get_action_and_value(mb_obs, action=mb_act)

            log_ratio = new_logp - mb_old_logp
            ratio = torch.exp(log_ratio)

            with torch.no_grad():
                approx_kl = ((ratio - 1.0) - log_ratio).mean()
                clip_frac = ((ratio - 1.0).abs() > clip_eps).float().mean()

            pg_loss1 = -mb_adv * ratio
            pg_loss2 = -mb_adv * torch.clamp(ratio, 1.0 - clip_eps, 1.0 + clip_eps)
            pg_loss = (mb_w_norm * torch.max(pg_loss1, pg_loss2)).mean()

            # Clipped value loss with per-minibatch normalized room weights
            v_pred_clipped = mb_old_val + torch.clamp(new_val - mb_old_val, -clip_eps, clip_eps)
            v_loss_unclipped = (new_val - mb_ret).pow(2)
            v_loss_clipped = (v_pred_clipped - mb_ret).pow(2)
            v_loss = 0.5 * (mb_w_norm * torch.max(v_loss_unclipped, v_loss_clipped)).mean()

            ent_weighted = (mb_w_norm * entropy).mean()
            loss = pg_loss + vf_coef * v_loss - ent_coef * ent_weighted

            if not torch.isfinite(loss):
                raise RuntimeError(
                    f"Non-finite PPO loss detected! pg={pg_loss.item()}, v={v_loss.item()}, ent={ent_weighted.item()}"
                )

            optimizer.zero_grad(set_to_none=True)
            loss.backward()
            gn = nn.utils.clip_grad_norm_(model.parameters(), max_grad_norm)
            optimizer.step()

            pg_losses.append(float(pg_loss.item()))
            v_losses.append(float(v_loss.item()))
            entropies.append(float(entropy.mean().item()))
            approx_kls.append(float(approx_kl.item()))
            clip_fracs.append(float(clip_frac.item()))
            grad_norms.append(float(gn.item()))

    ev = compute_explained_variance(rollout["values"], rollout["returns"])
    return {
        "policy_loss": float(np.mean(pg_losses)),
        "value_loss": float(np.mean(v_losses)),
        "entropy": float(np.mean(entropies)),
        "approx_kl": float(np.mean(approx_kls)),
        "clip_frac": float(np.mean(clip_fracs)),
        "grad_norm": float(np.mean(grad_norms)),
        "explained_variance": ev,
        "update_s": time.perf_counter() - t0,
    }


def save_checkpoint(
    path: pathlib.Path,
    model: EnemiesMindNetV2,
    optimizer: torch.optim.Optimizer,
    *,
    iteration: int,
    total_enemy_decisions: int,
    best_eval_key: tuple[float, float] | None,
    extra: dict[str, Any] | None = None,
) -> None:
    payload = {
        "version": "v0.2.0",
        "cfg": model.cfg.to_dict(),
        "model_state": model.state_dict(),
        "optimizer_state": optimizer.state_dict(),
        "iteration": iteration,
        "total_enemy_decisions": total_enemy_decisions,
        "best_eval_key": best_eval_key,
        "extra": extra or {},
    }
    tmp = path.with_suffix(".pt.tmp")
    torch.save(payload, tmp)
    tmp.replace(path)


def is_better_eval(
    eval_summary: dict[str, Any],
    best_key: tuple[float, float] | None,
) -> tuple[bool, tuple[float, float]]:
    """Select best checkpoint strictly by lowest held-out allchar WR%, tie-broken by highest HP lost/cbt."""
    ov = eval_summary["overall"]
    key = (float(ov["win_rate_pct"]), -float(ov["mean_hp_lost_per_combat"]))
    if best_key is None or key < best_key:
        return True, key
    return False, best_key


def append_jsonl(path: pathlib.Path, record: dict[str, Any]) -> None:
    with path.open("a", encoding="utf-8") as f:
        f.write(json.dumps(record) + "\n")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="EnemiesMind v0.2.0 Boss-Weighted Masked PPO Trainer")
    p.add_argument("--total-enemy-decisions", type=int, default=1_000_000)
    p.add_argument("--rollout-steps", type=int, default=8192)
    p.add_argument("--eval-every", type=int, default=250_000)
    p.add_argument("--eval-n-per-char", type=int, default=100)
    p.add_argument("--use-fair-intel", type=str2bool, default=True)
    p.add_argument("--resume", type=str, default="")
    p.add_argument("--save-dir", type=str, default=str(V020_DIR))

    p.add_argument("--max-open", type=int, default=128)
    p.add_argument("--n-workers", type=int, default=8)
    p.add_argument("--lr", type=float, default=3e-4)
    p.add_argument("--lr-schedule", type=str, choices=("cosine", "linear", "constant"), default="cosine")
    p.add_argument("--min-lr", type=float, default=3e-5)
    p.add_argument("--epochs", type=int, default=4)
    p.add_argument("--minibatch", type=int, default=1024)
    p.add_argument("--clip-eps", type=float, default=0.2)
    p.add_argument("--vf-coef", type=float, default=0.5)
    p.add_argument("--ent-coef", type=float, default=0.02)
    p.add_argument("--max-grad-norm", type=float, default=0.5)
    p.add_argument("--seed", type=int, default=2027)
    p.add_argument("--eval-at-end", type=str2bool, default=True)
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> None:
    args = parse_args(argv)
    save_dir = pathlib.Path(args.save_dir)
    save_dir.mkdir(parents=True, exist_ok=True)
    train_log = save_dir / "train_metrics.jsonl"
    eval_log = save_dir / "eval_history.jsonl"

    set_global_seed(args.seed)
    device = "cuda:0"
    gpu_name = torch.cuda.get_device_name(0)
    n_workers = min(args.n_workers, max(1, (os.cpu_count() or 8) - 2))

    cfg = EnemiesMindConfigV2(use_fair_intel=bool(args.use_fair_intel))
    model = EnemiesMindNetV2(cfg).to(device)
    optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, eps=1e-5, weight_decay=1e-4)

    iteration = 0
    total_edec = 0
    best_eval_key: tuple[float, float] | None = None

    if args.resume:
        ckpt = torch.load(args.resume, map_location=device, weights_only=False)
        cfg = EnemiesMindConfigV2.from_dict(ckpt["cfg"])
        model = EnemiesMindNetV2(cfg).to(device)
        model.load_state_dict(ckpt["model_state"])
        optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, eps=1e-5, weight_decay=1e-4)
        if "optimizer_state" in ckpt:
            optimizer.load_state_dict(ckpt["optimizer_state"])
        iteration = int(ckpt.get("iteration", 0))
        total_edec = int(ckpt.get("total_enemy_decisions", 0))
        best_eval_key = tuple(ckpt["best_eval_key"]) if ckpt.get("best_eval_key") is not None else None
        print(f"Resumed from {args.resume} at iter={iteration}, total_enemy_decisions={total_edec}")

    n_params = model.count_parameters()
    print(
        f"=== EnemiesMind v0.2.0 Boss-Weighted Masked PPO ===\n"
        f"  GPU: {gpu_name} | PyTorch {torch.__version__} | Workers: {n_workers} | max_open: {args.max_open}\n"
        f"  Model params: {n_params:,} | use_fair_intel={cfg.use_fair_intel} | "
        f"Room weights: {ROOM_WEIGHT_BY_NAME}\n"
        f"  Target enemy decisions: {args.total_enemy_decisions:,} | rollout_steps={args.rollout_steps} "
        f"| eval_every={args.eval_every:,} (N={args.eval_n_per_char * 5})\n"
        f"  Save dir: {save_dir}",
        flush=True,
    )

    allchar_model, _allchar_info = load_allchar_e2ew(WEIGHTS_PATH, device=device)
    pool = EnemiesMindWorkerPoolV2(n_workers=n_workers, use_fair_intel=cfg.use_fair_intel)
    pool.seed_train_rng(args.seed + 1337 + iteration)

    torch.cuda.reset_peak_memory_stats(device)
    t_run_start = time.perf_counter()

    next_eval_at = (
        ((total_edec // args.eval_every) + 1) * args.eval_every
        if args.eval_every > 0
        else args.total_enemy_decisions + 1
    )
    last_evaluated_edec = -1
    recent_updates: list[dict[str, float]] = []

    try:
        while total_edec < args.total_enemy_decisions:
            iteration += 1
            progress = min(1.0, total_edec / max(1, args.total_enemy_decisions))
            if args.lr_schedule == "cosine":
                cur_lr = args.min_lr + 0.5 * (args.lr - args.min_lr) * (1.0 + math.cos(math.pi * progress))
            elif args.lr_schedule == "linear":
                cur_lr = args.min_lr + (args.lr - args.min_lr) * (1.0 - progress)
            else:
                cur_lr = args.lr
            for pg in optimizer.param_groups:
                pg["lr"] = cur_lr

            rollout = pool.collect_rollout(
                model,
                allchar_model,
                rollout_steps=args.rollout_steps,
                max_open=args.max_open,
                device=device,
            )
            upd = ppo_update_v2(
                model,
                optimizer,
                rollout,
                device=device,
                epochs=args.epochs,
                minibatch_size=args.minibatch,
                clip_eps=args.clip_eps,
                vf_coef=args.vf_coef,
                ent_coef=args.ent_coef,
                max_grad_norm=args.max_grad_norm,
            )
            recent_updates.append(upd)
            if len(recent_updates) > 10:
                recent_updates.pop(0)

            rs = rollout["stats"]
            total_edec += int(rs["n_transitions"])
            elapsed_s = time.perf_counter() - t_run_start
            peak_vram_gib = torch.cuda.max_memory_allocated(device) / (1024 ** 3)

            rec = {
                "iteration": iteration,
                "total_enemy_decisions": total_edec,
                "elapsed_s": round(elapsed_s, 2),
                "lr": cur_lr,
                "peak_vram_gib": round(peak_vram_gib, 4),
                "rollout": rs,
                "update": upd,
            }
            append_jsonl(train_log, rec)

            rsc = rs["room_sample_counts"]
            rkr = rs["room_kill_rate_pct"]
            print(
                f"[iter {iteration:4d} | edec {total_edec:7d}/{args.total_enemy_decisions}] "
                f"edec/s={rs['enemy_dec_per_s']:6.1f} runs/s={rs['runs_per_s']:.2f} | "
                f"cbt_r={rs['mean_combat_reward']:+.3f} tr_WR={rs['train_win_rate_pct']:4.1f}% "
                f"B/E/N={rsc['Boss']}/{rsc['Elite']}/{rsc['Normal']} "
                f"Bkill={rkr['Boss']:4.1f}% Ekill={rkr['Elite']:4.1f}% err={rs['train_errors']} | "
                f"kl={upd['approx_kl']:.4f} ent={upd['entropy']:.3f} ev={upd['explained_variance']:+.3f} | "
                f"vram={peak_vram_gib:.3f}G",
                flush=True,
            )

            save_checkpoint(
                save_dir / "latest.pt",
                model,
                optimizer,
                iteration=iteration,
                total_enemy_decisions=total_edec,
                best_eval_key=best_eval_key,
                extra={"elapsed_s": elapsed_s, "peak_vram_gib": peak_vram_gib},
            )

            should_eval = (args.eval_every > 0 and total_edec >= next_eval_at) or (
                args.eval_at_end and total_edec >= args.total_enemy_decisions and last_evaluated_edec != total_edec
            )
            if should_eval:
                milestone_label = next_eval_at if total_edec >= next_eval_at else total_edec
                print(
                    f"\n--- Held-Out Eval @ {total_edec:,} enemy decisions "
                    f"(N={args.eval_n_per_char * 5}, greedy vs greedy) ---",
                    flush=True,
                )
                ev_res = pool.run_eval(
                    model,
                    allchar_model,
                    n_per_char=args.eval_n_per_char,
                    max_open=args.max_open,
                    device=device,
                )
                peak_vram_gib = torch.cuda.max_memory_allocated(device) / (1024 ** 3)
                improved, best_eval_key = is_better_eval(ev_res, best_eval_key)
                ov = ev_res["overall"]
                recent_10 = {
                    "ev_10it": float(np.mean([u["explained_variance"] for u in recent_updates])),
                    "kl_10it": float(np.mean([u["approx_kl"] for u in recent_updates])),
                    "ent_10it": float(np.mean([u["entropy"] for u in recent_updates])),
                }
                eval_rec = {
                    "iteration": iteration,
                    "milestone": int(milestone_label),
                    "total_enemy_decisions": total_edec,
                    "elapsed_s": round(time.perf_counter() - t_run_start, 2),
                    "peak_vram_gib": round(peak_vram_gib, 4),
                    "is_best": improved,
                    "recent_10it": recent_10,
                    "eval": ev_res,
                }
                append_jsonl(eval_log, eval_rec)

                char_str = " | ".join(
                    f"{c[:2]}:{ev_res['per_char'][c]['win_rate_pct']:.0f}%"
                    for c in CHARACTERS
                    if c in ev_res["per_char"]
                )
                print(
                    f"  EVAL N={ov['n_runs']}: WR={ov['win_rate_pct']:.2f}% | Floor={ov['mean_floor']:.2f} | "
                    f"Act3+={ov['act3_plus_pct']:.1f}% | BossKill={ov['boss_kill_rate_pct']:.2f}% "
                    f"({ov['boss_kills']}/{ov['boss_combats']}) | EliteKill={ov['elite_kill_rate_pct']:.2f}% | "
                    f"HP/cbt={ov['mean_hp_lost_per_combat']:.2f} | EV10={recent_10['ev_10it']:+.3f} "
                    f"KL10={recent_10['kl_10it']:.4f} Ent10={recent_10['ent_10it']:.3f} | err={ov['errors']} | "
                    f"[{char_str}] {'*NEW BEST*' if improved else ''}\n",
                    flush=True,
                )

                if improved:
                    save_checkpoint(
                        save_dir / "best_heldout.pt",
                        model,
                        optimizer,
                        iteration=iteration,
                        total_enemy_decisions=total_edec,
                        best_eval_key=best_eval_key,
                        extra={"eval": ev_res, "recent_10it": recent_10},
                    )
                save_checkpoint(
                    save_dir / f"ckpt_{total_edec // 1000}k.pt",
                    model,
                    optimizer,
                    iteration=iteration,
                    total_enemy_decisions=total_edec,
                    best_eval_key=best_eval_key,
                    extra={"eval": ev_res, "recent_10it": recent_10},
                )
                last_evaluated_edec = total_edec
                while args.eval_every > 0 and next_eval_at <= total_edec:
                    next_eval_at += args.eval_every

        total_wall = time.perf_counter() - t_run_start
        print(
            f"=== Training Complete: {total_edec:,} enemy decisions in {total_wall:.1f}s "
            f"({total_wall/60:.2f} min), peak_vram={torch.cuda.max_memory_allocated(device)/(1024**3):.3f} GiB ===",
            flush=True,
        )
    finally:
        pool.close()


if __name__ == "__main__":
    main()

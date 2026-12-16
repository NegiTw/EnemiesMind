"""Round 1A (`enemiesmindv0.1.0` Counter-Adapt Check) PPO + KL-Anchor Trainer.

Fine-tunes a copy of `runs/enemiesmind_v0_1_0/weights/allchar.e2ew` (`allchar_adapted`)
against frozen `runs/enemiesmind_v0_1_0/stage1c/best_heldout.pt` on 100% natural
Floor 1 -> Act 3 runs across all 5 characters, using:
  - 3 iterations of critic warmup (policy trunk frozen, updating only `value.*` & `priv_id_gain`)
  - Full policy + critic PPO + exact KL-anchor `kl_coef * KL(pi || pi_ref)` over valid `opt_mask`
  - bf16 AMP + length-stratified minibatches (`update_chunk=192`) for RTX 3050 6.0 GiB VRAM
  - Held-out `N=500` evaluation (`160000000..160000099`, 100/char, greedy) at 1.0M, 2.0M, 3.0M
    against both frozen `enemiesmindv0.1.0` and `Vanilla` enemies
  - Best checkpoint export as both `.pt` and `.e2ew` (preserving original header stamps)
"""

from __future__ import annotations

import argparse
import gc
import json
import math
import os
import pathlib
import queue
import random
import sys
import threading
import time
from collections.abc import Callable, Iterable, Iterator
from typing import Any

ROUND1_DIR = pathlib.Path(__file__).resolve().parent
REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
PYCLI_PYTHON = REPO / "external" / "spire-mentor" / "sts2-pycli" / "python"
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
for _p in (str(ROUND1_DIR), str(PYCLI_PYTHON), str(STAGE1C_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

os.environ["STS2_GAME_VERSION"] = "v0.111.0"

import numpy as np
import torch
import torch.nn as nn

from ppo.e2e import algo as A
from ppo.e2e import export_wb
from ppo.e2e import net as N
from ppo.e2e import rowstore

from player_pool import (
    CHARACTERS,
    ENEMIESMIND_CKPT,
    WEIGHTS_PATH,
    PlayerCoEvoPool,
    load_allchar_e2ew_model,
    load_frozen_enemiesmind,
)

NO_BUCKETS = {
    "len_buckets": None,
    "opt_buckets": None,
    "priv_buckets": None,
    "pool_buckets": None,
    "ppool_buckets": None,
}

# Verified 0M held-out N=500 baselines from Stage 1B & Stage 1C (`stage1c_pilot_results.json`)
BASELINE_0M_EM = {
    "overall_wr_pct": 28.40,
    "per_char_wr_pct": {
        "Ironclad": 35.0,
        "Silent": 33.0,
        "Defect": 26.0,
        "Regent": 28.0,
        "Necrobinder": 20.0,
    },
    "mean_floor": 29.936,
    "act3_plus_pct": 41.2,
    "mean_hp_lost_per_combat": 12.783,
    "errors": 0,
}

BASELINE_0M_VANILLA = {
    "overall_wr_pct": 75.40,
    "per_char_wr_pct": {
        "Ironclad": 80.0,
        "Silent": 73.0,
        "Defect": 84.0,
        "Regent": 76.0,
        "Necrobinder": 64.0,
    },
    "mean_floor": 42.02,
    "act3_plus_pct": 85.4,
    "mean_hp_lost_per_combat": 9.491,
    "errors": 0,
}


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


def upload(x: np.ndarray, dev: torch.device) -> torch.Tensor:
    t = torch.from_numpy(np.ascontiguousarray(x))
    if dev.type != "cuda":
        return t.to(dev)
    return t.pin_memory().to(dev, non_blocking=True)


def prefetch_batches(make: Callable[[Any], Any], items: Iterable[Any], depth: int = 2) -> Iterator[Any]:
    """Build next micro-batches on a background CPU thread while the GPU runs."""
    out: queue.Queue[tuple[bool, Any]] = queue.Queue(maxsize=max(1, depth))
    stop = threading.Event()
    done = object()

    def run() -> None:
        try:
            for it in items:
                val = make(it)
                while not stop.is_set():
                    try:
                        out.put((True, val), timeout=0.1)
                        break
                    except queue.Full:
                        continue
                if stop.is_set():
                    return
            while not stop.is_set():
                try:
                    out.put((True, done), timeout=0.1)
                    break
                except queue.Full:
                    continue
        except BaseException as e:
            out.put((False, e))

    t = threading.Thread(target=run, name="r1-prefetch", daemon=True)
    t.start()
    try:
        while True:
            ok, x = out.get()
            if not ok:
                raise x
            if x is done:
                return
            yield x
    finally:
        stop.set()
        t.join()


def append_jsonl(path: pathlib.Path, record: dict[str, Any]) -> None:
    with path.open("a", encoding="utf-8") as f:
        f.write(json.dumps(record) + "\n")


def is_critic_param(name: str) -> bool:
    return name.startswith("value.") or name == "priv_id_gain"


def set_policy_frozen(net: N.E2ENet, frozen: bool) -> None:
    """Freeze/unfreeze policy params while keeping `value.*` & `priv_id_gain` trainable."""
    for name, p in net.named_parameters():
        if is_critic_param(name):
            p.requires_grad_(True)
        else:
            p.requires_grad_(not frozen)


def max_policy_diff(net: N.E2ENet, ref_net: N.E2ENet) -> float:
    sd_cur = net.state_dict()
    sd_ref = ref_net.state_dict()
    max_d = 0.0
    for k, v_ref in sd_ref.items():
        if is_critic_param(k):
            continue
        d = float((sd_cur[k].float() - v_ref.float()).abs().max().item())
        if d > max_d:
            max_d = d
    return max_d


def make_optimizer(
    net: N.E2ENet,
    *,
    lr_trunk: float,
    lr_value: float,
    weight_decay: float = 1e-4,
) -> torch.optim.AdamW:
    trunk_params = [p for n, p in net.named_parameters() if not is_critic_param(n)]
    value_params = [p for n, p in net.named_parameters() if is_critic_param(n)]
    assert trunk_params and value_params
    return torch.optim.AdamW(
        [
            {"params": trunk_params, "lr": lr_trunk, "name": "trunk"},
            {"params": value_params, "lr": lr_value, "name": "value"},
        ],
        weight_decay=weight_decay,
        eps=1e-5,
    )


def forward_value_only(net: N.E2ENet, tb: N.TokenBatch) -> torch.Tensor:
    """Critic-warmup forward: trunk runs under `torch.no_grad()`, updating only `value.*` & `priv_id_gain`."""
    with net._autocast(tb.cat.device, True):
        with torch.no_grad():
            x, _ = net.trunk(tb)
        e_priv = net.embed(
            tb.pcat, tb.pcont, tb.psec, tb.ppool_t, tb.ppool_ok, tb.ppool_cnt, priv=True
        )
        v_combat, v_run = net.value(x.detach(), tb.pad, e_priv, tb.ppad)
    return torch.where(tb.is_combat, v_combat, v_run)


def save_net_and_e2ew(
    net: N.E2ENet,
    orig_header: dict[str, Any],
    pt_path: pathlib.Path,
    e2ew_path: pathlib.Path | None = None,
    *,
    variant: str = "round1_adapted",
) -> dict[str, Any]:
    """Save `E2ENet` as `.pt` (preserving exact original stamps) and optionally export `.e2ew`."""
    stamps = {
        "game_version": orig_header.get("game_version", "v0.111.0"),
        "filled": list(orig_header.get("filled") or []),
        "variant": variant,
        "from_state": orig_header.get("from_state"),
    }
    net.prior_sha256 = orig_header.get("prior_sha256")
    pt_sha = N.save_checkpoint(
        pt_path,
        net,
        schema_sha256=orig_header["schema_sha256"],
        vocab_sha256=orig_header["vocab_sha256"],
        stamps=stamps,
    )
    info: dict[str, Any] = {"pt_path": str(pt_path), "pt_sha256": pt_sha}
    if e2ew_path is not None:
        exp = export_wb.export_weights(str(pt_path), str(e2ew_path))
        info["e2ew_path"] = exp["out"]
        info["e2ew_bytes"] = exp["bytes"]
        info["e2ew_sha256"] = exp["sha256"]
        info["e2ew_tensors"] = exp["tensors"]
    return info


def split_chunks(indices: list[np.ndarray], max_chunk: int) -> list[np.ndarray]:
    out: list[np.ndarray] = []
    for arr in indices:
        if len(arr) == 0:
            continue
        if len(arr) <= max_chunk:
            out.append(arr)
        else:
            n_parts = math.ceil(len(arr) / max_chunk)
            out.extend(np.array_split(arr, n_parts))
    return out


def run_iteration_update(
    net: N.E2ENet,
    ref_net: N.E2ENet,
    optimizer: torch.optim.AdamW,
    adv_norm: A.AdvNorm,
    rollout: dict[str, Any],
    *,
    device: str = "cuda:0",
    iteration: int,
    seed: int,
    critic_only: bool,
    epochs: int,
    minibatch: int,
    strata_per_mb: int,
    update_chunk: int,
    fwd_chunk: int,
    kl_coef: float,
    vf_coef: float,
    ent_combat: float,
    ent_ooc: float,
    clip_eps: float,
    dual_clip: float,
    is_clamp: float,
    grad_clip: float,
    kl_stop: float,
) -> dict[str, Any]:
    """Run pre-pass, two-chain GAE returns, and length-stratified PPO+KL (or critic-only) update."""
    dev = torch.device(device)
    table = rollout["table"]
    rows: rowstore.Chunk = rollout["rows"]
    n = len(table["run_uid"])

    nc_all = table["n_classes"]
    act_all = table["action"]
    dt_all = table["dtype"]
    comb_all = table["is_combat"]
    n_tok = table["n_tok"]
    lp_behav = table["logp_behav"]

    # ── 1. Pre-pass: values, lp_prox, lp_ref (exact), pre-update KL & Entropy ──
    t_pre0 = time.perf_counter()
    net.eval()
    ref_net.eval()

    values_np = np.zeros(n, dtype=np.float64)
    lp_prox_np = np.zeros(n, dtype=np.float32)
    max_nc = int(nc_all.max())
    lp_ref_all = np.zeros((n, max_nc), dtype=np.float32)

    pre_kl_sum = 0.0
    pre_ent_sum = 0.0
    pre_n_trained = 0
    is_trained_mask = ~table["bootstrap"]

    order_all = np.argsort(n_tok, kind="stable")
    pre_chunks = [order_all[i : i + fwd_chunk] for i in range(0, n, fwd_chunk)]

    with torch.no_grad():
        for idx, tb in prefetch_batches(
            lambda ix: (ix, N.to_batch(rowstore.take(rows, ix), dev, pin=True, **NO_BUCKETS)),
            pre_chunks,
            depth=2,
        ):
            out = net(tb, bf16=True)
            values_np[idx] = out.value.float().cpu().numpy()

            nc_t = upload(nc_all[idx], dev)
            act_t = upload(act_all[idx], dev)
            w = int(out.logits.shape[1])
            cmask = A.class_mask(nc_t, w)
            lp_cur = torch.log_softmax(out.logits.float().masked_fill(~cmask, A.NEG), dim=-1)
            lp_prox_np[idx] = lp_cur.gather(1, act_t[:, None]).squeeze(1).cpu().numpy()

            if not critic_only:
                ref_logits = ref_net.policy(tb, bf16=True)
                lp_ref = torch.log_softmax(ref_logits.float().masked_fill(~cmask, A.NEG), dim=-1)
                lp_ref_all[idx, :w] = lp_ref.cpu().numpy()

            tr_sub = upload(is_trained_mask[idx], dev)
            if bool(tr_sub.any()):
                p_safe = torch.where(cmask, lp_cur.exp(), torch.zeros_like(lp_cur))
                lp_safe = torch.where(cmask, lp_cur, torch.zeros_like(lp_cur))
                ent_r = -(p_safe * lp_safe).sum(dim=-1)
                tr_f = tr_sub.float()
                pre_ent_sum += float((ent_r * tr_f).sum().item())
                if not critic_only:
                    diff_ref = torch.where(cmask, lp_cur - lp_ref, torch.zeros_like(lp_cur))
                    kl_r = (p_safe * diff_ref).sum(dim=-1)
                    pre_kl_sum += float((kl_r * tr_f).sum().item())
                pre_n_trained += int(tr_sub.sum().item())

    prepass_s = time.perf_counter() - t_pre0
    if not np.isfinite(values_np).all():
        raise RuntimeError(f"Non-finite values in pre-pass at iter {iteration}")

    # ── 2. Exact two-chain GAE returns & per-type advantage normalization ──
    ret = A.compute_returns(table, values_np, lam_c=A.LAM_C, lam_r=A.LAM_R, hold_iters=0)
    trained_idx = np.flatnonzero(ret.trained)
    assert len(trained_idx) > 0

    if not critic_only:
        adv_np = adv_norm.update_normalize(ret.adv, dt_all, ret.pi, comb_all)
    else:
        adv_np = np.zeros(n, dtype=np.float64)

    target_np = ret.target
    ev_all = A.explained_variance(target_np, values_np, ret.trained)
    ev_combat = A.explained_variance(target_np, values_np, ret.trained & comb_all)
    ev_run = A.explained_variance(target_np, values_np, ret.trained & ~comb_all)

    # ── 3. Length-stratified minibatches (`update_chunk <= 192`) ──
    n_mb = max(1, round(len(trained_idx) / max(1, minibatch)))
    n_strata = strata_per_mb * n_mb
    strata = [trained_idx[s] for s in A.length_strata(n_tok[trained_idx], n_strata)]

    # Probe strata for per-epoch PPO KL early stopping
    probe_ids = A.probe_strata(n_strata, seed=seed, it=iteration, k=min(16, n_strata))
    probe_prox: dict[int, tuple[np.ndarray, torch.Tensor]] = {}
    if not critic_only:
        with torch.no_grad():
            for j in probe_ids:
                pidx = strata[int(j)]
                if len(pidx) == 0:
                    continue
                tb = N.to_batch(rowstore.take(rows, pidx), dev, pin=True, **NO_BUCKETS)
                probe_prox[int(j)] = (pidx, net.policy(tb, bf16=True).float())

    # ── 4. Update epochs ──
    t_upd0 = time.perf_counter()
    net.train()
    optimizer.zero_grad(set_to_none=True)

    sum_vloss = 0.0
    sum_ploss = 0.0
    sum_kl_ref = 0.0
    sum_ent = 0.0
    sum_approx_kl = 0.0
    sum_clipfrac = 0.0
    count_v = 0
    count_pi = 0
    grad_norms: list[float] = []
    probe_kls: list[float] = []
    epochs_run = 0
    steps = 0
    kl_stopped = False

    trainable_params = [p for p in net.parameters() if p.requires_grad]

    for epoch in range(epochs):
        mbs = A.epoch_minibatches(
            strata, seed=seed, it=iteration, epoch=epoch, per_mb=strata_per_mb, world=1
        )
        # Flatten micro-chunks for background CPU->GPU prefetching
        mb_plans: list[tuple[float, list[np.ndarray]]] = []
        all_chunks: list[np.ndarray] = []
        for mb in mbs:
            own_strata = [s for s in mb[0] if len(s)]
            denom = float(sum(len(s) for s in own_strata))
            if denom <= 0:
                continue
            micro_chunks = split_chunks(own_strata, update_chunk)
            mb_plans.append((denom, micro_chunks))
            all_chunks.extend(micro_chunks)

        batch_iter = prefetch_batches(
            lambda ix: N.to_batch(rowstore.take(rows, ix), dev, pin=True, **NO_BUCKETS),
            all_chunks,
            depth=2,
        )
        try:
            for denom, micro_chunks in mb_plans:
                for idx in micro_chunks:
                    tb = next(batch_iter)
                    tgt_t = upload(target_np[idx].astype(np.float32), dev)

                    if critic_only:
                        val = forward_value_only(net, tb)
                        v_sq = (val.float() - tgt_t).pow(2)
                        v_loss_sum = vf_coef * v_sq.sum()
                        loss = v_loss_sum / denom
                        if not torch.isfinite(loss):
                            raise RuntimeError(f"Non-finite critic warmup loss at iter {iteration}")
                        loss.backward()
                        sum_vloss += float(v_loss_sum.detach().item())
                        count_v += len(idx)
                    else:
                        out = net(tb, bf16=True)
                        val = out.value.float()
                        logits = out.logits.float()
                        w = int(logits.shape[1])

                        nc_t = upload(nc_all[idx], dev)
                        act_t = upload(act_all[idx], dev)
                        lpp_t = upload(lp_prox_np[idx], dev)
                        lpb_t = upload(lp_behav[idx], dev)
                        adv_t = upload(adv_np[idx].astype(np.float32), dev)
                        comb_t = upload(comb_all[idx], dev)
                        lp_ref_t = upload(lp_ref_all[idx, :w], dev)

                        cmask = A.class_mask(nc_t, w)
                        lp_all = torch.log_softmax(logits.masked_fill(~cmask, A.NEG), dim=-1)
                        lp_act = lp_all.gather(1, act_t[:, None]).squeeze(1)

                        # Clipped Dual-Clip PPO policy objective (matches algo.py)
                        d_lp = lp_act - lpp_t
                        ratio = d_lp.exp()
                        is_w = (lpp_t - lpb_t).exp().clamp(max=is_clamp)
                        s1 = ratio * adv_t
                        s2 = ratio.clamp(1.0 - clip_eps, 1.0 + clip_eps) * adv_t
                        surr = torch.min(s1, s2)
                        dual = dual_clip * adv_t
                        surr = torch.where((adv_t < 0) & (surr < dual), dual, surr)
                        pl_rows = -(is_w * surr)

                        # Exact KL(pi_theta || pi_ref) over valid opt_mask
                        p_safe = torch.where(cmask, lp_all.exp(), torch.zeros_like(lp_all))
                        diff_ref = torch.where(cmask, lp_all - lp_ref_t, torch.zeros_like(lp_all))
                        kl_ref_rows = (p_safe * diff_ref).sum(dim=-1)

                        # Entropy (raw & normalized)
                        lp_safe = torch.where(cmask, lp_all, torch.zeros_like(lp_all))
                        ent_rows = -(p_safe * lp_safe).sum(dim=-1)
                        ent_norm = (ent_rows / torch.log(nc_t.float().clamp(min=2.0))).clamp(0.0, 1.0)
                        beta = torch.where(comb_t, float(ent_combat), float(ent_ooc))
                        eb_rows = beta * ent_norm

                        # Value MSE loss
                        v_rows = vf_coef * (val - tgt_t).pow(2)

                        loss = (
                            v_rows.sum()
                            + pl_rows.sum()
                            + kl_coef * kl_ref_rows.sum()
                            - eb_rows.sum()
                        ) / denom

                        if not torch.isfinite(loss):
                            raise RuntimeError(
                                f"Non-finite PPO+KL loss at iter {iteration} epoch {epoch}: "
                                f"v={v_rows.mean().item()}, pl={pl_rows.mean().item()}, "
                                f"kl_ref={kl_ref_rows.mean().item()}"
                            )

                        loss.backward()

                        with torch.no_grad():
                            k3 = (ratio - 1.0) - d_lp
                            cf = ((ratio - 1.0).abs() > clip_eps).float()
                            sum_vloss += float(v_rows.sum().item())
                            sum_ploss += float(pl_rows.sum().item())
                            sum_kl_ref += float(kl_ref_rows.sum().item())
                            sum_ent += float(ent_rows.sum().item())
                            sum_approx_kl += float(k3.sum().item())
                            sum_clipfrac += float(cf.sum().item())
                            count_v += len(idx)
                            count_pi += len(idx)

                gn = nn.utils.clip_grad_norm_(trainable_params, grad_clip)
                if not torch.isfinite(gn):
                    raise RuntimeError(f"Non-finite gradient norm detected at iter {iteration} epoch {epoch}")
                optimizer.step()
                optimizer.zero_grad(set_to_none=True)
                grad_norms.append(float(gn.item()))
                steps += 1
        finally:
            batch_iter.close()

        epochs_run += 1

        if not critic_only and probe_prox:
            net.eval()
            ks_sum = 0.0
            kc_sum = 0.0
            with torch.no_grad():
                for pidx, lg_prox in probe_prox.values():
                    tb = N.to_batch(rowstore.take(rows, pidx), dev, pin=True, **NO_BUCKETS)
                    lg_new = net.policy(tb, bf16=True)
                    ks, kc = A.probe_kl(
                        lg_new,
                        lg_prox,
                        upload(nc_all[pidx], dev),
                        torch.ones(len(pidx), dtype=torch.bool, device=dev),
                    )
                    ks_sum += float(ks.item())
                    kc_sum += float(kc.item())
            net.train()
            pkl = ks_sum / kc_sum if kc_sum > 0 else 0.0
            probe_kls.append(pkl)
            if pkl > kl_stop:
                kl_stopped = True
                break

    update_s = time.perf_counter() - t_upd0
    return {
        "critic_only": critic_only,
        "prepass_s": prepass_s,
        "update_s": update_s,
        "epochs_run": epochs_run,
        "steps": steps,
        "kl_stopped": kl_stopped,
        "ev": float(ev_all),
        "ev_combat": float(ev_combat),
        "ev_run": float(ev_run),
        "vloss": sum_vloss / max(1, count_v),
        "ploss": sum_ploss / max(1, count_pi) if count_pi else 0.0,
        "kl_to_ref": sum_kl_ref / max(1, count_pi) if count_pi else pre_kl_sum / max(1, pre_n_trained),
        "pre_kl_to_ref": pre_kl_sum / max(1, pre_n_trained),
        "entropy": sum_ent / max(1, count_pi) if count_pi else pre_ent_sum / max(1, pre_n_trained),
        "pre_entropy": pre_ent_sum / max(1, pre_n_trained),
        "approx_kl": sum_approx_kl / max(1, count_pi) if count_pi else 0.0,
        "probe_kl": probe_kls[-1] if probe_kls else 0.0,
        "clip_frac": sum_clipfrac / max(1, count_pi) if count_pi else 0.0,
        "grad_norm_mean": float(np.mean(grad_norms)) if grad_norms else 0.0,
        "grad_norm_max": float(np.max(grad_norms)) if grad_norms else 0.0,
    }


def write_reports(
    save_dir: pathlib.Path,
    summary_data: dict[str, Any],
) -> None:
    res_json = save_dir / "round1_results.json"
    res_json.write_text(json.dumps(summary_data, indent=2), encoding="utf-8")

    tp = summary_data["throughput_vram"]
    prog = summary_data["progression"]
    vd = summary_data["verdict"]

    lines = [
        "# Round 1A (`allchar_adapted` vs Frozen `enemiesmindv0.1.0`) — Results",
        "",
        "## 1. Throughput & VRAM Summary",
        "",
        "| Metric | Value |",
        "|---|---:|",
        f"| End-to-End Throughput | `{tp['end_to_end_dec_per_s']:.1f} dec/s` |",
        f"| Collection Throughput | `{tp['collection_dec_per_s']:.1f} dec/s` |",
        f"| Peak VRAM | `{tp['peak_vram_gib']:.3f} GiB` |",
        f"| Total Wall Time | `{tp['total_wall_s']:.1f}s ({tp['total_wall_s']/60:.1f} min)` |",
        f"| Total Errors (Train + Eval) | `{tp['total_errors']}` |",
        "",
        "## 2. Progression Table (`0M Baseline / 1.0M / 2.0M / 3.0M`, Held-Out `N=500` Greedy)",
        "",
        "| Milestone | vs EM WR% | IC | SI | DE | RE | NE | vs Vanilla WR% | EV | KL_to_ref | Entropy |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for row in prog:
        pc = row["em_per_char_wr_pct"]
        ev_s = f"{row['ev']:+.3f}" if row["ev"] is not None else "—"
        kl_s = f"{row['kl_to_ref']:.4f}" if row["kl_to_ref"] is not None else "0.0000"
        ent_s = f"{row['entropy']:.3f}" if row["entropy"] is not None else "—"
        lines.append(
            f"| {row['label']} | **{row['em_wr_pct']:.2f}%** | "
            f"{pc['Ironclad']:.0f}% | {pc['Silent']:.0f}% | {pc['Defect']:.0f}% | "
            f"{pc['Regent']:.0f}% | {pc['Necrobinder']:.0f}% | "
            f"**{row['vanilla_wr_pct']:.2f}%** | {ev_s} | {kl_s} | {ent_s} |"
        )

    lines.extend(
        [
            "",
            "## 3. Panel Gate Verdict",
            "",
            f"- **Gate Criteria:** `>= +10pp` vs `enemiesmindv0.1.0` (`>= 38.40%` WR) AND `Vanilla WR >= 70.00%`.",
            f"- **Best Milestone:** `{vd['best_milestone']}` — **{vd['best_em_wr_pct']:.2f}%** vs `enemiesmindv0.1.0` "
            f"(`{vd['delta_em_pp']:+.2f}pp` vs `28.40%` baseline), **{vd['best_vanilla_wr_pct']:.2f}%** vs `Vanilla` "
            f"(`{vd['delta_vanilla_pp']:+.2f}pp` vs `75.40%` baseline).",
            f"- **Verdict:** **{vd['status']}** — {vd['reason']}",
            "",
        ]
    )

    (save_dir / "round1_summary.md").write_text("\n".join(lines), encoding="utf-8")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Round 1A allchar_adapted PPO+KL Trainer")
    p.add_argument("--save-dir", type=str, default=str(ROUND1_DIR))
    p.add_argument("--mode", type=str, choices=("smoke", "full"), default="full")
    p.add_argument("--warmup-iters", type=int, default=3)
    p.add_argument("--total-decisions", type=int, default=3_000_000)
    p.add_argument("--iter-decisions", type=int, default=50_000)
    p.add_argument("--eval-milestones", type=str, default="1000000,2000000,3000000")
    p.add_argument("--eval-n-per-char", type=int, default=100)
    p.add_argument("--max-open", type=int, default=128)
    p.add_argument("--n-workers", type=int, default=8)
    p.add_argument("--minibatch", type=int, default=3072)
    p.add_argument("--strata-per-mb", type=int, default=16)
    p.add_argument("--warmup-minibatch", type=int, default=1536)
    p.add_argument("--warmup-strata-per-mb", type=int, default=8)
    p.add_argument("--warmup-lr-value", type=float, default=5e-4)
    p.add_argument("--update-chunk", type=int, default=192)
    p.add_argument("--fwd-chunk", type=int, default=512)
    p.add_argument("--warmup-epochs", type=int, default=4)
    p.add_argument("--epochs", type=int, default=2)
    p.add_argument("--lr-trunk", type=float, default=6e-5)
    p.add_argument("--min-lr-trunk", type=float, default=1.5e-5)
    p.add_argument("--lr-value", type=float, default=3e-4)
    p.add_argument("--min-lr-value", type=float, default=1e-4)
    p.add_argument("--kl-coef", type=float, default=0.02)
    p.add_argument("--vf-coef", type=float, default=0.5)
    p.add_argument("--ent-combat", type=float, default=0.001)
    p.add_argument("--ent-ooc", type=float, default=0.003)
    p.add_argument("--clip-eps", type=float, default=0.2)
    p.add_argument("--dual-clip", type=float, default=3.0)
    p.add_argument("--is-clamp", type=float, default=2.0)
    p.add_argument("--grad-clip", type=float, default=1.0)
    p.add_argument("--kl-stop", type=float, default=0.06)
    p.add_argument("--seed", type=int, default=2026)
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> None:
    args = parse_args(argv)
    save_dir = pathlib.Path(args.save_dir)
    save_dir.mkdir(parents=True, exist_ok=True)
    train_log = save_dir / "train_metrics.jsonl"
    eval_log = save_dir / "eval_history.jsonl"

    set_global_seed(args.seed)
    torch.set_float32_matmul_precision("high")
    device = "cuda:0"
    if args.mode == "full":
        train_log.unlink(missing_ok=True)
        eval_log.unlink(missing_ok=True)
    gpu_name = torch.cuda.get_device_name(0)
    n_workers = min(args.n_workers, max(1, (os.cpu_count() or 8) - 2))

    print(
        f"=== Round 1A: allchar_adapted PPO + KL-Anchor ({args.mode}) ===\n"
        f"  GPU: {gpu_name} | PyTorch {torch.__version__} | Workers: {n_workers} | max_open={args.max_open}\n"
        f"  Warmup iters: {args.warmup_iters} | Target post-warmup dec: {args.total_decisions:,} "
        f"| iter_dec={args.iter_decisions:,}\n"
        f"  kl_coef={args.kl_coef} | lr_trunk={args.lr_trunk}->{args.min_lr_trunk} | "
        f"lr_value={args.lr_value}->{args.min_lr_value} | update_chunk={args.update_chunk}\n"
        f"  Save dir: {save_dir}",
        flush=True,
    )

    net, orig_header = load_allchar_e2ew_model(WEIGHTS_PATH, device=device, trainable=True)
    ref_net, _ = load_allchar_e2ew_model(WEIGHTS_PATH, device=device, trainable=False)
    enemy_net, em_info = load_frozen_enemiesmind(ENEMIESMIND_CKPT, device=device)

    n_total_params = sum(p.numel() for p in net.parameters())
    n_critic_params = sum(p.numel() for n, p in net.named_parameters() if is_critic_param(n))
    print(
        f"  Loaded allchar.e2ew: total={n_total_params:,} (policy={n_total_params - n_critic_params:,}, "
        f"critic={n_critic_params:,}) | Frozen EM: {em_info['params']:,} params "
        f"(iter={em_info['iteration']}, FairIntel={em_info['use_fair_intel']})",
        flush=True,
    )

    optimizer = make_optimizer(net, lr_trunk=args.lr_trunk, lr_value=args.lr_value)
    adv_norm = A.AdvNorm()
    pool = PlayerCoEvoPool(n_workers=n_workers)
    pool.seed_train_rng(args.seed + 777)

    torch.cuda.reset_peak_memory_stats(device)
    t_run_start = time.perf_counter()

    milestones = sorted(
        int(x.strip()) for x in args.eval_milestones.split(",") if x.strip()
    )
    eval_history: list[dict[str, Any]] = []
    train_history: list[dict[str, Any]] = []

    total_train_errors = 0
    total_eval_errors = 0
    total_collection_dec = 0
    total_collection_s = 0.0
    total_training_s = 0.0

    best_em_wr = -1.0
    best_record: dict[str, Any] | None = None
    best_guardrail_wr = -1.0
    best_guardrail_record: dict[str, Any] | None = None

    try:
        # ── SMOKE MODE: 1 critic-warmup iter + 1 PPO+KL iter + quick N=25 sanity eval ──
        if args.mode == "smoke":
            smoke_iters = [
                (1, True, "critic_warmup"),
                (2, False, "ppo_kl"),
            ]
            for it, critic_only, phase_name in smoke_iters:
                set_policy_frozen(net, critic_only)
                optimizer.param_groups[0]["lr"] = 0.0 if critic_only else args.lr_trunk
                optimizer.param_groups[1]["lr"] = args.lr_value

                rollout = pool.collect_rollout(
                    net,
                    enemy_net,
                    iter_decisions=args.iter_decisions,
                    max_open=args.max_open,
                    device=device,
                    temperature=1.0,
                )
                upd = run_iteration_update(
                    net,
                    ref_net,
                    optimizer,
                    adv_norm,
                    rollout,
                    device=device,
                    iteration=it,
                    seed=args.seed,
                    critic_only=critic_only,
                    epochs=args.warmup_epochs if critic_only else args.epochs,
                    minibatch=args.minibatch,
                    strata_per_mb=args.strata_per_mb,
                    update_chunk=args.update_chunk,
                    fwd_chunk=args.fwd_chunk,
                    kl_coef=args.kl_coef,
                    vf_coef=args.vf_coef,
                    ent_combat=args.ent_combat,
                    ent_ooc=args.ent_ooc,
                    clip_eps=args.clip_eps,
                    dual_clip=args.dual_clip,
                    is_clamp=args.is_clamp,
                    grad_clip=args.grad_clip,
                    kl_stop=args.kl_stop,
                )
                pdiff = max_policy_diff(net, ref_net)
                peak_vram = torch.cuda.max_memory_allocated(device) / (1024 ** 3)
                rs = rollout["stats"]
                print(
                    f"[SMOKE it={it} {phase_name:13s}] dec={rs['n_acted']:,} "
                    f"col={rs['player_dec_per_s']:.0f} dec/s ({rs['wall_s']:.1f}s) "
                    f"upd={upd['prepass_s']+upd['update_s']:.1f}s | "
                    f"EV={upd['ev']:+.3f} (c={upd['ev_combat']:+.3f}, r={upd['ev_run']:+.3f}) | "
                    f"kl_ref={upd['kl_to_ref']:.5f} ent={upd['entropy']:.3f} "
                    f"gn={upd['grad_norm_mean']:.3f} max_pdiff={pdiff:.6f} "
                    f"err={rs['train_errors']} vram={peak_vram:.3f}G",
                    flush=True,
                )
                if critic_only:
                    assert pdiff == 0.0, f"Policy changed during critic warmup! max_diff={pdiff}"
                else:
                    assert pdiff > 0.0, "Policy did not move during PPO+KL iter!"
                    assert upd["kl_to_ref"] > 0.0, f"Expected non-zero KL_to_ref, got {upd['kl_to_ref']}"
                assert peak_vram < 5.0, f"Peak VRAM {peak_vram:.3f} GiB >= 5.0 GiB!"
                assert rs["train_errors"] == 0, f"Smoke errors: {rs['train_errors']}"

            # Quick N=25 eval parity check on ref_net (0M baseline) & export round-trip check
            ev_em = pool.run_eval(
                ref_net, enemy_net=enemy_net, enemy_ai_mode="fair_cycle_bag_external",
                n_per_char=5, max_open=args.max_open, device=device,
            )
            ev_van = pool.run_eval(
                ref_net, enemy_net=None, enemy_ai_mode="vanilla",
                n_per_char=5, max_open=args.max_open, device=device,
            )
            smoke_pt = save_dir / "smoke_test.pt"
            smoke_e2ew = save_dir / "smoke_test.e2ew"
            exp_info = save_net_and_e2ew(net, orig_header, smoke_pt, smoke_e2ew, variant="smoke")
            reloaded, _ = load_allchar_e2ew_model(smoke_e2ew, device=device, trainable=False)
            reload_diff = max_policy_diff(net, reloaded)
            assert reload_diff == 0.0, f"Reloaded .e2ew mismatch: {reload_diff}"
            print(
                f"=== SMOKE PASSED ===\n"
                f"  Peak VRAM: {torch.cuda.max_memory_allocated(device)/(1024**3):.3f} GiB (< 5.0 GiB)\n"
                f"  Ref 0M N=25 sanity: vs EM={ev_em['overall']['win_rate_pct']:.1f}% (err={ev_em['overall']['errors']}), "
                f"vs Vanilla={ev_van['overall']['win_rate_pct']:.1f}% (err={ev_van['overall']['errors']})\n"
                f"  Export round-trip (.pt -> .e2ew -> reload): bytes={exp_info['e2ew_bytes']:,}, "
                f"tensors={exp_info['e2ew_tensors']}, max_diff={reload_diff:.1e}",
                flush=True,
            )
            smoke_pt.unlink(missing_ok=True)
            smoke_e2ew.unlink(missing_ok=True)
            return

        # ── FULL RUN ──
        # Phase 1: Critic Warmup (3 iterations, policy trunk frozen)
        print(f"\n--- Phase 1: Critic Warmup ({args.warmup_iters} iters, policy frozen) ---", flush=True)
        set_policy_frozen(net, True)
        optimizer.param_groups[0]["lr"] = 0.0
        optimizer.param_groups[1]["lr"] = args.warmup_lr_value

        for w_it in range(1, args.warmup_iters + 1):
            t_it0 = time.perf_counter()
            rollout = pool.collect_rollout(
                net,
                enemy_net,
                iter_decisions=args.iter_decisions,
                max_open=args.max_open,
                device=device,
                temperature=1.0,
            )
            upd = run_iteration_update(
                net,
                ref_net,
                optimizer,
                adv_norm,
                rollout,
                device=device,
                iteration=w_it,
                seed=args.seed,
                critic_only=True,
                epochs=args.warmup_epochs,
                minibatch=args.warmup_minibatch,
                strata_per_mb=args.warmup_strata_per_mb,
                update_chunk=args.update_chunk,
                fwd_chunk=args.fwd_chunk,
                kl_coef=args.kl_coef,
                vf_coef=args.vf_coef,
                ent_combat=args.ent_combat,
                ent_ooc=args.ent_ooc,
                clip_eps=args.clip_eps,
                dual_clip=args.dual_clip,
                is_clamp=args.is_clamp,
                grad_clip=args.grad_clip,
                kl_stop=args.kl_stop,
            )
            it_s = time.perf_counter() - t_it0
            rs = rollout["stats"]
            total_train_errors += int(rs["train_errors"])
            peak_vram = torch.cuda.max_memory_allocated(device) / (1024 ** 3)
            rec = {
                "phase": "critic_warmup",
                "iteration": w_it,
                "post_warmup_decisions": 0,
                "elapsed_s": round(time.perf_counter() - t_run_start, 2),
                "iter_s": round(it_s, 2),
                "peak_vram_gib": round(peak_vram, 4),
                "rollout": rs,
                "update": upd,
            }
            append_jsonl(train_log, rec)
            print(
                f"[WARMUP {w_it}/{args.warmup_iters}] dec={rs['n_acted']:,} "
                f"col={rs['player_dec_per_s']:.0f}/s upd={upd['prepass_s']+upd['update_s']:.1f}s | "
                f"tr_WR={rs['train_win_rate_pct']:4.1f}% err={rs['train_errors']} | "
                f"EV={upd['ev']:+.3f} (c={upd['ev_combat']:+.3f}, r={upd['ev_run']:+.3f}) "
                f"vloss={upd['vloss']:.4f} ent={upd['pre_entropy']:.3f} | vram={peak_vram:.3f}G",
                flush=True,
            )
            del rollout
            gc.collect()

        pdiff_after_warmup = max_policy_diff(net, ref_net)
        assert pdiff_after_warmup == 0.0, f"Policy weights drifted during warmup: {pdiff_after_warmup}"
        print(f"  Critic warmup complete (policy max_diff vs ref = {pdiff_after_warmup:.1e}).\n", flush=True)

        # Phase 2: Full Policy + Critic PPO + KL-Anchor
        print(
            f"--- Phase 2: Full Policy + Critic PPO+KL ({args.total_decisions:,} decisions, kl_coef={args.kl_coef}) ---",
            flush=True,
        )
        set_policy_frozen(net, False)
        net.set_valve(False)

        post_dec = 0
        ppo_iter = 0
        next_ms_idx = 0

        while post_dec < args.total_decisions:
            ppo_iter += 1
            global_it = args.warmup_iters + ppo_iter

            # Cosine LR schedule with 2-iter linear trunk warmup
            progress = min(1.0, post_dec / max(1, args.total_decisions))
            trunk_warm = min(1.0, ppo_iter / 2.0)
            cur_lr_trunk = trunk_warm * (
                args.min_lr_trunk + 0.5 * (args.lr_trunk - args.min_lr_trunk) * (1.0 + math.cos(math.pi * progress))
            )
            cur_lr_value = args.min_lr_value + 0.5 * (args.lr_value - args.min_lr_value) * (1.0 + math.cos(math.pi * progress))
            optimizer.param_groups[0]["lr"] = cur_lr_trunk
            optimizer.param_groups[1]["lr"] = cur_lr_value

            t_it0 = time.perf_counter()
            rollout = pool.collect_rollout(
                net,
                enemy_net,
                iter_decisions=args.iter_decisions,
                max_open=args.max_open,
                device=device,
                temperature=1.0,
            )
            upd = run_iteration_update(
                net,
                ref_net,
                optimizer,
                adv_norm,
                rollout,
                device=device,
                iteration=global_it,
                seed=args.seed,
                critic_only=False,
                epochs=args.epochs,
                minibatch=args.minibatch,
                strata_per_mb=args.strata_per_mb,
                update_chunk=args.update_chunk,
                fwd_chunk=args.fwd_chunk,
                kl_coef=args.kl_coef,
                vf_coef=args.vf_coef,
                ent_combat=args.ent_combat,
                ent_ooc=args.ent_ooc,
                clip_eps=args.clip_eps,
                dual_clip=args.dual_clip,
                is_clamp=args.is_clamp,
                grad_clip=args.grad_clip,
                kl_stop=args.kl_stop,
            )
            it_s = time.perf_counter() - t_it0
            rs = rollout["stats"]
            n_acted = int(rs["n_acted"])
            post_dec += n_acted
            total_train_errors += int(rs["train_errors"])
            total_collection_dec += n_acted
            total_collection_s += float(rs["wall_s"])
            total_training_s += it_s

            peak_vram = torch.cuda.max_memory_allocated(device) / (1024 ** 3)
            rec = {
                "phase": "ppo_kl",
                "iteration": ppo_iter,
                "post_warmup_decisions": post_dec,
                "elapsed_s": round(time.perf_counter() - t_run_start, 2),
                "iter_s": round(it_s, 2),
                "lr_trunk": cur_lr_trunk,
                "lr_value": cur_lr_value,
                "peak_vram_gib": round(peak_vram, 4),
                "rollout": rs,
                "update": upd,
            }
            train_history.append(rec)
            append_jsonl(train_log, rec)

            print(
                f"[PPO it={ppo_iter:2d} | {post_dec:7,d}/{args.total_decisions:,d}] "
                f"tot={n_acted/it_s:5.0f}/s (col={rs['player_dec_per_s']:.0f}/s upd={upd['prepass_s']+upd['update_s']:.1f}s) | "
                f"tr_WR={rs['train_win_rate_pct']:4.1f}% fl={rs['train_mean_floor']:4.1f} err={rs['train_errors']} | "
                f"EV={upd['ev']:+.3f} kl_ref={upd['kl_to_ref']:.4f} pkl={upd['probe_kl']:.4f} "
                f"ent={upd['entropy']:.3f} clip={upd['clip_frac']:.3f} gn={upd['grad_norm_mean']:.2f} | "
                f"vram={peak_vram:.3f}G",
                flush=True,
            )
            del rollout
            gc.collect()

            # Save latest checkpoint every 10 iters
            if ppo_iter % 10 == 0:
                save_net_and_e2ew(net, orig_header, save_dir / "latest.pt", None, variant="latest")

            # Milestone evaluations (1.0M, 2.0M, 3.0M)
            while next_ms_idx < len(milestones) and post_dec >= milestones[next_ms_idx]:
                ms = milestones[next_ms_idx]
                next_ms_idx += 1
                ms_label = f"{ms / 1_000_000:.1f}M"
                print(
                    f"\n=== Held-Out Eval @ {ms_label} ({post_dec:,} dec, N={args.eval_n_per_char*5} greedy) ===",
                    flush=True,
                )

                ev_em = pool.run_eval(
                    net,
                    enemy_net=enemy_net,
                    enemy_ai_mode="fair_cycle_bag_external",
                    n_per_char=args.eval_n_per_char,
                    max_open=args.max_open,
                    device=device,
                )
                ev_van = pool.run_eval(
                    net,
                    enemy_net=None,
                    enemy_ai_mode="vanilla",
                    n_per_char=args.eval_n_per_char,
                    max_open=args.max_open,
                    device=device,
                )

                em_ov = ev_em["overall"]
                van_ov = ev_van["overall"]
                total_eval_errors += int(em_ov["errors"]) + int(van_ov["errors"])

                # Recent 5-iter window training stats for EV, KL_to_ref, Entropy
                win = train_history[-5:]
                win_ev = float(np.mean([r["update"]["ev"] for r in win]))
                win_kl_ref = float(np.mean([r["update"]["kl_to_ref"] for r in win]))
                win_ent = float(np.mean([r["update"]["entropy"] for r in win]))

                em_wr = float(em_ov["win_rate_pct"])
                van_wr = float(van_ov["win_rate_pct"])
                em_pc = {c: float(ev_em["per_char"][c]["win_rate_pct"]) for c in CHARACTERS}
                van_pc = {c: float(ev_van["per_char"][c]["win_rate_pct"]) for c in CHARACTERS}

                ms_tag = ms_label.replace(".", "p").lower()
                ckpt_pt = save_dir / f"ckpt_{ms_tag}.pt"
                save_net_and_e2ew(net, orig_header, ckpt_pt, None, variant=f"round1_{ms_tag}")

                is_best_overall = em_wr > best_em_wr
                is_best_guarded = (van_wr >= 70.0) and (em_wr > best_guardrail_wr)

                ev_rec = {
                    "label": ms_label,
                    "milestone_decisions": ms,
                    "actual_post_warmup_decisions": post_dec,
                    "iteration": ppo_iter,
                    "elapsed_s": round(time.perf_counter() - t_run_start, 2),
                    "peak_vram_gib": round(torch.cuda.max_memory_allocated(device) / (1024 ** 3), 4),
                    "em_wr_pct": em_wr,
                    "em_per_char_wr_pct": em_pc,
                    "vanilla_wr_pct": van_wr,
                    "vanilla_per_char_wr_pct": van_pc,
                    "ev": win_ev,
                    "kl_to_ref": win_kl_ref,
                    "entropy": win_ent,
                    "eval_em": ev_em,
                    "eval_vanilla": ev_van,
                    "ckpt_pt": str(ckpt_pt),
                }
                eval_history.append(ev_rec)
                append_jsonl(eval_log, ev_rec)

                if is_best_overall:
                    best_em_wr = em_wr
                    best_record = ev_rec
                if is_best_guarded:
                    best_guardrail_wr = em_wr
                    best_guardrail_record = ev_rec

                # Update best_adapted.{pt,e2ew}: prefer best guardrail-passing checkpoint, else best overall
                chosen_best = best_guardrail_record or best_record
                if chosen_best is ev_rec:
                    exp_info = save_net_and_e2ew(
                        net,
                        orig_header,
                        save_dir / "best_adapted.pt",
                        save_dir / "best_adapted.e2ew",
                        variant=f"round1_best_{ms_tag}",
                    )
                    ev_rec["exported_best"] = exp_info

                pc_str = " | ".join(f"{c[:2]}:{em_pc[c]:.0f}%" for c in CHARACTERS)
                print(
                    f"  vs EM v0.1.0: WR={em_wr:.2f}% ({em_wr - 28.40:+.2f}pp) | Fl={em_ov['mean_floor']:.2f} "
                    f"| Act3+={em_ov['act3_plus_pct']:.1f}% | HP/cbt={em_ov['mean_hp_lost_per_combat']:.2f} "
                    f"| err={em_ov['errors']} | [{pc_str}] ({ev_em['wall_s']:.1f}s)\n"
                    f"  vs Vanilla  : WR={van_wr:.2f}% ({van_wr - 75.40:+.2f}pp) | Fl={van_ov['mean_floor']:.2f} "
                    f"| err={van_ov['errors']} ({ev_van['wall_s']:.1f}s)\n"
                    f"  Train (5-it): EV={win_ev:+.3f} | KL_to_ref={win_kl_ref:.4f} | Entropy={win_ent:.3f}\n",
                    flush=True,
                )

        # Save final latest.pt
        save_net_and_e2ew(net, orig_header, save_dir / "latest.pt", None, variant="round1_final")

        # Verify exported best_adapted.e2ew reload parity
        best_e2ew = save_dir / "best_adapted.e2ew"
        best_pt = save_dir / "best_adapted.pt"
        reloaded_e2ew, _ = load_allchar_e2ew_model(best_e2ew, device="cpu", trainable=False)
        reloaded_pt, _ = N.load_checkpoint(best_pt, device="cpu")
        export_parity_diff = max_policy_diff(reloaded_pt, reloaded_e2ew)
        assert export_parity_diff == 0.0, f"Exported .e2ew parity diff: {export_parity_diff}"

        total_wall_s = time.perf_counter() - t_run_start
        peak_vram_gib = torch.cuda.max_memory_allocated(device) / (1024 ** 3)
        total_errors = total_train_errors + total_eval_errors

        # Build progression table & Panel Gate verdict
        progression = [
            {
                "label": "0M (baseline)",
                "em_wr_pct": BASELINE_0M_EM["overall_wr_pct"],
                "em_per_char_wr_pct": BASELINE_0M_EM["per_char_wr_pct"],
                "vanilla_wr_pct": BASELINE_0M_VANILLA["overall_wr_pct"],
                "vanilla_per_char_wr_pct": BASELINE_0M_VANILLA["per_char_wr_pct"],
                "ev": None,
                "kl_to_ref": 0.0,
                "entropy": None,
            }
        ]
        for ev_rec in eval_history:
            progression.append(
                {
                    "label": ev_rec["label"],
                    "em_wr_pct": ev_rec["em_wr_pct"],
                    "em_per_char_wr_pct": ev_rec["em_per_char_wr_pct"],
                    "vanilla_wr_pct": ev_rec["vanilla_wr_pct"],
                    "vanilla_per_char_wr_pct": ev_rec["vanilla_per_char_wr_pct"],
                    "ev": ev_rec["ev"],
                    "kl_to_ref": ev_rec["kl_to_ref"],
                    "entropy": ev_rec["entropy"],
                }
            )

        chosen = best_guardrail_record or best_record
        assert chosen is not None
        best_em = float(chosen["em_wr_pct"])
        best_van = float(chosen["vanilla_wr_pct"])
        passed_em = best_em >= 38.40
        passed_van = best_van >= 70.00
        passed_both = passed_em and passed_van

        if passed_both:
            status = "PASS (COUNTER-ADAPT CONFIRMED)"
            reason = (
                f"allchar_adapted gained {best_em - 28.40:+.2f}pp (>= +10pp gate, reaching {best_em:.2f}% >= 38.40%) "
                f"while preserving Vanilla WR at {best_van:.2f}% (>= 70.00% guardrail)."
            )
        elif passed_em and not passed_van:
            status = "FAIL (FORGOT VANILLA)"
            reason = (
                f"Reached {best_em:.2f}% vs EM ({best_em - 28.40:+.2f}pp) but Vanilla WR fell to "
                f"{best_van:.2f}% (< 70.00% guardrail)."
            )
        elif not passed_em and passed_van:
            status = "FAIL (INSUFFICIENT COUNTER-ADAPT)"
            reason = (
                f"Preserved Vanilla WR at {best_van:.2f}% (>= 70.00%), but peak WR vs EM was "
                f"{best_em:.2f}% ({best_em - 28.40:+.2f}pp, below +10pp / 38.40% gate)."
            )
        else:
            status = "FAIL (MISSED BOTH GATES)"
            reason = (
                f"Peak WR vs EM was {best_em:.2f}% (< 38.40%) and Vanilla WR was {best_van:.2f}% (< 70.00%)."
            )

        summary_data = {
            "round": "1A",
            "config": vars(args),
            "throughput_vram": {
                "end_to_end_dec_per_s": total_collection_dec / total_training_s if total_training_s > 0 else 0.0,
                "collection_dec_per_s": total_collection_dec / total_collection_s if total_collection_s > 0 else 0.0,
                "peak_vram_gib": round(peak_vram_gib, 4),
                "total_wall_s": round(total_wall_s, 2),
                "train_wall_s": round(total_training_s, 2),
                "total_post_warmup_decisions": post_dec,
                "total_errors": total_errors,
                "train_errors": total_train_errors,
                "eval_errors": total_eval_errors,
            },
            "progression": progression,
            "verdict": {
                "status": status,
                "passed_panel_gate": passed_both,
                "passed_em_gate": passed_em,
                "passed_vanilla_guardrail": passed_van,
                "best_milestone": chosen["label"],
                "best_em_wr_pct": best_em,
                "delta_em_pp": round(best_em - 28.40, 2),
                "best_vanilla_wr_pct": best_van,
                "delta_vanilla_pp": round(best_van - 75.40, 2),
                "reason": reason,
            },
            "export": {
                "best_pt": str(best_pt),
                "best_e2ew": str(best_e2ew),
                "e2ew_bytes": best_e2ew.stat().st_size,
                "export_parity_max_diff": export_parity_diff,
            },
            "eval_history": eval_history,
        }
        write_reports(save_dir, summary_data)
        print(
            f"\n=== ROUND 1A COMPLETE ===\n"
            f"  Throughput: {summary_data['throughput_vram']['end_to_end_dec_per_s']:.1f} dec/s "
            f"(col {summary_data['throughput_vram']['collection_dec_per_s']:.1f} dec/s) | "
            f"Peak VRAM: {peak_vram_gib:.3f} GiB | Wall: {total_wall_s/60:.1f} min | Errors: {total_errors}\n"
            f"  Verdict: {status}\n"
            f"  Reports written to {save_dir / 'round1_results.json'} & {save_dir / 'round1_summary.md'}",
            flush=True,
        )
    finally:
        pool.close()


if __name__ == "__main__":
    main()

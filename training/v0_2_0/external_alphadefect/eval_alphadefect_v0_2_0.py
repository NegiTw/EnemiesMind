"""External Paired-Seed Benchmark Harness: AlphaDefect-Public v0.111.0 vs EnemiesMind v0.2.0.

Runs exact identical paired seeds from `external/alphadefect/seeds/` (strictly No-SL, greedy argmax)
against our shipped `dist_workshop/EnemiesMind/EnemiesMind.dll` + `enemiesmind_native.dll` +
`enemiesmind_v0_1_0.emw` + `allchar.e2ew` + `ambush_v0_2_0.emw` hosted inside the headless `.NET 9`
engine against local Steam `sts2.dll` (`v0.111.1`).

5 Paired-Seed Arms:
  - vanilla         : original STS2 monster AI
  - random_bag      : uniform legal random strictly within Fair Cycle-Bag
  - kasual_v0_2_0   : Tier 0 (T=3.0, Lookahead OFF, Normal Ambush 1/Act, Elite Ambush OFF)
  - normal_v0_2_0   : Tier 1 (T=1.25, LA K=4 Elite/Boss/Ambushed Normal, Normal 2/Act, Elite 1x/Run 0.28/0.20/0.12)
  - hardcore_v0_2_0 : Tier 2 (T=0.0, All-Room LA w/ K=2 swarm guard >=3 living reg Normal, Normal 3/Act, Elite 1x/Run 0.22/0.14/0.08)
"""
from __future__ import annotations

import argparse
import json
import math
import os
import queue
import struct
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import numpy as np
import torch

# Add AlphaDefect game-v0.111.0 Python modules (read-only) to sys.path
REPO_ROOT = Path(r"D:\SlayTheSpireMind_Sim")
ALPHADEFECT_ROOT = REPO_ROOT / "external" / "alphadefect"
ALPHADEFECT_PY = ALPHADEFECT_ROOT / "game-v0.111.0" / "python"
if str(ALPHADEFECT_PY) not in sys.path:
    sys.path.insert(0, str(ALPHADEFECT_PY))

from sts2env.protocol import Obs, parse as parse_obs  # noqa: E402
from sts2rl.actor import MODE_RUN  # noqa: E402
from sts2rl.features import Ragged, collate_ragged  # noqa: E402
from sts2rl.model import ModelConfig, PolicyValueNet, load_state  # noqa: E402

HARNESS_DIR = REPO_ROOT / "runs" / "enemiesmind_v0_2_0" / "external_alphadefect"
HOST_DLL = HARNESS_DIR / "host" / "bin" / "Release" / "net9.0" / "EnemiesMindAlphaDefectHost.dll"
DEFAULT_SEEDS_FILE = ALPHADEFECT_ROOT / "seeds" / "RV1.json"

ALL_ARMS = [
    "vanilla",
    "random_bag",
    "kasual_v0_2_0",
    "normal_v0_2_0",
    "hardcore_v0_2_0",
]

CHAR_CONFIG: dict[str, dict[str, Any]] = {
    "defect": {
        "engine_char": "DEFECT",
        "ckpt": ALPHADEFECT_ROOT / "weights" / "files" / "student_e_v165018.pt",
        "obs_format": 19,
        "sha256": "f51545673c578e0d2970a3cf1fd5cb47fd894bc4bbbdcfe962c2b472828ac44e",
    },
    "regent": {
        "engine_char": "REGENT",
        "ckpt": ALPHADEFECT_ROOT / "weights" / "files_v2" / "regent_student_e8.pt",
        "obs_format": 20,
        "sha256": "744256ed7049691f0e25c61d58f892d244cecc92ad34ec864c81dd21776c478d",
    },
    "silent": {
        "engine_char": "SILENT",
        "ckpt": ALPHADEFECT_ROOT / "weights" / "files_v4" / "silent_ema_v26428.pt",
        "obs_format": 23,
        "sha256": "800b8cc293d834661c890deb72fc7940ed85766e767e58a84cdd5495b6d85d82",
    },
}


# ---------------------------------------------------------------------------
# Statistical Helpers (Exact McNemar + Paired Bootstrap 95% CI)
# ---------------------------------------------------------------------------

def exact_mcnemar_p(b: int, c: int) -> float:
    """Exact two-sided McNemar p-value for discordant pairs (b, c)."""
    n = b + c
    if n == 0:
        return 1.0
    k_lo = min(b, c)
    # Two-sided exact binomial test with p = 0.5
    tail = 0.0
    denom = float(2 ** n)
    for k in range(0, k_lo + 1):
        tail += math.comb(n, k) / denom
    return min(1.0, 2.0 * tail)


def paired_delta_stats(
    arm_runs: dict[tuple[str, str], dict[str, Any]],
    ref_runs: dict[tuple[str, str], dict[str, Any]],
    n_boot: int = 10000,
    seed: int = 20260201,
) -> dict[str, Any] | None:
    """Compute paired ΔWR (arm - ref), 95% bootstrap CI, and exact McNemar p-value."""
    keys = sorted(set(arm_runs.keys()) & set(ref_runs.keys()))
    if not keys:
        return None
    a_wins = np.array([1 if arm_runs[k]["win"] else 0 for k in keys], dtype=np.int32)
    r_wins = np.array([1 if ref_runs[k]["win"] else 0 for k in keys], dtype=np.int32)
    diffs = (a_wins - r_wins).astype(np.float64)
    delta = float(diffs.mean())

    b = int(np.sum((a_wins == 1) & (r_wins == 0)))
    c = int(np.sum((a_wins == 0) & (r_wins == 1)))
    p_val = exact_mcnemar_p(b, c)

    rng = np.random.default_rng(seed)
    n = len(diffs)
    if n >= 2:
        idx = rng.integers(0, n, size=(n_boot, n))
        boot_means = diffs[idx].mean(axis=1)
        ci_lo = float(np.percentile(boot_means, 2.5))
        ci_hi = float(np.percentile(boot_means, 97.5))
    else:
        ci_lo = delta
        ci_hi = delta

    return {
        "n_paired": n,
        "delta_pp": round(delta * 100.0, 2),
        "ci95_lo_pp": round(ci_lo * 100.0, 2),
        "ci95_hi_pp": round(ci_hi * 100.0, 2),
        "discordant_arm_win_ref_loss": b,
        "discordant_arm_loss_ref_win": c,
        "mcnemar_p": p_val,
    }


# ---------------------------------------------------------------------------
# .NET 9 Headless Host Subprocess Client (Windows-native blocking pipe I/O)
# ---------------------------------------------------------------------------

class HostError(RuntimeError):
    pass


class HeadlessHostProc:
    def __init__(self, arm: str, dll_path: Path, stderr_path: Path):
        self.arm = arm
        self.dll_path = dll_path
        self.stderr_path = stderr_path
        self._stderr_fh = open(stderr_path, "ab")
        env = dict(os.environ)
        env["EM_ARM"] = arm
        env["EM_TMP_STATE_DIR"] = str(HARNESS_DIR / "tmp_state")
        env["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1"
        env["DOTNET_TieredPGO"] = "1"
        self.p = subprocess.Popen(
            ["dotnet", str(dll_path), "serve", "--arm", arm],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self._stderr_fh,
            env=env,
            bufsize=0,
        )
        self.killed = False

    def send(self, req: dict[str, Any]) -> None:
        assert self.p.stdin is not None
        payload = (json.dumps(req, ensure_ascii=False) + "\n").encode("utf-8")
        self.p.stdin.write(payload)
        self.p.stdin.flush()

    def recv(self) -> bytes:
        head = self._read_exact(4)
        (n,) = struct.unpack("<i", head)
        body = self._read_exact(n)
        if n >= 4 and struct.unpack_from("<i", body)[0] == -1:
            raise HostError(body[4:].decode("utf-8", errors="replace"))
        return body

    def _read_exact(self, n: int) -> bytes:
        assert self.p.stdout is not None
        chunks: list[bytes] = []
        got = 0
        while got < n:
            c = self.p.stdout.read(n - got)
            if not c:
                raise HostError(f"Host process exited unexpectedly (rc={self.p.poll()})")
            chunks.append(c)
            got += len(c)
        return b"".join(chunks)

    def reset_run(self, character: str, ascension: int, seed: str, obs_format: int, stall_turns: int = 30) -> Obs:
        self.send({
            "op": "reset",
            "mode": "run",
            "character": character,
            "ascension": ascension,
            "seed": seed,
            "labels": False,
            "snapshots": False,
            "route_summary": True,
            "obs_format": obs_format,
            "loop_cut": True,
            "stall_turns": stall_turns,
        })
        return parse_obs(self.recv())

    def step(self, action: int) -> Obs:
        self.send({"op": "step", "action": int(action)})
        return parse_obs(self.recv())

    def get_em_status(self) -> dict[str, Any]:
        self.send({"op": "em_status"})
        return json.loads(self.recv().decode("utf-8"))

    def get_em_metrics(self) -> dict[str, Any]:
        self.send({"op": "em_metrics"})
        return json.loads(self.recv().decode("utf-8"))

    def force_kill(self) -> None:
        self.killed = True
        try:
            self.p.kill()
        except Exception:
            pass

    def close(self) -> None:
        try:
            if self.p.poll() is None:
                self.send({"op": "close"})
                self.p.wait(timeout=3.0)
        except Exception:
            try:
                self.p.kill()
                self.p.wait(timeout=2.0)
            except Exception:
                pass
        try:
            self._stderr_fh.close()
        except Exception:
            pass


# ---------------------------------------------------------------------------
# Central GPU/CPU Batched Greedy Inference Server (Strictly No-SL)
# ---------------------------------------------------------------------------

@dataclass
class _InferReq:
    obs: Obs
    event: threading.Event
    action: int = 0
    error: Exception | None = None


class GreedyInferenceBatcher:
    def __init__(self, net: PolicyValueNet, device: torch.device, max_batch: int = 16, coalesce_s: float = 0.0015):
        self.net = net
        self.device = device
        self.attend = bool(getattr(net, "cfg", None) and net.cfg.macro_attend)
        self.max_batch = max(1, max_batch)
        self.coalesce_s = coalesce_s
        self._q: queue.Queue[_InferReq | None] = queue.Queue()
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()

    def predict(self, obs: Obs) -> int:
        req = _InferReq(obs=obs, event=threading.Event())
        self._q.put(req)
        req.event.wait()
        if req.error is not None:
            raise req.error
        return req.action

    def stop(self) -> None:
        self._stop.set()
        self._q.put(None)
        self._thread.join(timeout=5.0)

    def _loop(self) -> None:
        while not self._stop.is_set():
            first = self._q.get()
            if first is None:
                break
            batch = [first]
            deadline = time.perf_counter() + self.coalesce_s
            while len(batch) < self.max_batch:
                rem = deadline - time.perf_counter()
                if rem <= 0:
                    break
                try:
                    nxt = self._q.get(timeout=rem)
                except queue.Empty:
                    break
                if nxt is None:
                    self._stop.set()
                    break
                batch.append(nxt)
            try:
                obs_list = [r.obs for r in batch]
                modes = np.full(len(obs_list), MODE_RUN, dtype=np.int64)
                with torch.inference_mode():
                    rg = Ragged.from_obs(obs_list, modes)
                    tb = collate_ragged(rg, attend=self.attend).to(self.device)
                    logits, _ = self.net(tb)
                    acts = logits.argmax(-1).tolist()
                for req, act in zip(batch, acts):
                    req.action = int(act)
                    req.event.set()
            except Exception as e:
                for req in batch:
                    req.error = e
                    req.event.set()


# ---------------------------------------------------------------------------
# Seed Loading & Model Loading
# ---------------------------------------------------------------------------

def load_seeds(seeds_file: Path, n: int) -> list[str]:
    text = seeds_file.read_text(encoding="utf-8")
    if seeds_file.suffix.lower() == ".json":
        obj = json.loads(text)
        seeds = obj["seeds"] if isinstance(obj, dict) and "seeds" in obj else obj
    else:
        seeds = [line.strip() for line in text.splitlines() if line.strip()]
    if len(seeds) < n:
        raise ValueError(f"Requested {n} seeds, but {seeds_file} only has {len(seeds)}")
    return [str(s) for s in seeds[:n]]


def load_alphadefect_model(char_key: str, device: torch.device) -> tuple[PolicyValueNet, int]:
    cfg = CHAR_CONFIG[char_key]
    ckpt_path: Path = cfg["ckpt"]
    if not ckpt_path.exists():
        raise FileNotFoundError(f"Missing AlphaDefect checkpoint for {char_key}: {ckpt_path}")
    blob = torch.load(ckpt_path, map_location="cpu", weights_only=False)
    net = PolicyValueNet(ModelConfig(**blob["config"]["model"])).eval().to(device)
    load_state(net, blob["state"])
    version = int(blob.get("version", 0))
    return net, version


# ---------------------------------------------------------------------------
# Arm x Character Evaluation Runner
# ---------------------------------------------------------------------------

def run_arm_char(
    arm: str,
    char_key: str,
    seeds: list[str],
    net: PolicyValueNet,
    device: torch.device,
    ascension: int,
    n_workers: int,
    run_timeout: float,
    step_cap: int,
    log_dir: Path,
) -> tuple[list[dict[str, Any]], float, dict[str, Any]]:
    """Run all requested seeds for (arm, char_key) with parallel .NET hosts & hard timeouts."""
    char_meta = CHAR_CONFIG[char_key]
    engine_char: str = char_meta["engine_char"]
    obs_format: int = int(char_meta["obs_format"])

    n_workers_eff = max(1, min(n_workers, len(seeds)))
    batcher = GreedyInferenceBatcher(net, device, max_batch=max(4, n_workers_eff))

    seed_q: queue.Queue[str] = queue.Queue()
    for s in seeds:
        seed_q.put(s)

    results: list[dict[str, Any]] = []
    results_lock = threading.Lock()
    host_status_holder: dict[str, Any] = {}

    # Track live workers for hard anti-hang watchdog
    active_workers: dict[int, dict[str, Any]] = {}
    active_lock = threading.Lock()
    stop_watchdog = threading.Event()
    step_hang_timeout = min(60.0, max(30.0, run_timeout * 0.5))

    def watchdog_loop() -> None:
        while not stop_watchdog.wait(1.0):
            now = time.perf_counter()
            with active_lock:
                for wid, info in list(active_workers.items()):
                    proc: HeadlessHostProc | None = info.get("proc")
                    if proc is None or proc.killed:
                        continue
                    run_t0 = info.get("run_t0", now)
                    step_t0 = info.get("step_t0", now)
                    if (now - run_t0) > run_timeout:
                        info["timeout_reason"] = f"run_timeout>{run_timeout:.0f}s"
                        proc.force_kill()
                    elif (now - step_t0) > step_hang_timeout:
                        info["timeout_reason"] = f"step_hang>{step_hang_timeout:.0f}s"
                        proc.force_kill()

    wd = threading.Thread(target=watchdog_loop, daemon=True)
    wd.start()

    def worker_fn(wid: int) -> None:
        stderr_path = log_dir / f"host_{arm}_{char_key}_w{wid}.log"
        proc: HeadlessHostProc | None = None

        def ensure_proc() -> HeadlessHostProc:
            nonlocal proc
            if proc is None or proc.killed or proc.p.poll() is not None:
                if proc is not None:
                    proc.close()
                proc = HeadlessHostProc(arm, HOST_DLL, stderr_path)
                st = proc.get_em_status()
                with results_lock:
                    if not host_status_holder:
                        host_status_holder.update(st)
            return proc

        try:
            while True:
                try:
                    seed = seed_q.get_nowait()
                except queue.Empty:
                    break

                t_start = time.perf_counter()
                steps = 0
                won = False
                stuck = False
                timed_out = False
                error_msg = ""
                floor = 0
                act = 0
                em_metrics: dict[str, Any] = {}

                try:
                    hp = ensure_proc()
                    with active_lock:
                        active_workers[wid] = {
                            "proc": hp,
                            "seed": seed,
                            "run_t0": t_start,
                            "step_t0": t_start,
                            "timeout_reason": "",
                        }

                    obs = hp.reset_run(engine_char, ascension, seed, obs_format)
                    while not (obs.done or obs.stuck or obs.num_actions == 0):
                        if steps >= step_cap:
                            stuck = True
                            error_msg = f"step_cap>{step_cap}"
                            break
                        if (time.perf_counter() - t_start) > run_timeout:
                            stuck = True
                            timed_out = True
                            error_msg = f"run_timeout>{run_timeout:.0f}s"
                            break

                        action = batcher.predict(obs)
                        with active_lock:
                            if wid in active_workers:
                                active_workers[wid]["step_t0"] = time.perf_counter()
                        obs = hp.step(action)
                        steps += 1

                    floor = int(obs.floor)
                    act = int(obs.act)
                    if obs.stuck:
                        stuck = True
                        error_msg = error_msg or "engine_stuck"
                    won = bool(obs.victory) and not stuck
                    if not hp.killed and hp.p.poll() is None:
                        em_metrics = hp.get_em_metrics()
                except Exception as exc:
                    stuck = True
                    with active_lock:
                        tr = active_workers.get(wid, {}).get("timeout_reason", "")
                    if tr:
                        timed_out = True
                        error_msg = tr
                    else:
                        error_msg = f"{type(exc).__name__}: {str(exc)[:240]}"
                    if proc is not None:
                        proc.close()
                        proc = None
                finally:
                    with active_lock:
                        active_workers.pop(wid, None)

                elapsed_s = time.perf_counter() - t_start
                rec = {
                    "arm": arm,
                    "char": char_key,
                    "seed": seed,
                    "ascension": ascension,
                    "win": won,
                    "stuck": stuck,
                    "timed_out": timed_out,
                    "error": error_msg,
                    "floor": floor,
                    "act": act + 1 if act >= 0 else 0,
                    "steps": steps,
                    "elapsed_s": round(elapsed_s, 3),
                    "combats": em_metrics.get("combats", []),
                    "neural_decisions": int(em_metrics.get("neural_decisions", 0)),
                    "random_bag_decisions": int(em_metrics.get("random_bag_decisions", 0)),
                    "lookahead_triggers": int(em_metrics.get("lookahead_triggers", 0)),
                    "la_k4": int(em_metrics.get("la_k4", 0)),
                    "la_k2": int(em_metrics.get("la_k2", 0)),
                    "la_normal": int(em_metrics.get("la_normal", 0)),
                    "la_ambushed_normal": int(em_metrics.get("la_ambushed_normal", 0)),
                    "la_elite": int(em_metrics.get("la_elite", 0)),
                    "la_boss": int(em_metrics.get("la_boss", 0)),
                    "normal_ambushes": int(em_metrics.get("normal_ambushes", 0)),
                    "elite_ambush_count": int(em_metrics.get("elite_ambush_count", 0)),
                    "elite_ambush_act": int(em_metrics.get("elite_ambush_act", 0)),
                    "ambush_events": em_metrics.get("ambush_events", []),
                    "fair_intel_cards": int(em_metrics.get("fair_intel_cards", 0)),
                    "fair_intel_relics": int(em_metrics.get("fair_intel_relics", 0)),
                    "fair_intel_card_plays": int(em_metrics.get("fair_intel_card_plays", 0)),
                    "cycle_bag_violations": int(em_metrics.get("cycle_bag_violations", 0)),
                    "ambush_violations": int(em_metrics.get("ambush_violations", 0)),
                    "violation_details": em_metrics.get("violation_details", []),
                    "em_warnings": int(em_metrics.get("em_warnings", 0)),
                }
                with results_lock:
                    results.append(rec)
        finally:
            if proc is not None:
                proc.close()

    t_wall0 = time.perf_counter()
    threads = [threading.Thread(target=worker_fn, args=(w,), daemon=True) for w in range(n_workers_eff)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    wall_s = time.perf_counter() - t_wall0
    stop_watchdog.set()
    wd.join(timeout=2.0)
    batcher.stop()

    # Preserve exact seed ordering
    seed_order = {s: idx for idx, s in enumerate(seeds)}
    results.sort(key=lambda r: seed_order.get(r["seed"], 10**9))
    return results, wall_s, host_status_holder


# ---------------------------------------------------------------------------
# Aggregation & Markdown Report
# ---------------------------------------------------------------------------

def aggregate_runs(runs: list[dict[str, Any]], wall_s: float | None = None) -> dict[str, Any]:
    n = len(runs)
    if n == 0:
        return {"n": 0}

    wins = sum(1 for r in runs if r["win"])
    stuck = sum(1 for r in runs if r["stuck"])
    timeouts = sum(1 for r in runs if r.get("timed_out"))
    mean_floor = float(np.mean([r["floor"] for r in runs]))
    total_active_s = float(sum(r["elapsed_s"] for r in runs))
    mean_active_s = total_active_s / n

    norm_losses: list[int] = []
    elite_losses: list[int] = []
    boss_losses: list[int] = []
    for r in runs:
        for c in r.get("combats", []):
            rt = str(c.get("room", "")).lower()
            loss = int(c.get("hp_lost", 0))
            if rt == "boss":
                boss_losses.append(loss)
            elif rt == "elite":
                elite_losses.append(loss)
            else:
                norm_losses.append(loss)

    norm_amb_total = sum(int(r.get("normal_ambushes", 0)) for r in runs)
    elite_amb_runs = sum(1 for r in runs if int(r.get("elite_ambush_count", 0)) > 0)
    elite_a1 = sum(1 for r in runs if int(r.get("elite_ambush_act", 0)) == 1)
    elite_a2 = sum(1 for r in runs if int(r.get("elite_ambush_act", 0)) == 2)
    elite_a3 = sum(1 for r in runs if int(r.get("elite_ambush_act", 0)) == 3)

    la_total = sum(int(r.get("lookahead_triggers", 0)) for r in runs)
    la_k4 = sum(int(r.get("la_k4", 0)) for r in runs)
    la_k2 = sum(int(r.get("la_k2", 0)) for r in runs)
    cb_viol = sum(int(r.get("cycle_bag_violations", 0)) for r in runs)
    amb_viol = sum(int(r.get("ambush_violations", 0)) for r in runs)
    em_warns = sum(int(r.get("em_warnings", 0)) for r in runs)

    return {
        "n": n,
        "wins": wins,
        "wr_pct": round(100.0 * wins / n, 2),
        "stuck": stuck,
        "timeouts": timeouts,
        "mean_floor": round(mean_floor, 2),
        "norm_hp_cbt": round(float(np.mean(norm_losses)), 2) if norm_losses else 0.0,
        "elite_hp_cbt": round(float(np.mean(elite_losses)), 2) if elite_losses else 0.0,
        "boss_hp_cbt": round(float(np.mean(boss_losses)), 2) if boss_losses else 0.0,
        "norm_cbts": len(norm_losses),
        "elite_cbts": len(elite_losses),
        "boss_cbts": len(boss_losses),
        "norm_amb_total": norm_amb_total,
        "norm_amb_per_run": round(norm_amb_total / n, 3),
        "elite_amb_runs": elite_amb_runs,
        "elite_amb_pct": round(100.0 * elite_amb_runs / n, 2),
        "elite_amb_a1_pct": round(100.0 * elite_a1 / n, 2),
        "elite_amb_a2_pct": round(100.0 * elite_a2 / n, 2),
        "elite_amb_a3_pct": round(100.0 * elite_a3 / n, 2),
        "la_triggers": la_total,
        "la_per_run": round(la_total / n, 2),
        "la_k4": la_k4,
        "la_k2": la_k2,
        "cycle_bag_violations": cb_viol,
        "ambush_violations": amb_viol,
        "em_warnings": em_warns,
        "wall_s": round(wall_s, 2) if wall_s is not None else round(total_active_s, 2),
        "wall_sec_per_run": round((wall_s if wall_s is not None else total_active_s) / n, 3),
        "active_sec_per_run": round(mean_active_s, 3),
    }


def build_summary_and_markdown(state: dict[str, Any]) -> tuple[dict[str, Any], str]:
    arms = state["config"]["arms"]
    chars = state["config"]["chars"]
    seeds = state["config"]["seeds"]
    seed_set = set(seeds)

    # Index completed runs for active seeds
    by_arm: dict[str, dict[tuple[str, str], dict[str, Any]]] = {}
    for arm in arms:
        amap: dict[tuple[str, str], dict[str, Any]] = {}
        arm_blob = state["runs"].get(arm, {})
        for ch in chars:
            for r in arm_blob.get(ch, []):
                if r["seed"] in seed_set:
                    amap[(ch, r["seed"])] = r
        by_arm[arm] = amap

    wall_by_arm_char: dict[str, dict[str, float]] = state.get("wall_s", {})
    summary_arms: dict[str, Any] = {}
    for arm in arms:
        runs_list = list(by_arm[arm].values())
        arm_wall = sum(wall_by_arm_char.get(arm, {}).get(ch, 0.0) for ch in chars)
        agg = aggregate_runs(runs_list, wall_s=arm_wall if arm_wall > 0 else None)
        if arm != "vanilla" and "vanilla" in by_arm and by_arm["vanilla"]:
            agg["vs_vanilla"] = paired_delta_stats(by_arm[arm], by_arm["vanilla"])
        if arm != "random_bag" and "random_bag" in by_arm and by_arm["random_bag"]:
            agg["vs_random_bag"] = paired_delta_stats(by_arm[arm], by_arm["random_bag"])

        per_char: dict[str, Any] = {}
        for ch in chars:
            ch_runs = [r for (c, _), r in by_arm[arm].items() if c == ch]
            ch_wall = wall_by_arm_char.get(arm, {}).get(ch)
            c_agg = aggregate_runs(ch_runs, wall_s=ch_wall)
            if arm != "vanilla" and "vanilla" in by_arm:
                v_ch = {k: v for k, v in by_arm["vanilla"].items() if k[0] == ch}
                a_ch = {k: v for k, v in by_arm[arm].items() if k[0] == ch}
                if v_ch and a_ch:
                    c_agg["vs_vanilla"] = paired_delta_stats(a_ch, v_ch)
            if arm != "random_bag" and "random_bag" in by_arm:
                rb_ch = {k: v for k, v in by_arm["random_bag"].items() if k[0] == ch}
                a_ch = {k: v for k, v in by_arm[arm].items() if k[0] == ch}
                if rb_ch and a_ch:
                    c_agg["vs_random_bag"] = paired_delta_stats(a_ch, rb_ch)
            per_char[ch] = c_agg
        agg["per_char"] = per_char
        summary_arms[arm] = agg

    # Render Markdown table
    lines: list[str] = []
    lines.append("# External Paired-Seed Benchmark: AlphaDefect v0.111.0 vs EnemiesMind v0.2.0")
    lines.append("")
    lines.append(
        f"- **Game DLL**: Steam `v0.111.1` (`sts2.dll`), **Ascension**: A{state['config']['ascension']}, **Policy**: Greedy (strictly No-SL)"
    )
    lines.append(
        f"- **Characters**: `{', '.join(chars)}` | **Paired Seeds / Char**: `{len(seeds)}` (`N={len(seeds) * len(chars)}`/arm) | **Seed Pool**: `{state['config']['seeds_file']}`"
    )
    lines.append(
        f"- **Workers**: `{state['config']['n_workers']}` | **Device**: `{state['config']['device']}` | **Updated**: `{state.get('updated_at', '')}`"
    )
    lines.append("")
    lines.append("## Pooled Summary Across All Characters")
    lines.append("")
    lines.append(
        "| Arm | N | WR% | ΔWR vs Vanilla (95% CI, McNemar p) | ΔWR vs RandomBag | MeanFloor | NormHP/Cbt | EliteHP/Cbt | BossHP/Cbt | NormAmb/Run | EliteAmb% (A1/A2/A3) | LA Triggers (K4/K2) | Violations (CB/Amb) | Wall s (s/run) |"
    )
    lines.append("|---|---:|---:|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|")

    def fmt_vs_van(d: dict[str, Any] | None) -> str:
        if not d:
            return "—"
        return f"{d['delta_pp']:+.2f} pp ([{d['ci95_lo_pp']:+.2f}, {d['ci95_hi_pp']:+.2f}], p={d['mcnemar_p']:.4g})"

    def fmt_vs_rb(d: dict[str, Any] | None) -> str:
        if not d:
            return "—"
        return f"{d['delta_pp']:+.2f} pp (p={d['mcnemar_p']:.4g})"

    for arm in arms:
        a = summary_arms.get(arm, {})
        if not a or a.get("n", 0) == 0:
            lines.append(f"| `{arm}` | 0 | — | — | — | — | — | — | — | — | — | — | — | — |")
            continue
        elite_str = f"{a['elite_amb_pct']:.1f}% ({a['elite_amb_a1_pct']:.1f}/{a['elite_amb_a2_pct']:.1f}/{a['elite_amb_a3_pct']:.1f})"
        la_str = f"{a['la_triggers']} ({a['la_k4']}/{a['la_k2']})"
        viol_str = f"{a['cycle_bag_violations']}/{a['ambush_violations']}"
        time_str = f"{a['wall_s']:.1f}s ({a['wall_sec_per_run']:.2f})"
        lines.append(
            f"| `{arm}` | {a['n']} | {a['wr_pct']:.2f}% | {fmt_vs_van(a.get('vs_vanilla'))} | "
            f"{fmt_vs_rb(a.get('vs_random_bag'))} | {a['mean_floor']:.2f} | "
            f"{a['norm_hp_cbt']:.2f} | {a['elite_hp_cbt']:.2f} | {a['boss_hp_cbt']:.2f} | "
            f"{a['norm_amb_per_run']:.2f} | {elite_str} | {la_str} | {viol_str} | {time_str} |"
        )

    lines.append("")
    lines.append("## Per-Character Breakdown")
    for ch in chars:
        lines.append("")
        lines.append(f"### {ch.title()}")
        lines.append("")
        lines.append(
            "| Arm | N | WR% | ΔWR vs Vanilla | MeanFloor | NormHP/Cbt | EliteHP/Cbt | BossHP/Cbt | NormAmb/Run | EliteAmb% (A1/A2/A3) | LA Triggers | Violations |"
        )
        lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|")
        for arm in arms:
            c = summary_arms.get(arm, {}).get("per_char", {}).get(ch, {})
            if not c or c.get("n", 0) == 0:
                lines.append(f"| `{arm}` | 0 | — | — | — | — | — | — | — | — | — | — |")
                continue
            dv = c.get("vs_vanilla")
            dv_str = f"{dv['delta_pp']:+.2f} pp (p={dv['mcnemar_p']:.3g})" if dv else "—"
            elite_str = f"{c['elite_amb_pct']:.1f}% ({c['elite_amb_a1_pct']:.1f}/{c['elite_amb_a2_pct']:.1f}/{c['elite_amb_a3_pct']:.1f})"
            lines.append(
                f"| `{arm}` | {c['n']} | {c['wr_pct']:.2f}% | {dv_str} | {c['mean_floor']:.2f} | "
                f"{c['norm_hp_cbt']:.2f} | {c['elite_hp_cbt']:.2f} | {c['boss_hp_cbt']:.2f} | "
                f"{c['norm_amb_per_run']:.2f} | {elite_str} | {c['la_triggers']} | "
                f"{c['cycle_bag_violations']}/{c['ambush_violations']} |"
            )

    lines.append("")
    return summary_arms, "\n".join(lines)


def atomic_save(state: dict[str, Any], out_dir: Path) -> None:
    state["updated_at"] = time.strftime("%Y-%m-%d %H:%M:%S")
    summary_arms, md = build_summary_and_markdown(state)
    state["summary"] = summary_arms

    res_path = out_dir / "eval_alphadefect_v0_2_0_results.json"
    tmp_json = out_dir / f".eval_alphadefect_v0_2_0_results.json.tmp.{os.getpid()}"
    tmp_json.write_text(json.dumps(state, indent=2, ensure_ascii=False), encoding="utf-8")
    os.replace(tmp_json, res_path)

    md_path = out_dir / "eval_alphadefect_v0_2_0_summary.md"
    tmp_md = out_dir / f".eval_alphadefect_v0_2_0_summary.md.tmp.{os.getpid()}"
    tmp_md.write_text(md, encoding="utf-8")
    os.replace(tmp_md, md_path)


# ---------------------------------------------------------------------------
# Main CLI Entry Point
# ---------------------------------------------------------------------------

def main() -> None:
    ap = argparse.ArgumentParser(description="External paired-seed benchmark: AlphaDefect v0.111.0 vs EnemiesMind v0.2.0")
    ap.add_argument("--chars", nargs="+", default=["defect", "regent", "silent"], help="Characters to evaluate")
    ap.add_argument("--n-per-char", type=int, default=2, help="Number of paired seeds per character")
    ap.add_argument("--arms", nargs="+", default=list(ALL_ARMS), help="Arms to evaluate")
    ap.add_argument("--n-workers", type=int, default=4, help="Parallel .NET 9 host workers")
    ap.add_argument("--resume", action="store_true", help="Resume from existing results JSON")
    ap.add_argument("--force-arms", nargs="*", default=[], help="Arms to re-run even with --resume")
    ap.add_argument("--seeds-file", type=Path, default=DEFAULT_SEEDS_FILE, help="Paired seed pool file")
    ap.add_argument("--ascension", type=int, default=10, help="Ascension level (default A10)")
    ap.add_argument("--device", default="auto", help="PyTorch device: auto / cuda / cpu")
    ap.add_argument("--run-timeout", type=float, default=180.0, help="Hard per-run timeout in seconds")
    ap.add_argument("--step-cap", type=int, default=6000, help="Max decisions per run")
    ap.add_argument("--out-dir", type=Path, default=HARNESS_DIR, help="Output directory")
    args = ap.parse_args()

    chars = [c.strip().lower() for c in args.chars]
    for c in chars:
        if c not in CHAR_CONFIG:
            raise ValueError(f"Unsupported character '{c}'. Supported: {list(CHAR_CONFIG)}")

    arms = [a.strip().lower() for a in args.arms]
    for a in arms:
        if a not in ALL_ARMS:
            raise ValueError(f"Unsupported arm '{a}'. Supported: {ALL_ARMS}")
    force_arms = {a.strip().lower() for a in args.force_arms}

    if not HOST_DLL.exists():
        raise FileNotFoundError(f"Missing compiled host DLL: {HOST_DLL}")

    if args.device == "auto":
        device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
    else:
        device = torch.device(args.device)
    if device.type == "cuda":
        # Match AlphaDefect's exact float32 greedy parity (no TF32 rounding drift)
        torch.backends.cuda.matmul.allow_tf32 = False
        torch.backends.cudnn.allow_tf32 = False
    torch.set_num_threads(2)

    seeds = load_seeds(args.seeds_file, args.n_per_char)
    out_dir: Path = args.out_dir
    out_dir.mkdir(parents=True, exist_ok=True)
    log_dir = out_dir / "logs"
    log_dir.mkdir(parents=True, exist_ok=True)

    res_path = out_dir / "eval_alphadefect_v0_2_0_results.json"
    state: dict[str, Any] = {
        "config": {
            "chars": chars,
            "n_per_char": args.n_per_char,
            "arms": arms,
            "n_workers": args.n_workers,
            "ascension": args.ascension,
            "device": str(device),
            "seeds_file": str(args.seeds_file),
            "seeds": seeds,
            "run_timeout": args.run_timeout,
            "step_cap": args.step_cap,
            "host_dll": str(HOST_DLL),
        },
        "checkpoints": {},
        "host_status": {},
        "wall_s": {},
        "runs": {},
        "summary": {},
    }

    if args.resume and res_path.exists():
        old = json.loads(res_path.read_text(encoding="utf-8"))
        state["runs"] = old.get("runs", {})
        state["wall_s"] = old.get("wall_s", {})
        state["host_status"] = old.get("host_status", {})
        state["checkpoints"] = old.get("checkpoints", {})
        for fa in force_arms:
            state["runs"].pop(fa, None)
            state["wall_s"].pop(fa, None)
        print(f"[resume] Loaded prior results from {res_path} (force_arms={sorted(force_arms)})", flush=True)

    # Outer loop by character so each AlphaDefect checkpoint is loaded ONCE into VRAM across all arms!
    t_total0 = time.perf_counter()
    for ch in chars:
        print(f"\n=== Loading AlphaDefect v0.111.0 checkpoint: {ch} ({CHAR_CONFIG[ch]['ckpt'].name}) on {device} ===", flush=True)
        net, version = load_alphadefect_model(ch, device)
        state["checkpoints"][ch] = {
            "file": str(CHAR_CONFIG[ch]["ckpt"]),
            "version": version,
            "obs_format": CHAR_CONFIG[ch]["obs_format"],
            "sha256": CHAR_CONFIG[ch]["sha256"],
        }

        for arm in arms:
            existing_list = state["runs"].setdefault(arm, {}).get(ch, [])
            existing_by_seed = {r["seed"]: r for r in existing_list} if (args.resume and arm not in force_arms) else {}
            todo_seeds = [s for s in seeds if s not in existing_by_seed]
            if not todo_seeds:
                print(f"  [{arm:15s} | {ch:6s}] SKIP (all {len(seeds)} seeds already completed)", flush=True)
                continue

            print(
                f"  [{arm:15s} | {ch:6s}] Running {len(todo_seeds)}/{len(seeds)} paired seeds "
                f"(workers={min(args.n_workers, len(todo_seeds))})...",
                flush=True,
            )
            new_runs, wall_s, host_st = run_arm_char(
                arm=arm,
                char_key=ch,
                seeds=todo_seeds,
                net=net,
                device=device,
                ascension=args.ascension,
                n_workers=args.n_workers,
                run_timeout=args.run_timeout,
                step_cap=args.step_cap,
                log_dir=log_dir,
            )

            merged_by_seed = dict(existing_by_seed)
            for r in new_runs:
                merged_by_seed[r["seed"]] = r
            ordered = [merged_by_seed[s] for s in seeds if s in merged_by_seed]
            state["runs"].setdefault(arm, {})[ch] = ordered

            prev_wall = float(state["wall_s"].setdefault(arm, {}).get(ch, 0.0)) if (args.resume and arm not in force_arms) else 0.0
            state["wall_s"].setdefault(arm, {})[ch] = round(prev_wall + wall_s, 3)
            if host_st:
                state["host_status"][arm] = host_st

            agg = aggregate_runs(ordered, wall_s=state["wall_s"][arm][ch])
            print(
                f"  [{arm:15s} | {ch:6s}] DONE in {wall_s:.1f}s ({agg['wall_sec_per_run']:.2f}s/run) | "
                f"WR={agg['wins']}/{agg['n']} ({agg['wr_pct']:.1f}%) Floor={agg['mean_floor']:.1f} "
                f"NormAmb={agg['norm_amb_total']} EliteAmb={agg['elite_amb_runs']} LA={agg['la_triggers']} "
                f"Viol={agg['cycle_bag_violations']}/{agg['ambush_violations']} Stuck={agg['stuck']}",
                flush=True,
            )
            atomic_save(state, out_dir)

        # Free GPU memory before next character
        del net
        if device.type == "cuda":
            torch.cuda.empty_cache()

    atomic_save(state, out_dir)
    total_wall = time.perf_counter() - t_total0
    print(f"\n=== Finished all requested runs in {total_wall:.1f}s ===", flush=True)
    print(f"Results JSON : {out_dir / 'eval_alphadefect_v0_2_0_results.json'}", flush=True)
    print(f"Summary MD   : {out_dir / 'eval_alphadefect_v0_2_0_summary.md'}", flush=True)


if __name__ == "__main__":
    main()

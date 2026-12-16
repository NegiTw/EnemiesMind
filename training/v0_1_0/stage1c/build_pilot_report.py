"""Build Stage 1C pilot summary reports (`stage1c_pilot_summary.md` and `stage1c_pilot_results.json`)
comparing 3 layers: Vanilla (75.4%) vs Random-Bag (63.0%) vs EnemiesMind v0.1.0 across milestones.
"""

from __future__ import annotations

import json
import pathlib
from typing import Any

import numpy as np

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
STAGE1B_JSON = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1b" / "stage1b_results.json"
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
CHARACTERS = ("Ironclad", "Silent", "Defect", "Regent", "Necrobinder")


def read_jsonl(path: pathlib.Path) -> list[dict[str, Any]]:
    if not path.exists():
        return []
    rows = []
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if line:
            rows.append(json.loads(line))
    return rows


def milestone_label(rec: dict[str, Any]) -> str:
    m = int(rec.get("milestone", rec["total_enemy_decisions"]))
    if m >= 1_000_000:
        return f"{m / 1_000_000:.1f}M"
    return f"{m // 1000}k"


def main() -> None:
    s1b = json.loads(STAGE1B_JSON.read_text(encoding="utf-8"))
    van = s1b["arm1_vanilla_500"]
    rnd = s1b["arm2_random_bag_500"]

    smoke_train = read_jsonl(STAGE1C_DIR / "smoke_test" / "train_metrics.jsonl")
    smoke_eval = read_jsonl(STAGE1C_DIR / "smoke_test" / "eval_history.jsonl")
    pilot_train = read_jsonl(STAGE1C_DIR / "train_metrics.jsonl")
    pilot_eval = read_jsonl(STAGE1C_DIR / "eval_history.jsonl")

    assert pilot_train and pilot_eval, "Pilot metrics/eval logs are missing!"

    # Aggregate pilot throughput & optimization health
    edec_rates = [r["rollout"]["enemy_dec_per_s"] for r in pilot_train]
    pdec_rates = [r["rollout"]["player_dec_per_s"] for r in pilot_train]
    run_rates = [r["rollout"]["runs_per_s"] for r in pilot_train]
    kls = [r["update"]["approx_kl"] for r in pilot_train]
    ents = [r["update"]["entropy"] for r in pilot_train]
    evs = [r["update"]["explained_variance"] for r in pilot_train]
    vlosses = [r["update"]["value_loss"] for r in pilot_train]
    total_train_errors = sum(int(r["rollout"]["train_errors"]) for r in pilot_train)
    peak_vram = max(
        max((r["peak_vram_gib"] for r in pilot_train), default=0.0),
        max((r["peak_vram_gib"] for r in pilot_eval), default=0.0),
    )
    total_wall_s = float(pilot_eval[-1]["elapsed_s"])
    total_edec = int(pilot_train[-1]["total_enemy_decisions"])

    # Pick best held-out milestone (lowest WR%, tie-broken by highest HP lost/cbt)
    best_eval = min(
        pilot_eval,
        key=lambda r: (
            float(r["eval"]["overall"]["win_rate_pct"]),
            -float(r["eval"]["overall"]["mean_hp_lost_per_combat"]),
        ),
    )

    smoke_summary = {}
    if smoke_train:
        smoke_summary = {
            "total_enemy_decisions": int(smoke_train[-1]["total_enemy_decisions"]),
            "iterations": len(smoke_train),
            "mean_enemy_dec_per_s": float(np.mean([r["rollout"]["enemy_dec_per_s"] for r in smoke_train])),
            "mean_player_dec_per_s": float(np.mean([r["rollout"]["player_dec_per_s"] for r in smoke_train])),
            "mean_runs_per_s": float(np.mean([r["rollout"]["runs_per_s"] for r in smoke_train])),
            "peak_vram_gib": max(r["peak_vram_gib"] for r in smoke_train),
            "wall_s": float(smoke_eval[-1]["elapsed_s"]) if smoke_eval else float(smoke_train[-1]["elapsed_s"]),
            "train_errors": sum(int(r["rollout"]["train_errors"]) for r in smoke_train),
            "eval_25": smoke_eval[-1]["eval"] if smoke_eval else None,
        }

    # Build window health around each milestone (last 10 iters up to milestone)
    milestone_health: dict[str, dict[str, float]] = {}
    for ev in pilot_eval:
        lbl = milestone_label(ev)
        it = int(ev["iteration"])
        window = [r for r in pilot_train if it - 9 <= int(r["iteration"]) <= it]
        milestone_health[lbl] = {
            "mean_ev": float(np.mean([r["update"]["explained_variance"] for r in window])),
            "mean_kl": float(np.mean([r["update"]["approx_kl"] for r in window])),
            "mean_entropy": float(np.mean([r["update"]["entropy"] for r in window])),
            "mean_vloss": float(np.mean([r["update"]["value_loss"] for r in window])),
            "mean_combat_reward": float(np.mean([r["rollout"]["mean_combat_reward"] for r in window])),
        }

    results_payload = {
        "stage": "1C",
        "model": {
            "name": "EnemiesMindNet",
            "params": 1_022_820,
            "d_model": 128,
            "n_layers": 3,
            "n_heads": 4,
            "ffn_dim": 384,
            "use_fair_intel": True,
        },
        "smoke_test": smoke_summary,
        "pilot": {
            "iterations": len(pilot_train),
            "total_enemy_decisions": total_edec,
            "wall_s": total_wall_s,
            "peak_vram_gib": peak_vram,
            "train_errors": total_train_errors,
            "mean_enemy_dec_per_s": float(np.mean(edec_rates)),
            "mean_player_dec_per_s": float(np.mean(pdec_rates)),
            "mean_runs_per_s": float(np.mean(run_rates)),
            "final_window_health": milestone_health[milestone_label(pilot_eval[-1])],
            "overall_health": {
                "ev_start": float(evs[0]),
                "ev_end": float(evs[-1]),
                "ev_max": float(max(evs)),
                "kl_mean": float(np.mean(kls)),
                "kl_max": float(max(kls)),
                "entropy_start": float(ents[0]),
                "entropy_end": float(ents[-1]),
                "vloss_start": float(vlosses[0]),
                "vloss_end": float(vlosses[-1]),
            },
            "milestone_health": milestone_health,
        },
        "baselines": {
            "vanilla_500": {"overall": van["overall"], "per_char": van["per_char"]},
            "random_bag_500": {"overall": rnd["overall"], "per_char": rnd["per_char"]},
        },
        "milestones": [
            {
                "label": milestone_label(ev),
                "iteration": ev["iteration"],
                "total_enemy_decisions": ev["total_enemy_decisions"],
                "elapsed_s": ev["elapsed_s"],
                "is_best": ev["is_best"],
                "overall": ev["eval"]["overall"],
                "per_char": ev["eval"]["per_char"],
                "eval_wall_s": ev["eval"]["wall_s"],
            }
            for ev in pilot_eval
        ],
        "best_milestone": {
            "label": milestone_label(best_eval),
            "total_enemy_decisions": best_eval["total_enemy_decisions"],
            "overall": best_eval["eval"]["overall"],
            "per_char": best_eval["eval"]["per_char"],
        },
    }

    out_json = STAGE1C_DIR / "stage1c_pilot_results.json"
    out_json.write_text(json.dumps(results_payload, indent=2) + "\n", encoding="utf-8")

    # Write Markdown summary
    rb_wr = float(rnd["overall"]["win_rate_pct"])
    van_wr = float(van["overall"]["win_rate_pct"])

    lines = [
        "# EnemiesMind v0.1.0 — Stage 1C Local Masked PPO Pilot Summary (`0 CU`, RTX 3050)",
        "",
        "## Run Overview & Throughput",
        f"- **Architecture:** `EnemiesMindNet` (`1,022,820` params; `d_model=128`, `n_layers=3`, `n_heads=4`, `ffn=384`, `use_fair_intel=True`)",
        f"- **Training Volume:** `{total_edec:,}` enemy decisions (`{len(pilot_train)}` PPO iterations, `rollout_steps=8192`, `max_open=128`, `8` CPU workers)",
        f"- **Throughput (Pilot Mean):** `{np.mean(edec_rates):.1f}` enemy dec/s | `{np.mean(pdec_rates):.1f}` player dec/s | `{np.mean(run_rates):.2f}` runs/s",
        f"- **Wall Time & VRAM:** `{total_wall_s:.1f}s` (`{total_wall_s / 60:.1f} min`) | Peak VRAM `{peak_vram:.3f} GiB` | Train Errors `{total_train_errors}`",
        f"- **Best Held-Out Checkpoint:** `best_heldout.pt` @ **{milestone_label(best_eval)}** (`{best_eval['eval']['overall']['win_rate_pct']:.1f}%` WR, `{best_eval['eval']['overall']['win_rate_pct'] - rb_wr:+.1f}pp` vs Random-Bag, `{best_eval['eval']['overall']['win_rate_pct'] - van_wr:+.1f}pp` vs Vanilla)",
        "",
        "## 3-Layer Held-Out Progression (`N=500`, Seeds `160000000..160000099`, Greedy vs Greedy)",
        "",
        "| Policy / Milestone | WR% | Δ vs RandBag | Δ vs Vanilla | MeanFloor | Act3+% | HP Lost/Cbt | Pot/Run | Errors | EV (10-it) | KL (10-it) | Entropy |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        f"| Vanilla (Stage 1B) | {van_wr:.1f}% | {van_wr - rb_wr:+.1f}pp | +0.0pp | {van['overall']['mean_floor']:.2f} | {van['overall']['act3_plus_pct']:.1f}% | {van['overall']['mean_hp_lost_per_combat']:.2f} | {van['overall']['mean_potions_used_per_run']:.2f} | {van['overall']['errors']} | — | — | — |",
        f"| Random-Bag (Stage 1B) | {rb_wr:.1f}% | +0.0pp | {rb_wr - van_wr:+.1f}pp | {rnd['overall']['mean_floor']:.2f} | {rnd['overall']['act3_plus_pct']:.1f}% | {rnd['overall']['mean_hp_lost_per_combat']:.2f} | {rnd['overall']['mean_potions_used_per_run']:.2f} | {rnd['overall']['errors']} | — | — | — |",
    ]
    for ev in pilot_eval:
        lbl = milestone_label(ev)
        ov = ev["eval"]["overall"]
        h = milestone_health[lbl]
        wr = float(ov["win_rate_pct"])
        star = " **" if ev is best_eval else ""
        lines.append(
            f"| EnemiesMind `{lbl}`{star} | {wr:.1f}% | {wr - rb_wr:+.1f}pp | {wr - van_wr:+.1f}pp | "
            f"{ov['mean_floor']:.2f} | {ov['act3_plus_pct']:.1f}% | {ov['mean_hp_lost_per_combat']:.2f} | "
            f"{ov['mean_potions_used_per_run']:.2f} | {ov['errors']} | "
            f"{h['mean_ev']:+.3f} | {h['mean_kl']:.4f} | {h['mean_entropy']:.3f} |"
        )

    lines.extend([
        "",
        f"## Per-Character Breakdown: Vanilla vs Random-Bag vs Best EnemiesMind (`{milestone_label(best_eval)}`)",
        "",
        "| Character | Van WR% | RB WR% | EM WR% | Δ vs RB | Van Flr | RB Flr | EM Flr | RB HP/Cbt | EM HP/Cbt | RB Pot | EM Pot |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ])
    for c in CHARACTERS:
        vc = van["per_char"][c]
        rc = rnd["per_char"][c]
        ec = best_eval["eval"]["per_char"][c]
        lines.append(
            f"| {c} | {vc['win_rate_pct']:.1f}% | {rc['win_rate_pct']:.1f}% | {ec['win_rate_pct']:.1f}% | "
            f"{ec['win_rate_pct'] - rc['win_rate_pct']:+.1f}pp | "
            f"{vc['mean_floor']:.2f} | {rc['mean_floor']:.2f} | {ec['mean_floor']:.2f} | "
            f"{rc['mean_hp_lost_per_combat']:.2f} | {ec['mean_hp_lost_per_combat']:.2f} | "
            f"{rc['mean_potions_used_per_run']:.2f} | {ec['mean_potions_used_per_run']:.2f} |"
        )

    lines.extend([
        "",
        "## Per-Character WR% Across All Pilot Milestones",
        "",
        "| Character | Vanilla | RandBag | " + " | ".join(f"EM `{milestone_label(e)}`" for e in pilot_eval) + " |",
        "|---|---:|---:|" + "---:|" * len(pilot_eval),
    ])
    for c in CHARACTERS:
        row_vals = [
            f"{van['per_char'][c]['win_rate_pct']:.1f}%",
            f"{rnd['per_char'][c]['win_rate_pct']:.1f}%",
        ] + [f"{e['eval']['per_char'][c]['win_rate_pct']:.1f}%" for e in pilot_eval]
        lines.append(f"| {c} | " + " | ".join(row_vals) + " |")

    out_md = STAGE1C_DIR / "stage1c_pilot_summary.md"
    out_md.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"Saved: {out_json}")
    print(f"Saved: {out_md}")


if __name__ == "__main__":
    main()

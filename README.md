# EnemiesMind

[![GitHub Release](https://img.shields.io/github/v/release/NegiTw/EnemiesMind?label=Release&color=brightgreen)](https://github.com/NegiTw/EnemiesMind/releases/latest)
[![Steam Workshop](https://img.shields.io/badge/Steam%20Workshop-EnemiesMind-1b2838?logo=steam&logoColor=white)](https://steamcommunity.com/sharedfiles/filedetails/?id=3857439838)
[![YouTube](https://img.shields.io/badge/YouTube-Mod%20Showcase-FF0000?logo=youtube&logoColor=white)](https://www.youtube.com/@NegiTinward)

**EnemiesMind v0.2.0** is an open-source, zero-cheat neural Enemy AI & Adaptive Ambush mod for **Slay the Spire 2** (`sts2.dll v0.111.1`), backed by a native Rust inference + 1-ply lookahead engine (`enemiesmind_native.dll`) and a high-throughput Rust RL simulator (`sts2-py` / `sts2_rs_em`).

---

## Zero-Cheat Guarantee

EnemiesMind makes encounters harder **strictly through smarter legal decisions and fair encounter selection** — never by inflating numbers or peeking at hidden state:

- **`0` Stat / HP / Damage Buffs:** Enemy HP, intent damage, block, status values, and move pools are 100% untouched vanilla values.
- **Fair Cycle-Bag (`0/0` Violations):** Every enemy move selection respects the exact legal move constraints and Fair Cycle-Bag rules (`0/0` violations across all external and internal benchmarks).
- **Observable-Only `FairIntel`:** Adaptive Ambush decisions use only publicly observable run telemetry (visible deck size `C`, relic count `R`, and current Act) — zero future-draw or RNG peeking.

---

## Locked `v0.2.0` Difficulty Tiers

| Tier | Policy Temp (`T`) | 1-Ply Lookahead | Normal Ambush | Elite Ambush |
| :--- | :--- | :--- | :--- | :--- |
| **Kasual** | `T = 3.0` | **OFF** (Raw Neural) | `1/Act` (`>= 5C`) | **OFF** |
| **Normal** | `T = 1.25` | `K = 4, tau = 0.40` (`/tau` parity) on Elite / Boss / Ambushed Normal | `2/Act` | `1x/Run` (`>= 10C`, Act margins `0.28 / 0.20 / 0.12`) |
| **Hardcore** | `T = 0.0` | All-Room (`K = 4`; `K = 2` swarm guard on `>= 3` living regular Normal) | `3/Act` | `1x/Run` (Act margins `0.22 / 0.14 / 0.08`) |

---

## In-Game UI & Ambush Showcase

### In-Game UI & Ambush Impact
Ironclad flooded with 5x Dazed alongside the full `ENEMIESMIND` HUD panel showing live tier, policy, and ambush telemetry:

![In-Game UI & Ambush Impact](docs/images/ambush_dazed.jpg)

### Adaptive Ambush & FairIntel Scaling
Act 3 ambush (`Swapped Out Axebot • FairIntel 46C / 9R`) with the collapsed `EM • AMBUSHED` badge:

![Adaptive Ambush & FairIntel Scaling](docs/images/ambush_act3_owl.jpg)

### Multi-Character Support
The Silent (`Swapped Out Inklets • FairIntel 13C / 1R`) demonstrating cross-character FairIntel adaptation:

![Multi-Character Support](docs/images/ambush_silent.jpg)

---

## Benchmarks

### External Real `sts2.dll` (`v0.111.1`) vs `AlphaDefect-Public v0.111.0`
*Ascension 10, Greedy No-SL, `N = 150` paired seeds across Defect, Regent, and Silent.*

| Mode | Win Rate | Delta vs Vanilla | Avg Floor | Statistical Significance / Notes |
| :--- | :---: | :---: | :---: | :--- |
| **Vanilla** | `74.00%` | — | `46.44` | Baseline |
| **Random Bag** | `63.33%` | `-10.67pp` | — | `p = 0.0293` |
| **Kasual (`T=3.0`)** | `54.00%` | `-20.00pp` | — | `p = 1.35e-4` |
| **Normal (`T=1.25`)** | `48.00%` | `-26.00pp` | — | `p = 2.71e-7`, EliteAmb `40.7%` |
| **Hardcore (`T=0.0`)** | `45.33%` | `-28.67pp` | — | `p = 1.03e-7`; `-18.00pp` vs RandomBag (`p = 0.00046`), `0/0` violations |

**Per-Character Breakdown (Vanilla → Hardcore):**
- **Defect:** `72%` → `48%`
- **Regent:** `80%` → `50%`
- **Silent:** `70%` → `38%`

### Internal Rust Simulator (`sts2_rs_em`, `allchar` A10)
*Ascension 10, `N = 500` paired seeds across all 5 characters.*

| Mode | Win Rate | Delta vs Vanilla | Avg Floor | Notes |
| :--- | :---: | :---: | :---: | :--- |
| **Vanilla** | `75.60%` | — | `42.04` | Baseline |
| **Random Bag** | `61.80%` | `-13.80pp` | — | Fair Cycle-Bag random baseline |
| **Kasual (`T=3.0`)** | `40.80%` | `-34.80pp` | `34.55` | Raw Neural |
| **Normal (`T=1.25`)** | `28.80%` | `-46.80pp` | `29.87` | 1-Ply Lookahead + Adaptive Ambush |
| **Hardcore (`T=0.0`)** | `23.40%` | `-52.20pp` | `27.38` | `p = 3.84e-67`, `0/0` violations |

---

## Quick Install (Players)

1. Download `EnemiesMind_v0.2.0.zip` from **GitHub Releases** (or subscribe on **Steam Workshop**).
2. Extract the archive into your `Slay the Spire 2/mods/` directory.
3. Launch **Slay the Spire 2** and select your desired tier (**Kasual**, **Normal**, or **Hardcore**) from the in-game `ENEMIESMIND` HUD.

---

## Train Your Own Enemy AI (Developers)

> **Note:** Pretrained `.emw` and `.e2ew` model weights are excluded from git and hosted on **GitHub Releases**.

### 1. Build the Rust RL Simulator (`sts2-py` / `sts2_rs_em`)
```bash
# Requires Rust toolchain + Python 3.10+ + maturin
cd enemiesmind_rs/crates/sts2-py
maturin develop --release
```

### 2. Run Enemy PPO / Ambush Training & Evaluation
Use the compiled `sts2_rs_em` Python module from `enemiesmind_rs/crates/sts2-py` with the training scripts in `training/`:
```bash
# Train Enemy Combat PPO policy (v0.2.0 architecture)
python training/v0_2_0/train_ppo_v2.py --help

# Collect matchup telemetry & train Adaptive Ambush model (Normal + Elite)
python training/v0_2_0/ambush/collect_matchups_v0_2_0.py --help
python training/v0_2_0/ambush/train_ambush_v0_2_0.py --help

# Evaluate difficulty tiers & verify C#/Rust native parity
python training/v0_2_0/ambush/eval_all_tiers_v0_2_0.py --help
python src/EnemiesMindMod/tools/verify_native_parity.py
python src/EnemiesMindMod/tools/verify_ambush_parity.py
```

### 3. Export `.emw` Weights
Export your trained PyTorch checkpoint (`.pt`) to the compact native `.emw` binary format:
```bash
python src/EnemiesMindMod/tools/export_emw.py --help
```

### 4. Rebuild `enemiesmind_native.dll` + `EnemiesMind.dll`
```bash
# 1. Build native Rust inference & lookahead library
cd enemiesmind_rs
cargo build --release -p enemiesmind-native

# 2. Build the C# Slay the Spire 2 mod
cd ../src/EnemiesMindMod
dotnet build -c Release
```
Place the built `EnemiesMind.dll`, `enemiesmind_native.dll`, and your `.emw` / `.e2ew` weight files into `Slay the Spire 2/mods/EnemiesMind/`.

---

## Repository Layout

- `enemiesmind_rs/` — Rust workspace containing the simulator (`crates/sts2-core`, `crates/sts2-py`), native mod engine (`crates/enemiesmind-native`), and parity tests.
- `src/EnemiesMindMod/` — C# Slay the Spire 2 mod source, HUD, Harmony patches, and `.emw` export/parity tools (`tools/export_emw.py`, `tools/verify_ambush_parity.py`, `tools/verify_native_parity.py`).
- `python/enemiesmind_server/` — Python reference inference & lookahead server (`server.py`, `lookahead_engine.py`, `raw_policy.py`, `id_normalizer.py`).
- `training/` — Enemy PPO training, Adaptive Ambush data collection/training, co-evolution, and tier/external evaluation scripts (`v0_2_0/` & `v0_1_0/`).
- `docs/images/` — In-game screenshots for README documentation.

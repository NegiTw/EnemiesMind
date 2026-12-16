"""Raw Neural Policy Engine for EnemiesMind v0.1.0.

Loads frozen `runs/enemiesmind_v0_1_0/stage1c/best_heldout.pt` (strictly read-only)
on `cuda:0` (RTX 3050, automatic CPU fallback). Supports:
  - Per-request `use_fair_intel` toggle (`True` / `False`)
  - Difficulty temperature `T`:
      * `T <= 0.01` -> deterministic `argmax`
      * `T > 0.01`  -> `softmax(masked_logits / T)` categorical sampling
"""

from __future__ import annotations

import pathlib
import sys
from dataclasses import dataclass
from typing import Any

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
DEFAULT_CKPT_PATH = STAGE1C_DIR / "best_heldout.pt"

if str(STAGE1C_DIR) not in sys.path:
    sys.path.insert(0, str(STAGE1C_DIR))

import numpy as np
import torch

from model import EnemiesMindConfig, EnemiesMindNet
from obs_encoder import encode_enemy_obs, enemy_obs_to_torch, stack_enemy_obs


def _short_device_label(device: torch.device) -> str:
    if device.type == "cuda" and torch.cuda.is_available():
        raw = torch.cuda.get_device_name(device.index or 0)
        # Compact GPU label for the in-game heraldic banner, e.g. "RTX 3050"
        cleaned = (
            raw.replace("NVIDIA GeForce ", "")
            .replace("NVIDIA ", "")
            .replace(" Laptop GPU", "")
            .strip()
        )
        return cleaned or raw
    return "CPU"


@dataclass
class RawDecisionResult:
    chosen_idx: int
    probs: list[float]
    raw_probs_t1: list[float]
    value: float


class RawPolicyEngine:
    """Thread-safe inference wrapper around frozen `stage1c/best_heldout.pt`."""

    def __init__(
        self,
        ckpt_path: pathlib.Path = DEFAULT_CKPT_PATH,
        device: str | None = None,
    ) -> None:
        if device is None:
            self.device = torch.device("cuda:0" if torch.cuda.is_available() else "cpu")
        else:
            self.device = torch.device(device)
        self.device_label = _short_device_label(self.device)
        self.ckpt_path = pathlib.Path(ckpt_path)

        ckpt = torch.load(self.ckpt_path, map_location=self.device, weights_only=False)
        cfg_dict = ckpt.get("model_cfg") or ckpt.get("cfg") or {}
        cfg = EnemiesMindConfig.from_dict(cfg_dict) if isinstance(cfg_dict, dict) else EnemiesMindConfig()
        cfg.use_fair_intel = True  # Always allow FairIntel; toggled per request in encoder mask

        self.model = EnemiesMindNet(cfg).to(self.device)
        state_dict = (
            ckpt.get("model_state")
            or ckpt.get("model_state_dict")
            or ckpt.get("model")
            or ckpt
        )
        self.model.load_state_dict(state_dict, strict=True)
        self.model.eval()
        for p in self.model.parameters():
            p.requires_grad_(False)

    @torch.inference_mode()
    def eval_logits_and_value(
        self,
        enemy_row: dict[str, Any],
        *,
        effective_turn: int,
        is_initial_roll: bool,
        potions_used: int = 0,
        use_fair_intel: bool = True,
    ) -> tuple[torch.Tensor, torch.Tensor, float]:
        """Return `(masked_logits_fp32 [n_opts], probs_t1 [n_opts], value_float)`."""
        obs_np = encode_enemy_obs(
            enemy_row,
            effective_turn=effective_turn,
            is_initial_roll=is_initial_roll,
            potions_used_this_combat=potions_used,
            use_fair_intel=use_fair_intel,
        )
        batch_t = enemy_obs_to_torch(stack_enemy_obs([obs_np]), self.device, non_blocking=False)
        logits, values = self.model.forward(batch_t)
        n_opts = int(enemy_row["n_options"])
        logits_fp32 = logits[0, :n_opts].float()
        probs_t1 = torch.softmax(logits_fp32, dim=-1)
        return logits_fp32, probs_t1, float(values[0].float().item())

    @torch.inference_mode()
    def decide(
        self,
        enemy_row: dict[str, Any],
        *,
        effective_turn: int,
        is_initial_roll: bool,
        potions_used: int = 0,
        use_fair_intel: bool = True,
        temperature: float = 0.0,
        rng: np.random.Generator | None = None,
    ) -> RawDecisionResult:
        """Select a legal candidate index from `enemy_row`."""
        n_opts = int(enemy_row["n_options"])
        if n_opts <= 1:
            return RawDecisionResult(chosen_idx=0, probs=[1.0], raw_probs_t1=[1.0], value=0.0)

        logits_fp32, probs_t1, val = self.eval_logits_and_value(
            enemy_row,
            effective_turn=effective_turn,
            is_initial_roll=is_initial_roll,
            potions_used=potions_used,
            use_fair_intel=use_fair_intel,
        )
        raw_probs_t1 = [float(x) for x in probs_t1.cpu().tolist()]

        temp = float(temperature)
        if temp <= 0.01:
            chosen = int(torch.argmax(logits_fp32).item())
            probs = raw_probs_t1
        else:
            scaled = logits_fp32 / temp
            probs_t = torch.softmax(scaled, dim=-1).cpu().numpy().astype(np.float64)
            probs_t = probs_t / max(float(probs_t.sum()), 1e-12)
            if rng is not None:
                chosen = int(rng.choice(n_opts, p=probs_t))
            else:
                chosen = int(np.random.choice(n_opts, p=probs_t))
            probs = [float(x) for x in probs_t.tolist()]

        return RawDecisionResult(
            chosen_idx=chosen,
            probs=probs,
            raw_probs_t1=raw_probs_t1,
            value=val,
        )

    @torch.inference_mode()
    def warmup(self) -> None:
        dummy_row = {
            "enemy_idx": 0,
            "enemy_kind": "TestSubject",
            "n_options": 2,
            "candidates": [
                {"option_idx": 0, "source": "cycle_bag", "move_id": "BITE", "intents": [{"kind": "attack", "damage": 15, "hits": 1}]},
                {"option_idx": 1, "source": "cycle_bag", "move_id": "SKULL_BASH", "intents": [{"kind": "attack", "damage": 20, "hits": 1}]},
            ],
            "committed_intents": [],
            "combat": {
                "turn": 1,
                "floor": 1,
                "act": 1,
                "character": "Ironclad",
                "player": {"hp": 80, "max_hp": 80, "block": 0, "energy": 3, "powers": [], "potions": []},
                "enemies": [
                    {"idx": 0, "kind": "TestSubject", "hp": 250, "max_hp": 250, "block": 0, "is_dead": False, "powers": [], "intent": None}
                ],
            },
            "fair_intel": {
                "seen_cards": [("StrikeIronclad", False, 3)],
                "seen_relics": [("BurningBlood", 1)],
                "n_unique_cards": 1,
                "n_unique_relics": 1,
                "total_card_plays": 3,
                "total_relic_triggers": 1,
            },
        }
        self.decide(dummy_row, effective_turn=1, is_initial_roll=True, use_fair_intel=True, temperature=0.0)
        self.decide(dummy_row, effective_turn=1, is_initial_roll=True, use_fair_intel=False, temperature=0.4)
        if self.device.type == "cuda" and torch.cuda.is_available():
            torch.cuda.synchronize(self.device)

"""Export frozen EnemiesMind v0.1.0 PyTorch weights (`stage1c/best_heldout.pt`)
plus exact `obs_encoder.py` config & tables into a compact pure-Rust binary
(`.emw`, format `emw/1`, ~4.09 MB fp32).

Strictly read-only on `runs/enemiesmind_v0_1_0/stage1c/`.

Binary layout (little-endian):
  - magic:      4 bytes  b"EMW1"
  - version:    u32      1
  - header_len: u32      UTF-8 JSON header byte length
  - header:     UTF-8 JSON with `format`, `version`, `n_params`, `cfg`,
                `encoder`, `tensors` (`[{name, shape, offset}]`), `data_bytes`
  - data:       contiguous IEEE-754 f32 LE tensor payload
"""

from __future__ import annotations

import argparse
import hashlib
import json
import pathlib
import struct
import sys
from typing import Any

import numpy as np
import torch

REPO = pathlib.Path(r"D:\SlayTheSpireMind_Sim")
STAGE1C_DIR = REPO / "runs" / "enemiesmind_v0_1_0" / "stage1c"
DEFAULT_CKPT = STAGE1C_DIR / "best_heldout.pt"
DEFAULT_OUT = REPO / "dist_workshop" / "EnemiesMind" / "weights" / "enemiesmind_v0_1_0.emw"

if str(STAGE1C_DIR) not in sys.path:
    sys.path.insert(0, str(STAGE1C_DIR))

from model import EnemiesMindConfig  # noqa: E402
import obs_encoder as OE  # noqa: E402

MAGIC = b"EMW1"
FORMAT_VERSION = 1


def export_emw(ckpt_path: pathlib.Path, out_path: pathlib.Path) -> dict[str, Any]:
    ckpt = torch.load(ckpt_path, map_location="cpu", weights_only=False)
    cfg_dict = ckpt.get("model_cfg") or ckpt.get("cfg") or {}
    cfg = EnemiesMindConfig.from_dict(cfg_dict) if isinstance(cfg_dict, dict) else EnemiesMindConfig()
    cfg.use_fair_intel = True

    state_dict: dict[str, torch.Tensor] = (
        ckpt.get("model_state")
        or ckpt.get("model_state_dict")
        or ckpt.get("model")
        or ckpt
    )

    tensor_entries: list[dict[str, Any]] = []
    chunks: list[bytes] = []
    offset = 0
    total_params = 0

    for name, tensor in state_dict.items():
        arr = np.ascontiguousarray(tensor.detach().cpu().to(torch.float32).numpy(), dtype="<f4")
        if not np.all(np.isfinite(arr)):
            raise ValueError(f"Tensor {name!r} contains non-finite values")
        raw = arr.tobytes(order="C")
        tensor_entries.append(
            {
                "name": str(name),
                "shape": [int(s) for s in arr.shape],
                "offset": int(offset),
            }
        )
        chunks.append(raw)
        offset += len(raw)
        total_params += int(arr.size)

    if total_params != 1_022_820:
        raise ValueError(f"Expected 1,022,820 params, got {total_params}")

    ckpt_sha256 = hashlib.sha256(ckpt_path.read_bytes()).hexdigest()

    encoder_cfg: dict[str, Any] = {
        "max_enemies": int(OE.MAX_ENEMIES),
        "max_candidates": int(OE.MAX_CANDIDATES),
        "max_intel_cards": int(OE.MAX_INTEL_CARDS),
        "max_intel_relics": int(OE.MAX_INTEL_RELICS),
        "monster_vocab_size": int(OE.MONSTER_VOCAB_SIZE),
        "move_vocab_size": int(OE.MOVE_VOCAB_SIZE),
        "card_vocab_size": int(OE.CARD_VOCAB_SIZE),
        "relic_vocab_size": int(OE.RELIC_VOCAB_SIZE),
        "num_characters": int(OE.NUM_CHARACTERS),
        "global_feat_dim": int(OE.GLOBAL_FEAT_DIM),
        "enemy_feat_dim": int(OE.ENEMY_FEAT_DIM),
        "cand_feat_dim": int(OE.CAND_FEAT_DIM),
        "intel_card_feat_dim": int(OE.INTEL_CARD_FEAT_DIM),
        "intel_relic_feat_dim": int(OE.INTEL_RELIC_FEAT_DIM),
        "global_intel_slice": [int(OE.GLOBAL_INTEL_SLICE.start), int(OE.GLOBAL_INTEL_SLICE.stop)],
        "character_to_id": dict(OE.CHARACTER_TO_ID),
        "player_power_slots": dict(OE.PLAYER_POWER_SLOTS),
        "enemy_power_slots": dict(OE.ENEMY_POWER_SLOTS),
        "negative_powers": sorted(str(p) for p in OE.NEGATIVE_POWERS),
    }

    header: dict[str, Any] = {
        "format": "emw/1",
        "version": "v0.1.0",
        "source": ckpt_path.name,
        "source_sha256": ckpt_sha256,
        "n_params": total_params,
        "n_tensors": len(tensor_entries),
        "cfg": cfg.to_dict(),
        "encoder": encoder_cfg,
        "tensors": tensor_entries,
        "data_bytes": offset,
    }

    header_bytes = json.dumps(header, sort_keys=True, separators=(",", ":")).encode("utf-8")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("wb") as f:
        f.write(MAGIC)
        f.write(struct.pack("<II", FORMAT_VERSION, len(header_bytes)))
        f.write(header_bytes)
        for chunk in chunks:
            f.write(chunk)

    out_bytes = out_path.stat().st_size
    out_sha256 = hashlib.sha256(out_path.read_bytes()).hexdigest()
    return {
        "out_path": str(out_path),
        "n_params": total_params,
        "n_tensors": len(tensor_entries),
        "header_bytes": len(header_bytes),
        "data_bytes": offset,
        "total_bytes": out_bytes,
        "sha256": out_sha256,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="Export EnemiesMindNet best_heldout.pt to .emw")
    parser.add_argument("--ckpt", type=pathlib.Path, default=DEFAULT_CKPT)
    parser.add_argument("--out", type=pathlib.Path, default=DEFAULT_OUT)
    args = parser.parse_args()

    info = export_emw(args.ckpt, args.out)
    print(json.dumps(info, indent=2))


if __name__ == "__main__":
    main()

"""EnemiesMind v0.1.0 — Universal Entity-Token Transformer + Candidate Move Scorer.

Compact, fast CUDA policy/value network (`~0.6M-1.0M` parameters):
  - Global / Player token (character embedding + combat/player/power scalars)
  - FairIntelMemory encoder (learned attention-pooled Card & Relic summary tokens;
    strictly zeroed and masked out when `use_fair_intel=False`)
  - Arena Enemy Entity tokens (masked, with `is_acting` & committed-intent features
    for autoregressive multi-monster coordination)
  - 3-layer Pre-LN Transformer Encoder (`d_model=128`, `n_heads=4`, `ffn=384`)
  - Candidate Move Scorer Head (cross-attention over entity tokens + fusion with
    acting-enemy & global context -> masked logits over up to 6 legal candidates)
  - Value Head (`V(s)` over pooled global + acting-enemy + arena summary)
"""

from __future__ import annotations

from dataclasses import asdict, dataclass
from typing import Any

import torch
import torch.nn as nn
import torch.nn.functional as F

from obs_encoder import (
    CAND_FEAT_DIM,
    CARD_VOCAB_SIZE,
    ENEMY_FEAT_DIM,
    GLOBAL_FEAT_DIM,
    GLOBAL_INTEL_SLICE,
    INTEL_CARD_FEAT_DIM,
    INTEL_RELIC_FEAT_DIM,
    MONSTER_VOCAB_SIZE,
    MOVE_VOCAB_SIZE,
    NUM_CHARACTERS,
    RELIC_VOCAB_SIZE,
)

MASK_FILL_VALUE = -1e9


@dataclass
class EnemiesMindConfig:
    d_model: int = 128
    n_layers: int = 3
    n_heads: int = 4
    ffn_dim: int = 384
    char_emb_dim: int = 16
    monster_emb_dim: int = 32
    move_emb_dim: int = 32
    intel_emb_dim: int = 32
    use_fair_intel: bool = True

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> "EnemiesMindConfig":
        return cls(**{k: d[k] for k in cls.__dataclass_fields__ if k in d})


class AttentionPool(nn.Module):
    """Masked single-query learned attention pooling over variable-length sets."""

    def __init__(self, d_model: int) -> None:
        super().__init__()
        self.score = nn.Sequential(
            nn.Linear(d_model, d_model // 2),
            nn.GELU(),
            nn.Linear(d_model // 2, 1),
        )

    def forward(self, x: torch.Tensor, mask: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
        """
        Args:
            x: `[B, L, D]`
            mask: `[B, L]` bool (`True` = valid slot)
        Returns:
            pooled: `[B, D]` (zeros where `any_valid` is False)
            any_valid: `[B]` bool
        """
        any_valid = mask.any(dim=1)  # [B]
        scores = self.score(x).squeeze(-1)  # [B, L]
        scores = scores.masked_fill(~mask, -1e9)
        # Guard all-masked rows against NaN in softmax
        safe_scores = torch.where(any_valid.unsqueeze(1), scores, torch.zeros_like(scores))
        weights = torch.softmax(safe_scores, dim=1)
        weights = weights * mask.to(weights.dtype)
        pooled = torch.bmm(weights.unsqueeze(1), x).squeeze(1)
        pooled = pooled * any_valid.unsqueeze(1).to(pooled.dtype)
        return pooled, any_valid


class PreLNTransformerBlock(nn.Module):
    """Pre-LayerNorm Transformer block using PyTorch Flash/SDPA attention."""

    def __init__(self, d_model: int, n_heads: int, ffn_dim: int) -> None:
        super().__init__()
        assert d_model % n_heads == 0
        self.d_model = d_model
        self.n_heads = n_heads
        self.head_dim = d_model // n_heads

        self.ln1 = nn.LayerNorm(d_model)
        self.qkv = nn.Linear(d_model, 3 * d_model)
        self.proj = nn.Linear(d_model, d_model)

        self.ln2 = nn.LayerNorm(d_model)
        self.ffn = nn.Sequential(
            nn.Linear(d_model, ffn_dim),
            nn.GELU(),
            nn.Linear(ffn_dim, d_model),
        )

    def forward(self, x: torch.Tensor, key_valid_mask: torch.Tensor) -> torch.Tensor:
        """
        Args:
            x: `[B, T, D]`
            key_valid_mask: `[B, T]` bool (`True` = valid token to attend to)
        """
        B, T, D = x.shape
        h = self.ln1(x)
        qkv = self.qkv(h).view(B, T, 3, self.n_heads, self.head_dim)
        q, k, v = qkv.unbind(dim=2)  # each [B, T, H, Hd]
        q = q.transpose(1, 2)  # [B, H, T, Hd]
        k = k.transpose(1, 2)
        v = v.transpose(1, 2)

        # Boolean SDPA mask: True means attend, broadcast to [B, 1, 1, T]
        attn_mask = key_valid_mask[:, None, None, :]
        out = F.scaled_dot_product_attention(q, k, v, attn_mask=attn_mask)
        out = out.transpose(1, 2).contiguous().view(B, T, D)
        x = x + self.proj(out)
        x = x + self.ffn(self.ln2(x))
        return x


class CrossAttentionBlock(nn.Module):
    """Multi-head cross-attention from candidate moves (Q) to entity tokens (K, V)."""

    def __init__(self, d_model: int, n_heads: int) -> None:
        super().__init__()
        assert d_model % n_heads == 0
        self.d_model = d_model
        self.n_heads = n_heads
        self.head_dim = d_model // n_heads

        self.ln_q = nn.LayerNorm(d_model)
        self.ln_kv = nn.LayerNorm(d_model)
        self.q_proj = nn.Linear(d_model, d_model)
        self.kv_proj = nn.Linear(d_model, 2 * d_model)
        self.out_proj = nn.Linear(d_model, d_model)

    def forward(
        self,
        q_in: torch.Tensor,
        kv_in: torch.Tensor,
        kv_valid_mask: torch.Tensor,
    ) -> torch.Tensor:
        """
        Args:
            q_in: `[B, C, D]`
            kv_in: `[B, T, D]`
            kv_valid_mask: `[B, T]` bool (`True` = valid key/value token)
        """
        B, C, D = q_in.shape
        T = kv_in.shape[1]
        q = self.q_proj(self.ln_q(q_in)).view(B, C, self.n_heads, self.head_dim).transpose(1, 2)
        kv = self.kv_proj(self.ln_kv(kv_in)).view(B, T, 2, self.n_heads, self.head_dim)
        k, v = kv.unbind(dim=2)
        k = k.transpose(1, 2)
        v = v.transpose(1, 2)

        attn_mask = kv_valid_mask[:, None, None, :]
        out = F.scaled_dot_product_attention(q, k, v, attn_mask=attn_mask)
        out = out.transpose(1, 2).contiguous().view(B, C, D)
        return q_in + self.out_proj(out)


class EnemiesMindNet(nn.Module):
    """Universal Entity-Token Transformer policy & value network for STS2 enemies."""

    def __init__(self, cfg: EnemiesMindConfig | None = None) -> None:
        super().__init__()
        self.cfg = cfg or EnemiesMindConfig()
        d = self.cfg.d_model

        # --- Embeddings ---
        self.char_emb = nn.Embedding(NUM_CHARACTERS, self.cfg.char_emb_dim)
        self.monster_emb = nn.Embedding(MONSTER_VOCAB_SIZE, self.cfg.monster_emb_dim, padding_idx=0)
        self.move_emb = nn.Embedding(MOVE_VOCAB_SIZE, self.cfg.move_emb_dim, padding_idx=0)
        self.card_emb = nn.Embedding(CARD_VOCAB_SIZE, self.cfg.intel_emb_dim, padding_idx=0)
        self.relic_emb = nn.Embedding(RELIC_VOCAB_SIZE, self.cfg.intel_emb_dim, padding_idx=0)

        # Token type embeddings: 0=Global, 1=IntelCards, 2=IntelRelics, 3=Enemy, 4=ActingEnemy
        self.token_type_emb = nn.Embedding(5, d)

        # --- Token Projectors ---
        self.global_proj = nn.Sequential(
            nn.Linear(GLOBAL_FEAT_DIM + self.cfg.char_emb_dim, d),
            nn.LayerNorm(d),
            nn.GELU(),
            nn.Linear(d, d),
        )
        self.enemy_proj = nn.Sequential(
            nn.Linear(ENEMY_FEAT_DIM + self.cfg.monster_emb_dim, d),
            nn.LayerNorm(d),
            nn.GELU(),
            nn.Linear(d, d),
        )

        # --- FairIntelMemory Encoders ---
        self.intel_card_proj = nn.Sequential(
            nn.Linear(self.cfg.intel_emb_dim + INTEL_CARD_FEAT_DIM, d),
            nn.GELU(),
        )
        self.intel_card_pool = AttentionPool(d)

        self.intel_relic_proj = nn.Sequential(
            nn.Linear(self.cfg.intel_emb_dim + INTEL_RELIC_FEAT_DIM, d),
            nn.GELU(),
        )
        self.intel_relic_pool = AttentionPool(d)

        # --- Entity Transformer Backbone ---
        self.blocks = nn.ModuleList(
            [
                PreLNTransformerBlock(d, self.cfg.n_heads, self.cfg.ffn_dim)
                for _ in range(self.cfg.n_layers)
            ]
        )
        self.final_ln = nn.LayerNorm(d)

        # --- Candidate Move Scorer Head ---
        self.cand_proj = nn.Sequential(
            nn.Linear(CAND_FEAT_DIM + self.cfg.move_emb_dim, d),
            nn.LayerNorm(d),
            nn.GELU(),
            nn.Linear(d, d),
        )
        self.cand_cross_attn = CrossAttentionBlock(d, self.cfg.n_heads)
        self.cand_scorer = nn.Sequential(
            nn.Linear(3 * d, d),
            nn.LayerNorm(d),
            nn.GELU(),
            nn.Linear(d, 1),
        )

        # --- Value Head ---
        self.value_head = nn.Sequential(
            nn.Linear(3 * d, d),
            nn.LayerNorm(d),
            nn.GELU(),
            nn.Linear(d, 1),
        )

        self._init_weights()

    def _init_weights(self) -> None:
        for m in self.modules():
            if isinstance(m, nn.Linear):
                nn.init.orthogonal_(m.weight, gain=1.0)
                if m.bias is not None:
                    nn.init.zeros_(m.bias)
            elif isinstance(m, nn.Embedding):
                nn.init.normal_(m.weight, mean=0.0, std=0.05)
                if m.padding_idx is not None:
                    with torch.no_grad():
                        m.weight[m.padding_idx].zero_()
        # Small output head init for stable initial entropy & value estimates
        nn.init.orthogonal_(self.cand_scorer[-1].weight, gain=0.01)
        nn.init.zeros_(self.cand_scorer[-1].bias)
        nn.init.orthogonal_(self.value_head[-1].weight, gain=1.0)
        nn.init.zeros_(self.value_head[-1].bias)

    def count_parameters(self) -> int:
        return sum(p.numel() for p in self.parameters())

    def forward(self, obs: dict[str, torch.Tensor]) -> tuple[torch.Tensor, torch.Tensor]:
        """Forward pass returning `(masked_logits [B, C], values [B])`."""
        global_feats = obs["global_feats"]
        B = global_feats.shape[0]
        device = global_feats.device
        dtype = global_feats.dtype

        # Strictly zero FairIntel scalars in global_feats when ablation flag is OFF
        if not self.cfg.use_fair_intel:
            global_feats = global_feats.clone()
            global_feats[:, GLOBAL_INTEL_SLICE] = 0.0

        # 1. Global / Player Token [B, 1, D]
        c_emb = self.char_emb(obs["char_id"].clamp(0, NUM_CHARACTERS - 1))
        g_tok = self.global_proj(torch.cat([global_feats, c_emb], dim=-1))
        g_tok = g_tok + self.token_type_emb.weight[0]
        g_tok = g_tok.unsqueeze(1)
        g_valid = torch.ones((B, 1), dtype=torch.bool, device=device)

        # 2. FairIntelMemory Summary Tokens [B, 2, D]
        if self.cfg.use_fair_intel:
            ic_emb = self.card_emb(obs["intel_card_ids"])
            ic_in = torch.cat([ic_emb, obs["intel_card_feats"]], dim=-1)
            ic_h = self.intel_card_proj(ic_in)
            ic_tok, ic_valid = self.intel_card_pool(ic_h, obs["intel_card_mask"])
            ic_tok = (ic_tok + self.token_type_emb.weight[1]) * ic_valid.unsqueeze(1).to(dtype)

            ir_emb = self.relic_emb(obs["intel_relic_ids"])
            ir_in = torch.cat([ir_emb, obs["intel_relic_feats"]], dim=-1)
            ir_h = self.intel_relic_proj(ir_in)
            ir_tok, ir_valid = self.intel_relic_pool(ir_h, obs["intel_relic_mask"])
            ir_tok = (ir_tok + self.token_type_emb.weight[2]) * ir_valid.unsqueeze(1).to(dtype)
        else:
            ic_tok = torch.zeros((B, self.cfg.d_model), dtype=dtype, device=device)
            ir_tok = torch.zeros((B, self.cfg.d_model), dtype=dtype, device=device)
            ic_valid = torch.zeros((B,), dtype=torch.bool, device=device)
            ir_valid = torch.zeros((B,), dtype=torch.bool, device=device)

        intel_toks = torch.stack([ic_tok, ir_tok], dim=1)  # [B, 2, D]
        intel_valid = torch.stack([ic_valid, ir_valid], dim=1)  # [B, 2]

        # 3. Arena Enemy Entity Tokens [B, E, D]
        enemy_mask = obs["enemy_mask"]  # [B, E]
        e_emb = self.monster_emb(obs["enemy_kind_ids"])
        e_tok = self.enemy_proj(torch.cat([obs["enemy_feats"], e_emb], dim=-1))
        # Distinguish acting enemy from non-acting enemies via token type embedding
        is_acting_flag = obs["enemy_feats"][:, :, 0] > 0.5  # [B, E]
        e_type_idx = torch.where(is_acting_flag, 4, 3)
        e_tok = (e_tok + self.token_type_emb(e_type_idx)) * enemy_mask.unsqueeze(-1).to(dtype)

        # 4. Transformer Backbone over [Global, IntelCards, IntelRelics, Enemies...]
        tokens = torch.cat([g_tok, intel_toks, e_tok], dim=1)  # [B, 3 + E, D]
        token_valid = torch.cat([g_valid, intel_valid, enemy_mask], dim=1)  # [B, 3 + E]

        h = tokens
        for blk in self.blocks:
            h = blk(h, token_valid)
        h = self.final_ln(h)

        h_global = h[:, 0, :]  # [B, D]
        h_enemies = h[:, 3:, :]  # [B, E, D]

        # Gather acting enemy representation
        acting_slot = obs["acting_slot"].clamp(0, h_enemies.shape[1] - 1)  # [B]
        batch_idx = torch.arange(B, device=device)
        h_acting = h_enemies[batch_idx, acting_slot, :]  # [B, D]

        # Masked mean over arena enemies
        e_mask_f = enemy_mask.to(dtype).unsqueeze(-1)
        h_enemies_mean = (h_enemies * e_mask_f).sum(dim=1) / e_mask_f.sum(dim=1).clamp(min=1.0)

        # 5. Candidate Move Scorer Head
        cand_mask = obs["cand_mask"]  # [B, C]
        C_slots = cand_mask.shape[1]
        m_emb = self.move_emb(obs["cand_move_ids"])
        c_tok = self.cand_proj(torch.cat([obs["cand_feats"], m_emb], dim=-1))  # [B, C, D]
        c_ctx = self.cand_cross_attn(c_tok, h, token_valid)  # [B, C, D]

        g_exp = h_global.unsqueeze(1).expand(B, C_slots, -1)
        a_exp = h_acting.unsqueeze(1).expand(B, C_slots, -1)
        logits = self.cand_scorer(torch.cat([c_ctx, a_exp, g_exp], dim=-1)).squeeze(-1)  # [B, C]
        logits = logits.masked_fill(~cand_mask, MASK_FILL_VALUE)

        # 6. Value Head
        values = self.value_head(torch.cat([h_global, h_acting, h_enemies_mean], dim=-1)).squeeze(-1)
        return logits, values

    def get_action_and_value(
        self,
        obs: dict[str, torch.Tensor],
        action: torch.Tensor | None = None,
        *,
        greedy: bool = False,
    ) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor, torch.Tensor]:
        """Compute `(action, log_prob, entropy, value)` with strict legal-action masking."""
        logits, values = self.forward(obs)
        cand_mask = obs["cand_mask"]

        # Exact masked log-softmax in fp32 for numerical stability
        logits_fp32 = logits.float().masked_fill(~cand_mask, float("-inf"))
        log_probs = torch.log_softmax(logits_fp32, dim=-1)
        probs = torch.exp(log_probs)
        # Zero out any numerical residual on masked slots
        probs = torch.where(cand_mask, probs, torch.zeros_like(probs))

        if action is None:
            if greedy:
                action = logits_fp32.argmax(dim=-1)
            else:
                action = torch.multinomial(probs, num_samples=1).squeeze(-1)

        chosen_log_prob = log_probs.gather(-1, action.unsqueeze(-1)).squeeze(-1)
        # Masked entropy: -sum_{legal} p * log(p)
        ent_terms = torch.where(cand_mask, probs * log_probs, torch.zeros_like(probs))
        entropy = -ent_terms.sum(dim=-1)
        return action, chosen_log_prob, entropy, values.float()

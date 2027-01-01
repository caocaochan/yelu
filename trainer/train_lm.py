#!/usr/bin/env python3
"""Train the compact ~7.4M-parameter Bilingual (Simplified ZH + EN context) Causal Transformer
matching `crates/ime-core/src/neural.rs` byte-for-byte.

Features:
- Pre-Norm RMSNorm + RoPE + Multi-Head Attention + SwiGLU FFN + Tied Embeddings
- Chinese-focused loss weighting (extra weight on Simplified Chinese target tokens since
  proactive predictions are Chinese-only, while English tokens still train cleanly for context!)
- Runs fast on a single RTX 5070 (12 GB) in bf16 mixed precision

Example:
  python trainer/train_lm.py --data-dir data/shards --out-dir checkpoints/ime_8m --steps 15000
"""

from __future__ import annotations

import argparse
import json
import math
import time
from dataclasses import asdict, dataclass
from pathlib import Path

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F


@dataclass
class ImeModelConfig:
    vocab_size: int = 16384
    d_model: int = 256
    n_layers: int = 4
    n_heads: int = 4
    n_kv_heads: int = 4
    ffn_dim: int = 688
    max_seq_len: int = 64


class RMSNorm(nn.Module):
    def __init__(self, dim: int, eps: float = 1e-5):
        super().__init__()
        self.eps = eps
        self.weight = nn.Parameter(torch.ones(dim))

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        norm = x.pow(2).mean(-1, keepdim=True).add(self.eps).rsqrt()
        return x * norm * self.weight


def precompute_rope(max_seq_len: int, head_dim: int, device: torch.device):
    half = head_dim // 2
    freqs = 1.0 / (10000.0 ** (torch.arange(0, half, device=device, dtype=torch.float32) * 2.0 / head_dim))
    pos = torch.arange(max_seq_len, device=device, dtype=torch.float32)
    angles = torch.outer(pos, freqs)
    return torch.cos(angles), torch.sin(angles)


def apply_rope(x: torch.Tensor, cos: torch.Tensor, sin: torch.Tensor) -> torch.Tensor:
    # x: [B, T, H, D]
    half = x.shape[-1] // 2
    x0, x1 = x[..., :half], x[..., half:]
    c = cos[: x.shape[1]].unsqueeze(0).unsqueeze(2)
    s = sin[: x.shape[1]].unsqueeze(0).unsqueeze(2)
    return torch.cat([x0 * c - x1 * s, x0 * s + x1 * c], dim=-1)


class TransformerBlock(nn.Module):
    def __init__(self, cfg: ImeModelConfig):
        super().__init__()
        self.cfg = cfg
        head_dim = cfg.d_model // cfg.n_heads
        kv_dim = cfg.n_kv_heads * head_dim

        self.attn_norm = RMSNorm(cfg.d_model)
        self.wq = nn.Linear(cfg.d_model, cfg.d_model, bias=False)
        self.wk = nn.Linear(cfg.d_model, kv_dim, bias=False)
        self.wv = nn.Linear(cfg.d_model, kv_dim, bias=False)
        self.wo = nn.Linear(cfg.d_model, cfg.d_model, bias=False)

        self.ffn_norm = RMSNorm(cfg.d_model)
        self.w_gate = nn.Linear(cfg.d_model, cfg.ffn_dim, bias=False)
        self.w_up = nn.Linear(cfg.d_model, cfg.ffn_dim, bias=False)
        self.w_down = nn.Linear(cfg.ffn_dim, cfg.d_model, bias=False)

    def forward(self, x: torch.Tensor, cos: torch.Tensor, sin: torch.Tensor) -> torch.Tensor:
        b, t, d = x.shape
        head_dim = d // self.cfg.n_heads

        h = self.attn_norm(x)
        q = self.wq(h).view(b, t, self.cfg.n_heads, head_dim)
        k = self.wk(h).view(b, t, self.cfg.n_kv_heads, head_dim)
        v = self.wv(h).view(b, t, self.cfg.n_kv_heads, head_dim)

        q = apply_rope(q, cos, sin).transpose(1, 2)
        k = apply_rope(k, cos, sin).transpose(1, 2)
        v = v.transpose(1, 2)

        if self.cfg.n_kv_heads != self.cfg.n_heads:
            rep = self.cfg.n_heads // self.cfg.n_kv_heads
            k = k.repeat_interleave(rep, dim=1)
            v = v.repeat_interleave(rep, dim=1)

        y = F.scaled_dot_product_attention(q, k, v, is_causal=True)
        y = y.transpose(1, 2).contiguous().view(b, t, d)
        x = x + self.wo(y)

        h2 = self.ffn_norm(x)
        x = x + self.w_down(F.silu(self.w_gate(h2)) * self.w_up(h2))
        return x


class ImeCausalTransformer(nn.Module):
    def __init__(self, cfg: ImeModelConfig):
        super().__init__()
        self.cfg = cfg
        self.tok_embeddings = nn.Embedding(cfg.vocab_size, cfg.d_model)
        self.layers = nn.ModuleList([TransformerBlock(cfg) for _ in range(cfg.n_layers)])
        self.final_norm = RMSNorm(cfg.d_model)

        self.apply(self._init_weights)

    def _init_weights(self, m: nn.Module):
        if isinstance(m, (nn.Linear, nn.Embedding)):
            nn.init.normal_(m.weight, mean=0.0, std=0.02)

    def forward(self, idx: torch.Tensor) -> torch.Tensor:
        cos, sin = precompute_rope(self.cfg.max_seq_len, self.cfg.d_model // self.cfg.n_heads, idx.device)
        x = self.tok_embeddings(idx)
        for layer in self.layers:
            x = layer(x, cos, sin)
        x = self.final_norm(x)
        # Tied LM head (matches `neural.rs` exactly!)
        return F.linear(x, self.tok_embeddings.weight)


def sample_batch(data: np.memmap, batch_size: int, seq_len: int, device: torch.device):
    max_start = len(data) - seq_len - 1
    starts = np.random.randint(0, max_start, size=batch_size)
    x = np.stack([data[s : s + seq_len].astype(np.int64) for s in starts])
    y = np.stack([data[s + 1 : s + seq_len + 1].astype(np.int64) for s in starts])
    return torch.from_numpy(x).to(device, non_blocking=True), torch.from_numpy(y).to(device, non_blocking=True)


def build_chinese_token_weights(vocab: list[str], zh_weight: float, device: torch.device) -> torch.Tensor:
    """Give Simplified Chinese target tokens higher loss weight since proactive prediction is Chinese-only."""
    weights = torch.ones(len(vocab), dtype=torch.float32, device=device)
    for i, tok in enumerate(vocab):
        if any("\u4e00" <= ch <= "\u9fff" for ch in tok):
            weights[i] = zh_weight
        elif tok.startswith("<PAD_") or tok == "<UNK>":
            weights[i] = 0.05
    return weights


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--data-dir", type=Path, default=Path("data/shards_v2"))
    parser.add_argument("--out-dir", type=Path, default=Path("checkpoints/ime_12m"))
    parser.add_argument("--steps", type=int, default=22000)
    parser.add_argument("--batch-size", type=int, default=128)
    parser.add_argument("--lr", type=float, default=1.2e-3)
    parser.add_argument("--d-model", type=int, default=320)
    parser.add_argument("--n-layers", type=int, default=6)
    parser.add_argument("--n-heads", type=int, default=8)
    parser.add_argument("--n-kv-heads", type=int, default=4)
    parser.add_argument("--ffn-dim", type=int, default=864)
    parser.add_argument("--zh-loss-weight", type=float, default=1.5)
    parser.add_argument("--eval-interval", type=int, default=1000)
    args = parser.parse_args()

    device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
    vocab = json.loads((args.data_dir / "vocab.json").read_text(encoding="utf-8"))
    cfg = ImeModelConfig(
        vocab_size=len(vocab),
        d_model=args.d_model,
        n_layers=args.n_layers,
        n_heads=args.n_heads,
        n_kv_heads=args.n_kv_heads,
        ffn_dim=args.ffn_dim,
    )
    model = ImeCausalTransformer(cfg).to(device)

    n_params = sum(p.numel() for p in model.parameters())
    print(f"Training ImeCausalTransformer ({n_params / 1e6:.2f}M params) on {device}")

    train_data = np.memmap(args.data_dir / "train.bin", dtype=np.uint16, mode="r")
    val_data = np.memmap(args.data_dir / "val.bin", dtype=np.uint16, mode="r")
    token_weights = build_chinese_token_weights(vocab, args.zh_loss_weight, device)

    optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, betas=(0.9, 0.95), weight_decay=0.05)
    use_amp = device.type == "cuda"
    amp_dtype = torch.bfloat16 if (use_amp and torch.cuda.is_bf16_supported()) else torch.float16

    args.out_dir.mkdir(parents=True, exist_ok=True)
    best_val = float("inf")
    t0 = time.time()

    for step in range(1, args.steps + 1):
        # Linear warmup (5%) + cosine decay
        warmup = max(100, args.steps // 20)
        if step < warmup:
            lr = args.lr * (step / warmup)
        else:
            prog = (step - warmup) / max(1, args.steps - warmup)
            lr = args.lr * (0.1 + 0.45 * (1.0 + math.cos(math.pi * prog)))
        for pg in optimizer.param_groups:
            pg["lr"] = lr

        x, y = sample_batch(train_data, args.batch_size, cfg.max_seq_len, device)
        optimizer.zero_grad(set_to_none=True)
        with torch.amp.autocast(device_type=device.type, dtype=amp_dtype, enabled=use_amp):
            logits = model(x)
            loss = F.cross_entropy(logits.view(-1, cfg.vocab_size), y.view(-1), weight=token_weights)
        loss.backward()
        torch.nn.utils.clip_grad_norm_(model.parameters(), 1.0)
        optimizer.step()

        if step % 100 == 0 or step == 1:
            dt = time.time() - t0
            print(f"step {step:6d}/{args.steps} | train_loss={loss.item():.4f} | lr={lr:.2e} | elapsed={dt:.1f}s")

        if step % args.eval_interval == 0 or step == args.steps:
            model.eval()
            val_losses = []
            with torch.no_grad():
                for _ in range(25):
                    vx, vy = sample_batch(val_data, args.batch_size, cfg.max_seq_len, device)
                    with torch.amp.autocast(device_type=device.type, dtype=amp_dtype, enabled=use_amp):
                        vlogits = model(vx)
                        vloss = F.cross_entropy(vlogits.view(-1, cfg.vocab_size), vy.view(-1))
                    val_losses.append(vloss.item())
            val_loss = float(np.mean(val_losses))
            val_ppl = math.exp(min(20.0, val_loss))
            print(f"  [eval] step={step} | val_loss={val_loss:.4f} | val_ppl={val_ppl:.2f}")
            model.train()

            if val_loss < best_val:
                best_val = val_loss
                ckpt = {
                    "config": asdict(cfg),
                    "vocab": vocab,
                    "state_dict": model.state_dict(),
                    "val_loss": val_loss,
                    "step": step,
                }
                torch.save(ckpt, args.out_dir / "best.pt")
                print(f"  [save] new best checkpoint -> {args.out_dir / 'best.pt'}")


if __name__ == "__main__":
    main()

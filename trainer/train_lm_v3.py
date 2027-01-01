#!/usr/bin/env python3
"""Train LingType 0.3.0 20M-parameter (8L x 384d, GQA 8Q/4KV, ffn=1024, max_seq_len=128)
Causal Transformer matching `crates/ime-core/src/neural.rs` byte-for-byte, with:
  1. Exact document-boundary causal attention masking (zero cross-<BOS> bleed!)
  2. Longer 128-token conversational context window
  3. Stage-1 high-speed bf16 pretraining on `data/shards_v3` (~200M clean jieba tokens)
  4. Stage-2 exact 1-to-1 Knowledge Distillation from `Qwen/Qwen2.5-3B` (sliced LM-head
     projection over the exact aligned 16,384-token student vocab!)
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
    d_model: int = 384
    n_layers: int = 8
    n_heads: int = 8
    n_kv_heads: int = 4
    ffn_dim: int = 1024
    max_seq_len: int = 128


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
    half = x.shape[-1] // 2
    x0, x1 = x[..., :half], x[..., half:]
    c = cos[: x.shape[1]].unsqueeze(0).unsqueeze(2)
    s = sin[: x.shape[1]].unsqueeze(0).unsqueeze(2)
    return torch.cat([x0 * c - x1 * s, x0 * s + x1 * c], dim=-1)


def build_doc_causal_mask(idx: torch.Tensor, bos_id: int) -> torch.Tensor:
    """Boolean attention mask `[B, 1, T, T]` that enforces BOTH causal order AND
    zero cross-document attention across `<BOS>` boundaries!"""
    b, t = idx.shape
    doc_ids = (idx == bos_id).cumsum(dim=1)  # [B, T]
    same_doc = doc_ids.unsqueeze(2) == doc_ids.unsqueeze(1)  # [B, T, T]
    causal = torch.tril(torch.ones((t, t), dtype=torch.bool, device=idx.device)).unsqueeze(0)
    return (same_doc & causal).unsqueeze(1)  # [B, 1, T, T]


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

    def forward(
        self,
        x: torch.Tensor,
        cos: torch.Tensor,
        sin: torch.Tensor,
        attn_mask: torch.Tensor | None,
    ) -> torch.Tensor:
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

        if attn_mask is not None:
            y = F.scaled_dot_product_attention(q, k, v, attn_mask=attn_mask)
        else:
            y = F.scaled_dot_product_attention(q, k, v, is_causal=True)
        y = y.transpose(1, 2).contiguous().view(b, t, d)
        x = x + self.wo(y)

        h2 = self.ffn_norm(x)
        x = x + self.w_down(F.silu(self.w_gate(h2)) * self.w_up(h2))
        return x


class ImeCausalTransformer(nn.Module):
    def __init__(self, cfg: ImeModelConfig, bos_id: int = 0):
        super().__init__()
        self.cfg = cfg
        self.bos_id = bos_id
        self.tok_embeddings = nn.Embedding(cfg.vocab_size, cfg.d_model)
        self.layers = nn.ModuleList([TransformerBlock(cfg) for _ in range(cfg.n_layers)])
        self.final_norm = RMSNorm(cfg.d_model)
        self.apply(self._init_weights)

    def _init_weights(self, m: nn.Module):
        if isinstance(m, (nn.Linear, nn.Embedding)):
            nn.init.normal_(m.weight, mean=0.0, std=0.02)

    def forward(self, idx: torch.Tensor, use_doc_mask: bool = True) -> torch.Tensor:
        cos, sin = precompute_rope(self.cfg.max_seq_len, self.cfg.d_model // self.cfg.n_heads, idx.device)
        attn_mask = build_doc_causal_mask(idx, self.bos_id) if use_doc_mask else None
        x = self.tok_embeddings(idx)
        for layer in self.layers:
            x = layer(x, cos, sin, attn_mask)
        x = self.final_norm(x)
        return F.linear(x, self.tok_embeddings.weight)


def sample_batch(
    data: np.memmap,
    batch_size: int,
    seq_len: int,
    device: torch.device,
    doc_split_prob: float = 0.0,
    bos_id: int = 0,
    app_gen_id: int = 2,
    app_doc_id: int = 5,
):
    max_start = len(data) - seq_len - 1
    starts = np.random.randint(0, max_start, size=batch_size)
    x = np.stack([data[s : s + seq_len].astype(np.int64) for s in starts])
    y = np.stack([data[s + 1 : s + seq_len + 1].astype(np.int64) for s in starts])
    if doc_split_prob > 0.0:
        # Route a fraction of formal `<APP_GEN>` docs (Zhihu-KOL + fineweb-2) to `<APP_DOC>`
        # so `<APP_DOC>` learns proper Document-mode conditioning instead of staying untrained!
        is_gen = (x == app_gen_id)
        if is_gen.any():
            # Only flip `<APP_GEN>` tokens immediately following `<BOS>` (or at pos 0)
            prev_bos = np.zeros_like(is_gen)
            prev_bos[:, 0] = True
            prev_bos[:, 1:] = (x[:, :-1] == bos_id)
            flip = is_gen & prev_bos & (np.random.random(x.shape) < doc_split_prob)
            x[flip] = app_doc_id
    return torch.from_numpy(x).to(device, non_blocking=True), torch.from_numpy(y).to(device, non_blocking=True)


def build_chinese_token_weights(vocab: list[str], zh_weight: float, device: torch.device) -> torch.Tensor:
    weights = torch.ones(len(vocab), dtype=torch.float32, device=device)
    for i, tok in enumerate(vocab):
        if any("\u4e00" <= ch <= "\u9fff" for ch in tok):
            weights[i] = zh_weight
        elif tok.startswith("<") and tok.endswith(">"):
            weights[i] = 0.05
    return weights


def evaluate(
    model: ImeCausalTransformer,
    val_data: np.memmap,
    batch_size: int,
    seq_len: int,
    bos_id: int,
    device: torch.device,
    amp_dtype: torch.dtype,
    n_batches: int = 30,
) -> tuple[float, float]:
    """Evaluate clean validation loss & perplexity (ignoring cross-document targets where y == BOS)."""
    model.eval()
    losses = []
    # Use fixed deterministic validation slices for rock-solid apples-to-apples comparisons!
    rng = np.random.RandomState(12345)
    max_start = len(val_data) - seq_len - 1
    with torch.no_grad():
        for _ in range(n_batches):
            starts = rng.randint(0, max_start, size=batch_size)
            vx = torch.from_numpy(np.stack([val_data[s : s + seq_len].astype(np.int64) for s in starts])).to(device)
            vy = torch.from_numpy(np.stack([val_data[s + 1 : s + seq_len + 1].astype(np.int64) for s in starts])).to(device)
            # Ignore `<BOS>` and domain-tag positions right after `<BOS>` in val loss
            vy_masked = vy.clone()
            vy_masked[(vy <= 5)] = -100
            with torch.amp.autocast(device_type=device.type, dtype=amp_dtype, enabled=device.type == "cuda"):
                vlogits = model(vx, use_doc_mask=True)
                vloss = F.cross_entropy(vlogits.view(-1, model.cfg.vocab_size), vy_masked.view(-1), ignore_index=-100)
            losses.append(vloss.item())
    model.train()
    val_loss = float(np.mean(losses))
    return val_loss, math.exp(min(20.0, val_loss))


def load_distill_teacher(teacher_name: str, qwen_map: list[int], device: torch.device, amp_dtype: torch.dtype):
    """Load frozen Qwen2.5 teacher in bf16 and extract the exact 16,384-row LM-head projection
    corresponding 1-to-1 to our student vocabulary (9x faster & 9x less VRAM than full 152K head!)."""
    from transformers import AutoModelForCausalLM

    print(f"Loading frozen distillation teacher `{teacher_name}` in {amp_dtype}...", flush=True)
    teacher = AutoModelForCausalLM.from_pretrained(
        teacher_name, dtype=amp_dtype, local_files_only=True
    ).to(device)
    teacher.eval()
    for p in teacher.parameters():
        p.requires_grad_(False)

    eos_id = teacher.config.eos_token_id
    if isinstance(eos_id, list):
        eos_id = eos_id[0]
    eos_id = int(eos_id or 151643)

    # Student ID -> Qwen input ID (special tokens map to Qwen's eos/bos separator)
    s2t_input = torch.tensor([qid if qid >= 0 else eos_id for qid in qwen_map], dtype=torch.long, device=device)
    valid_student_ids = torch.tensor([i for i, qid in enumerate(qwen_map) if qid >= 0], dtype=torch.long, device=device)
    valid_qwen_ids = torch.tensor([qid for qid in qwen_map if qid >= 0], dtype=torch.long, device=device)

    # Slice teacher LM head weight ONLY for the aligned student tokens -> [N_valid, d_teacher]
    lm_head_w = teacher.get_output_embeddings().weight.detach()
    sub_head_w = lm_head_w[valid_qwen_ids].to(device=device, dtype=amp_dtype).contiguous()
    # Free full 152K lm_head weight if not tied? (Keep model intact; sub_head_w is only ~64 MB!)
    print(
        f"Teacher ready! Aligned vocab: {len(valid_student_ids):,}/{len(qwen_map):,} | "
        f"VRAM used: {torch.cuda.memory_allocated() / 1e9:.2f} GB",
        flush=True,
    )
    return teacher.model, sub_head_w, s2t_input, valid_student_ids


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--data-dir", type=Path, default=Path("data/shards_v3"))
    parser.add_argument("--mix-distill-bin", type=Path, default=None, help="Optional sequence-distilled Qwen2.5 token shard to mix into training batches")
    parser.add_argument("--mix-distill-ratio", type=float, default=0.10, help="Fraction of each batch sampled from --mix-distill-bin (kept <= 0.12 to avoid oversampling)")
    parser.add_argument("--out-dir", type=Path, default=Path("checkpoints/ime_20m"))
    parser.add_argument("--init-from", type=Path, default=None, help="Optional Stage-1 checkpoint to warm-start from")
    parser.add_argument("--distill-teacher", type=str, default="", help="Optional HF teacher (e.g. Qwen/Qwen2.5-3B)")
    parser.add_argument("--distill-alpha", type=float, default=0.70, help="KL weight vs hard CE loss")
    parser.add_argument("--distill-temp", type=float, default=2.0, help="Softmax temperature for KL distillation")
    parser.add_argument("--steps", type=int, default=24000)
    parser.add_argument("--batch-size", type=int, default=64)
    parser.add_argument("--grad-accum", type=int, default=1)
    parser.add_argument("--lr", type=float, default=1.0e-3)
    parser.add_argument("--d-model", type=int, default=384)
    parser.add_argument("--n-layers", type=int, default=8)
    parser.add_argument("--n-heads", type=int, default=8)
    parser.add_argument("--n-kv-heads", type=int, default=4)
    parser.add_argument("--ffn-dim", type=int, default=1024)
    parser.add_argument("--max-seq-len", type=int, default=128)
    parser.add_argument("--zh-loss-weight", type=float, default=1.5)
    parser.add_argument("--doc-split-prob", type=float, default=0.50, help="Fraction of <APP_GEN> docs routed to <APP_DOC> during training")
    parser.add_argument("--eval-interval", type=int, default=1000)
    args = parser.parse_args()

    device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
    use_amp = device.type == "cuda"
    amp_dtype = torch.bfloat16 if (use_amp and torch.cuda.is_bf16_supported()) else torch.float16

    vocab = json.loads((args.data_dir / "vocab.json").read_text(encoding="utf-8"))
    bos_id = vocab.index("<BOS>") if "<BOS>" in vocab else 0

    if args.init_from is not None:
        init_ckpt = torch.load(args.init_from, map_location="cpu", weights_only=False)
        cfg = ImeModelConfig(**init_ckpt["config"])
        model = ImeCausalTransformer(cfg, bos_id=bos_id).to(device)
        model.load_state_dict(init_ckpt["state_dict"])
        # If `<APP_DOC>` was never trained in the warm-start checkpoint (norm >> `<APP_GEN>`),
        # warm-initialize `<APP_DOC>` from `<APP_GEN>` so Document-mode training starts clean!
        if "<APP_DOC>" in vocab and "<APP_GEN>" in vocab:
            doc_id = vocab.index("<APP_DOC>")
            gen_id = vocab.index("<APP_GEN>")
            with torch.no_grad():
                doc_n = model.tok_embeddings.weight[doc_id].norm().item()
                gen_n = model.tok_embeddings.weight[gen_id].norm().item()
                if doc_n > gen_n * 1.45:
                    model.tok_embeddings.weight[doc_id].copy_(model.tok_embeddings.weight[gen_id])
                    print(f"  [warm-init] copied untrained <APP_DOC> (norm={doc_n:.2f}) from <APP_GEN> (norm={gen_n:.2f})", flush=True)
        print(f"Warm-started from `{args.init_from}` (prev val_loss={init_ckpt.get('val_loss', 0):.4f})", flush=True)
    else:
        cfg = ImeModelConfig(
            vocab_size=len(vocab),
            d_model=args.d_model,
            n_layers=args.n_layers,
            n_heads=args.n_heads,
            n_kv_heads=args.n_kv_heads,
            ffn_dim=args.ffn_dim,
            max_seq_len=args.max_seq_len,
        )
        model = ImeCausalTransformer(cfg, bos_id=bos_id).to(device)

    n_params = sum(p.numel() for p in model.parameters())
    mode_str = f"DISTILL({args.distill_teacher})" if args.distill_teacher else "PRETRAIN"
    print(
        f"[{mode_str}] ImeCausalTransformer ({n_params / 1e6:.2f}M params, "
        f"{cfg.n_layers}L x {cfg.d_model}d, seq={cfg.max_seq_len}) on {device}",
        flush=True,
    )

    train_data = np.memmap(args.data_dir / "train.bin", dtype=np.uint16, mode="r")
    val_data = np.memmap(args.data_dir / "val.bin", dtype=np.uint16, mode="r")
    distill_data = None
    if args.mix_distill_bin is not None and args.mix_distill_bin.exists():
        distill_data = np.memmap(args.mix_distill_bin, dtype=np.uint16, mode="r")
        print(
            f"Mixing sequence-distilled Qwen2.5 corpus `{args.mix_distill_bin}` "
            f"({len(distill_data):,} tokens) at ratio={args.mix_distill_ratio:.2f}",
            flush=True,
        )
    token_weights = build_chinese_token_weights(vocab, args.zh_loss_weight, device)

    teacher_backbone = None
    sub_head_w = None
    s2t_input = None
    valid_student_ids = None
    if args.distill_teacher:
        qwen_map = json.loads((args.data_dir / "qwen_token_map.json").read_text(encoding="utf-8"))
        teacher_backbone, sub_head_w, s2t_input, valid_student_ids = load_distill_teacher(
            args.distill_teacher, qwen_map, device, amp_dtype
        )

    optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, betas=(0.9, 0.95), weight_decay=0.05)
    args.out_dir.mkdir(parents=True, exist_ok=True)

    # Evaluate initial checkpoint before Stage-2 distillation so we see exact delta!
    best_val = float("inf")
    if args.init_from is not None:
        v0, p0 = evaluate(model, val_data, max(16, args.batch_size), cfg.max_seq_len, bos_id, device, amp_dtype)
        best_val = v0
        print(f"  [init-eval] val_loss={v0:.4f} | val_ppl={p0:.2f}", flush=True)

    t0 = time.time()
    warmup = max(100, args.steps // 20)
    T = args.distill_temp
    alpha = args.distill_alpha

    for step in range(1, args.steps + 1):
        if step < warmup:
            lr = args.lr * (step / warmup)
        else:
            prog = (step - warmup) / max(1, args.steps - warmup)
            lr = args.lr * (0.08 + 0.46 * (1.0 + math.cos(math.pi * prog)))
        for pg in optimizer.param_groups:
            pg["lr"] = lr

        optimizer.zero_grad(set_to_none=True)
        step_loss = 0.0
        step_kl = 0.0

        for _ in range(args.grad_accum):
            if distill_data is not None and args.mix_distill_ratio > 0.0:
                n_distill = max(1, int(args.batch_size * args.mix_distill_ratio))
                n_real = args.batch_size - n_distill
                x1, y1 = sample_batch(train_data, n_real, cfg.max_seq_len, device, args.doc_split_prob)
                x2, y2 = sample_batch(distill_data, n_distill, cfg.max_seq_len, device, args.doc_split_prob)
                x = torch.cat([x1, x2], dim=0)
                y = torch.cat([y1, y2], dim=0)
            else:
                x, y = sample_batch(train_data, args.batch_size, cfg.max_seq_len, device, args.doc_split_prob)
            # Mask out `<BOS>` and domain tags from CE target so we never waste capacity predicting doc breaks
            y_ce = y.clone()
            y_ce[y <= 5] = -100

            with torch.amp.autocast(device_type=device.type, dtype=amp_dtype, enabled=use_amp):
                s_logits = model(x, use_doc_mask=True)
                ce_loss = F.cross_entropy(
                    s_logits.view(-1, cfg.vocab_size),
                    y_ce.view(-1),
                    weight=token_weights,
                    ignore_index=-100,
                )

                if teacher_backbone is not None:
                    with torch.no_grad():
                        q_in = s2t_input[x]
                        # Enforce the EXACT same `<BOS>` document-boundary causal attention mask on the
                        # Qwen teacher so unrelated preceding documents never bleed into soft targets!
                        B_t, T_t = x.shape
                        doc_ids = (x == 0).cumsum(dim=1)
                        causal = torch.tril(torch.ones((T_t, T_t), dtype=torch.bool, device=device))
                        same_doc = doc_ids.unsqueeze(2) == doc_ids.unsqueeze(1)
                        allow = same_doc & causal.unsqueeze(0)
                        teacher_mask = torch.zeros((B_t, 1, T_t, T_t), dtype=amp_dtype, device=device)
                        teacher_mask.masked_fill_(~allow.unsqueeze(1), torch.finfo(amp_dtype).min)
                        t_hidden = teacher_backbone(
                            input_ids=q_in,
                            attention_mask=teacher_mask,
                            use_cache=False,
                        ).last_hidden_state
                        t_logits = F.linear(t_hidden, sub_head_w)  # [B, T, N_valid]

                    # Compute exact KL(softmax(t_logits/T) || softmax(s_logits_valid/T)) on all non-special positions!
                    pos_mask = (y > 5) & (x > 5)
                    if pos_mask.any():
                        s_sub = s_logits[:, :, valid_student_ids][pos_mask].float()
                        t_sub = t_logits[pos_mask].float()
                        kl_loss = F.kl_div(
                            F.log_softmax(s_sub / T, dim=-1),
                            F.softmax(t_sub / T, dim=-1),
                            reduction="batchmean",
                        ) * (T * T)
                    else:
                        kl_loss = torch.zeros((), device=device)
                    loss = (1.0 - alpha) * ce_loss + alpha * kl_loss
                    step_kl += kl_loss.item() / args.grad_accum
                else:
                    loss = ce_loss

                loss_scaled = loss / args.grad_accum

            loss_scaled.backward()
            step_loss += loss.item() / args.grad_accum

        torch.nn.utils.clip_grad_norm_(model.parameters(), 1.0)
        optimizer.step()

        if step % 100 == 0 or step == 1:
            dt = time.time() - t0
            extra = f" | kl={step_kl:.4f}" if teacher_backbone is not None else ""
            print(
                f"step {step:6d}/{args.steps} | loss={step_loss:.4f}{extra} | lr={lr:.2e} | elapsed={dt:.1f}s",
                flush=True,
            )

        if step % args.eval_interval == 0 or step == args.steps:
            val_loss, val_ppl = evaluate(
                model, val_data, max(16, args.batch_size), cfg.max_seq_len, bos_id, device, amp_dtype
            )
            print(f"  [eval] step={step} | val_loss={val_loss:.4f} | val_ppl={val_ppl:.2f}", flush=True)

            if val_loss < best_val:
                best_val = val_loss
                ckpt = {
                    "config": asdict(cfg),
                    "vocab": vocab,
                    "state_dict": model.state_dict(),
                    "val_loss": val_loss,
                    "val_ppl": val_ppl,
                    "step": step,
                }
                torch.save(ckpt, args.out_dir / "best.pt")
                print(f"  [save] new best checkpoint -> {args.out_dir / 'best.pt'} (val_ppl={val_ppl:.2f})", flush=True)


if __name__ == "__main__":
    main()

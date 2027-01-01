#!/usr/bin/env python3
"""Export a trained PyTorch checkpoint (`best.pt`) to the compact pure-Rust INT8 binary
format (`.imelm`, magic `IMELM001`) consumed directly by `crates/ime-core/src/neural.rs`.

Example:
  python trainer/export_imelm.py --ckpt checkpoints/ime_8m/best.pt --out data/models/ime_8m_int8.imelm
"""

from __future__ import annotations

import argparse
import struct
from pathlib import Path

import numpy as np
import torch

IMELM_MAGIC = b"IMELM001"


def quantize_rowwise_int8(tensor: torch.Tensor) -> tuple[np.ndarray, np.ndarray]:
    """Per-row symmetric INT8 quantization matching `QuantMatrix::from_f32` in `neural.rs`."""
    arr = tensor.detach().float().cpu().numpy()
    assert arr.ndim == 2, f"expected 2D matrix, got shape {arr.shape}"
    max_abs = np.max(np.abs(arr), axis=1)
    scales = np.where(max_abs > 1e-8, max_abs / 127.0, 1.0 / 127.0).astype(np.float32)
    q = np.clip(np.rint(arr / scales[:, None]), -127, 127).astype(np.int8)
    return q, scales


def write_quant_matrix(f, tensor: torch.Tensor) -> None:
    q, scales = quantize_rowwise_int8(tensor)
    rows, cols = q.shape
    f.write(struct.pack("<II", rows, cols))
    f.write(scales.tobytes())
    f.write(q.tobytes())


def write_f32_vec(f, tensor: torch.Tensor) -> None:
    arr = tensor.detach().float().cpu().numpy().astype(np.float32)
    assert arr.ndim == 1
    f.write(arr.tobytes())


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--ckpt", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--check-quant-err", action="store_true", help="Report per-tensor weight quantization SQNR / max error")
    args = parser.parse_args()

    ckpt = torch.load(args.ckpt, map_location="cpu", weights_only=False)
    cfg = ckpt["config"]
    vocab: list[str] = ckpt["vocab"]
    sd: dict[str, torch.Tensor] = ckpt["state_dict"]

    quant_sqnrs: list[tuple[str, float]] = []
    if args.check_quant_err:
        for name, t in sd.items():
            if t.ndim == 2:
                q, scales = quantize_rowwise_int8(t)
                orig = t.detach().float().cpu().numpy()
                deq = q.astype(np.float32) * scales[:, None]
                sig = float(np.mean(orig * orig)) + 1e-12
                err = float(np.mean((orig - deq) ** 2)) + 1e-12
                sqnr_db = 10.0 * np.log10(sig / err)
                quant_sqnrs.append((name, sqnr_db))
        if quant_sqnrs:
            worst_name, worst_db = min(quant_sqnrs, key=lambda x: x[1])
            avg_db = float(np.mean([db for _, db in quant_sqnrs]))
            print(f"INT8 weight quantization check: avg SQNR = {avg_db:.2f} dB | worst = {worst_db:.2f} dB ({worst_name})")
            if worst_db < 24.0:
                print(f"WARNING: {worst_name} has low INT8 SQNR ({worst_db:.2f} dB); consider outlier clipping or QAT.")

    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("wb") as f:
        f.write(IMELM_MAGIC)
        f.write(
            struct.pack(
                "<IIIIIII",
                cfg["vocab_size"],
                cfg["d_model"],
                cfg["n_layers"],
                cfg["n_heads"],
                cfg["n_kv_heads"],
                cfg["ffn_dim"],
                cfg["max_seq_len"],
            )
        )
        for tok in vocab:
            b = tok.encode("utf-8")
            f.write(struct.pack("<H", len(b)))
            f.write(b)

        write_quant_matrix(f, sd["tok_embeddings.weight"])
        for l in range(cfg["n_layers"]):
            p = f"layers.{l}"
            write_f32_vec(f, sd[f"{p}.attn_norm.weight"])
            write_quant_matrix(f, sd[f"{p}.wq.weight"])
            write_quant_matrix(f, sd[f"{p}.wk.weight"])
            write_quant_matrix(f, sd[f"{p}.wv.weight"])
            write_quant_matrix(f, sd[f"{p}.wo.weight"])
            write_f32_vec(f, sd[f"{p}.ffn_norm.weight"])
            write_quant_matrix(f, sd[f"{p}.w_gate.weight"])
            write_quant_matrix(f, sd[f"{p}.w_up.weight"])
            write_quant_matrix(f, sd[f"{p}.w_down.weight"])
        write_f32_vec(f, sd["final_norm.weight"])

    size_mb = args.out.stat().st_size / (1024 * 1024)
    print(f"Exported INT8 `.imelm` ({cfg['vocab_size']} vocab, {cfg['n_layers']}L x {cfg['d_model']}d) -> {args.out} ({size_mb:.2f} MB)")


if __name__ == "__main__":
    main()

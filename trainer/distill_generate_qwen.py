#!/usr/bin/env python3
"""Sequence-Level Knowledge Distillation (Kim & Rush 2016) from local `Qwen/Qwen2.5-3B`:
Generates thousands of clean, modern Simplified Chinese + ZH-EN developer dialogues and
everyday continuations seeded from real `shards_v3` prefixes + everyday conversational starters,
then encodes them into `data/shards_v3/qwen_distill.bin` using the exact `shards_v3` jieba vocab
(zero BPE/punctuation-glue mismatch!).
"""

from __future__ import annotations

import argparse
import json
import random
import re
import time
from pathlib import Path

import jieba
import numpy as np
import torch
from transformers import AutoModelForCausalLM, AutoTokenizer

TEACHER_SNAPSHOT = "Qwen/Qwen2.5-3B"

CONVERSATIONAL_SEEDS = [
    ("<APP_CHAT>", "你是"), ("<APP_CHAT>", "我是"), ("<APP_CHAT>", "我觉得"),
    ("<APP_CHAT>", "今天天气"), ("<APP_CHAT>", "你怎么"), ("<APP_CHAT>", "为什么"),
    ("<APP_CHAT>", "不知道"), ("<APP_CHAT>", "不好意思"), ("<APP_CHAT>", "明天我们"),
    ("<APP_CHAT>", "周末去"), ("<APP_CHAT>", "晚上吃"), ("<APP_CHAT>", "最近在"),
    ("<APP_CHAT>", "你有没有"), ("<APP_CHAT>", "其实我觉得"), ("<APP_CHAT>", "如果可以"),
    ("<APP_CHAT>", "帮我看看"), ("<APP_CHAT>", "这个电影"), ("<APP_CHAT>", "刚才我"),
    ("<APP_CHAT>", "你觉得这个"), ("<APP_CHAT>", "好久不见"), ("<APP_CHAT>", "我想问一下"),
    ("<APP_CHAT>", "太好了"), ("<APP_CHAT>", "没关系"), ("<APP_CHAT>", "真的吗"),
    ("<APP_CHAT>", "我刚到"), ("<APP_CHAT>", "你什么时候"), ("<APP_CHAT>", "听说最近"),
    ("<APP_CHAT>", "我觉得你"), ("<APP_CHAT>", "我是你的"), ("<APP_CHAT>", "大家都"),
    ("<APP_CODE>", "这个 bug 怎么"), ("<APP_CODE>", "我刚 push 了"),
    ("<APP_CODE>", "可以帮我 review"), ("<APP_CODE>", "使用 Python"),
    ("<APP_CODE>", "用 Rust 写"), ("<APP_CODE>", "这个接口返回"),
    ("<APP_CODE>", "Git 合并冲突"), ("<APP_CODE>", "前端页面加载"),
    ("<APP_CODE>", "数据库查询太慢"), ("<APP_CODE>", "帮我重构一下这个"),
    ("<APP_CODE>", "部署到服务器后"), ("<APP_CODE>", "写完这个 PR"),
    ("<APP_GEN>", "人工智能的发展"), ("<APP_GEN>", "总的来说"),
    ("<APP_GEN>", "关于这个问题"), ("<APP_GEN>", "首先需要确认"),
    ("<APP_DOC>", "本报告主要分析了"), ("<APP_DOC>", "综上所述，我们建议"),
    ("<APP_DOC>", "在接下来的会议中"), ("<APP_DOC>", "根据最新统计数据"),
    ("<APP_DOC>", "为了进一步提升效率"), ("<APP_DOC>", "具体实施方案如下"),
]

SPAM_RE = re.compile(r"(老虎机|棋牌|博彩|赌场|娱乐城|时时彩|色情|代开发票|微信号|http://|https://)")
CLEAN_WS_RE = re.compile(r"\s+")
PUNCT_SET = set("，。！？：；.,!?:;")


def sample_real_prefixes(raw_tsv: Path, n_samples: int) -> list[tuple[str, str]]:
    """Sample diverse short real prefixes (4-14 chars) ONLY from the training split
    (strictly excluding the 2% validation holdout docs via deterministic hash) so
    validation prefixes NEVER leak into `qwen_distill.bin`."""
    import hashlib

    rng = random.Random(2027)
    out: list[tuple[str, str]] = []
    if not raw_tsv.exists():
        return out
    with raw_tsv.open("r", encoding="utf-8", errors="ignore") as f:
        for i, line in enumerate(f):
            if i % 7 != 0:
                continue
            parts = line.rstrip("\n").split("\t", 1)
            if len(parts) != 2:
                continue
            tag, text = parts
            text = text.strip()
            if len(text) < 20:
                continue
            # Exclude deterministic 2% validation bucket from distillation prompt mining
            bucket = int(hashlib.blake2b(text[:120].encode("utf-8", "ignore"), digest_size=2).hexdigest(), 16) % 50
            if bucket == 0:
                continue
            # Pick a clean short clause starter (4..14 chars)
            pref = text[: rng.randint(5, 14)].strip()
            if sum(1 for c in pref if "\u4e00" <= c <= "\u9fff") >= 3:
                out.append((tag, pref))
            if len(out) >= n_samples:
                break
    return out


def encode_to_v3(docs: list[tuple[str, str]], vocab: list[str]) -> np.ndarray:
    import logging

    jieba.setLogLevel(logging.ERROR)
    t2i = {t: i for i, t in enumerate(vocab)}
    for w in ("我是", "你是", "你的", "我的", "不是", "是不是", "不知道", "为什么", "怎么样", "是否", "帮我"):
        if w in t2i:
            jieba.add_word(w, freq=100_000)
    bos = t2i["<BOS>"]
    unk = t2i["<UNK>"]
    ids: list[int] = []

    for tag, text in docs:
        ids.append(bos)
        ids.append(t2i.get(tag, bos))
        for seg in jieba.cut(text, HMM=False):
            if not seg or seg.isspace():
                continue
            tid = t2i.get(seg)
            if tid is not None:
                ids.append(tid)
                continue
            c0 = seg[0]
            if "\u4e00" <= c0 <= "\u9fff":
                i, n = 0, len(seg)
                while i < n:
                    if i + 3 <= n and seg[i : i + 3] in t2i:
                        ids.append(t2i[seg[i : i + 3]])
                        i += 3
                    elif i + 2 <= n and seg[i : i + 2] in t2i:
                        ids.append(t2i[seg[i : i + 2]])
                        i += 2
                    else:
                        ids.append(t2i.get(seg[i], unk))
                        i += 1
            elif c0.isascii() and c0.isalpha():
                low = seg.lower()
                if low in t2i:
                    ids.append(t2i[low])
            elif len(seg) == 1 and seg in PUNCT_SET and seg in t2i:
                ids.append(t2i[seg])
    return np.array(ids, dtype=np.uint16)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--shards-dir", type=Path, default=Path("data/shards_v3"))
    parser.add_argument("--teacher", type=str, default=TEACHER_SNAPSHOT)
    parser.add_argument("--num-samples", type=int, default=16000)
    parser.add_argument("--batch-size", type=int, default=96)
    parser.add_argument("--max-new-tokens", type=int, default=96)
    args = parser.parse_args()

    device = torch.device("cuda")
    tok = AutoTokenizer.from_pretrained(args.teacher, local_files_only=True)
    tok.padding_side = "left"
    if tok.pad_token_id is None:
        tok.pad_token_id = tok.eos_token_id

    print(f"Loading Qwen2.5-3B teacher in bf16 for sequence-level distillation...", flush=True)
    model = AutoModelForCausalLM.from_pretrained(
        args.teacher, dtype=torch.bfloat16, local_files_only=True
    ).to(device).eval()

    real_seeds = sample_real_prefixes(args.shards_dir / "raw_docs.tsv", args.num_samples)
    rng = random.Random(42)
    prompts: list[tuple[str, str]] = []
    # Mix 20% core everyday conversational/dev starters + 80% diverse real corpus prefixes
    n_core = args.num_samples // 5
    for i in range(n_core):
        prompts.append(CONVERSATIONAL_SEEDS[i % len(CONVERSATIONAL_SEEDS)])
    prompts.extend(real_seeds[: max(0, args.num_samples - len(prompts))])
    rng.shuffle(prompts)

    out_tsv = args.shards_dir / "qwen_distill_docs.tsv"
    generated_docs: list[tuple[str, str]] = []
    t0 = time.time()
    total_batches = (len(prompts) + args.batch_size - 1) // args.batch_size

    with out_tsv.open("w", encoding="utf-8") as fout, torch.no_grad():
        for bi in range(total_batches):
            batch = prompts[bi * args.batch_size : (bi + 1) * args.batch_size]
            tags = [t for t, _ in batch]
            texts = [p for _, p in batch]
            enc = tok(texts, return_tensors="pt", padding=True, truncation=True, max_length=32).to(device)
            gen = model.generate(
                **enc,
                max_new_tokens=args.max_new_tokens,
                do_sample=True,
                temperature=0.82,
                top_p=0.92,
                repetition_penalty=1.08,
                pad_token_id=tok.pad_token_id,
                use_cache=True,
            )
            decoded = tok.batch_decode(gen, skip_special_tokens=True)
            for tag, text in zip(tags, decoded):
                clean = CLEAN_WS_RE.sub(" ", text).strip()
                if len(clean) >= 12 and not SPAM_RE.search(clean):
                    cjk = sum(1 for c in clean if "\u4e00" <= c <= "\u9fff")
                    if cjk >= 8:
                        fout.write(f"{tag}\t{clean}\n")
                        generated_docs.append((tag, clean))
            if (bi + 1) % 10 == 0 or bi == 0 or bi + 1 == total_batches:
                dt = time.time() - t0
                rate = len(generated_docs) / max(1e-3, dt)
                print(
                    f"  batch {bi + 1:4d}/{total_batches} | docs={len(generated_docs):,} | "
                    f"rate={rate:.1f} docs/s | elapsed={dt:.1f}s",
                    flush=True,
                )

    vocab = json.loads((args.shards_dir / "vocab.json").read_text(encoding="utf-8"))
    arr = encode_to_v3(generated_docs, vocab)
    out_bin = args.shards_dir / "qwen_distill.bin"
    arr.tofile(out_bin)
    print(
        f"Sequence distillation corpus ready: {len(generated_docs):,} Qwen2.5-3B dialogues -> "
        f"{len(arr):,} clean tokens ({out_bin.stat().st_size / 1e6:.2f} MB) -> {out_bin}",
        flush=True,
    )


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Build a large-scale (~1M+ docs, ~180M-220M tokens) conversational-first Simplified Chinese
+ bilingual ZH-EN corpus (`data/shards_v3`) with:
  1. Multi-core `jieba` Chinese word segmentation (modern spoken word boundaries)
  2. Archaic literary fragment filtering (removes `不知`/`之乎`/`焉`/`哉` noise)
  3. 100% 1-to-1 single-token alignment with `Qwen/Qwen2.5-3B` so Stage-2 Knowledge
     Distillation computes exact token-level KL divergence with zero vocab mismatch!
"""

from __future__ import annotations

import argparse
import json
import os
import random
import re
from collections import Counter
from multiprocessing import Pool
from pathlib import Path

import numpy as np
from datasets import load_dataset
from tqdm import tqdm

SPECIAL_TOKENS = ["<BOS>", "<UNK>", "<APP_GEN>", "<APP_CHAT>", "<APP_CODE>", "<APP_DOC>"]

CJK_RE = re.compile(r"^[\u4e00-\u9fff]+$")
ASCII_WORD_RE = re.compile(r"^[A-Za-z][A-Za-z0-9_]{1,19}$")
PUNCT_SET = set("，。！？：；.,!?:;")

SPAM_KEYWORDS = (
    "老虎机", "棋牌", "博彩", "赌场", "菠菜", "下注", "葡京", "威尼斯人", "太阳城",
    "时时彩", "六合彩", "开奖", "北京赛车", "炸金花", "捕鱼达人", "色情", "成人视频",
    "代开发票", "办证", "高仿", "微信号", "加微信", "点击进入", "官网首页", "外围女",
    "裸聊", "一夜情", "代孕", "私彩", "现金网", "娱乐城",
)

# Archaic / unnatural literary fragments we never want promoted as standalone spoken 2-char tokens
ARCHAIC_EXCLUDE = {
    "不知", "为什", "的问", "之乎", "何尝", "岂料", "乃至于", "亦然", "毋庸",
    "尔等", "汝等", "吾辈", "焉能", "哉", "矣", "焉", "毋", "汝", "吾",
}

SPOKEN_CORE_PHRASES = [
    "我是", "你是", "他是", "她是", "这是", "那是", "我的", "你的", "他的", "她的",
    "不是", "就是", "是否", "我在", "你在", "他在", "我也", "你也", "我有", "你有",
    "我会", "你会", "我要", "你要", "我想", "你想", "我说", "你说", "我看", "你看",
    "我去", "你去", "我来", "你来", "我给", "你给", "不能", "不会", "不要", "不想",
    "没关系", "不好意思", "不知道", "为什么", "怎么样", "什么时候", "对不起", "谢谢你",
    "没问题", "可以吗", "好不好", "是不是", "有没有", "行不行", "能不能", "要不要",
    "怎么做", "多少钱", "在哪里", "干什么", "说什么", "怎么了", "差不多", "真的吗",
    "太好了", "哈哈哈", "哈哈", "好的", "可以", "应该", "其实", "觉得", "可能",
    "一定", "非常", "确实", "比较", "特别", "有点", "一下", "一点", "一直", "一样",
    "那个", "这个", "这些", "那些", "这里", "那里", "我们", "你们", "他们", "她们",
    "大家", "自己", "别人", "老师", "学生", "朋友", "家人", "同学", "同事", "老板",
    "今天", "明天", "昨天", "晚上", "早上", "中午", "下午", "现在", "刚才", "以后",
    "以前", "一起", "吃饭", "睡觉", "回家", "上班", "下班", "公司", "学校", "工作",
    "学习", "问题", "时间", "地方", "东西", "时候", "意思", "办法", "情况", "结果",
    "原因", "机会", "生活", "世界", "中国", "北京", "上海", "手机", "电脑", "游戏",
    "电影", "音乐", "喜欢", "需要", "希望", "相信", "认为", "发现", "感觉", "知道",
    "明白", "了解", "记得", "忘记", "担心", "害怕", "开心", "高兴", "难过", "生气",
    "抱歉", "感谢", "帮忙", "帮我", "给你", "给我", "告诉", "看看", "听听", "想想",
    "试试", "等等", "聊聊", "解决", "天气", "不错", "的话", "怎么", "什么", "哪里",
    "然后", "因为", "所以", "但是", "如果", "虽然", "不过", "而且", "或者", "还是",
]


def maybe_opencc():
    try:
        from opencc import OpenCC  # type: ignore

        return OpenCC("t2s")
    except Exception:
        return None


def is_clean_text(text: str) -> bool:
    if len(text) < 8:
        return False
    for kw in SPAM_KEYWORDS:
        if kw in text:
            return False
    cjk = sum(1 for ch in text if 0x4E00 <= ord(ch) <= 0x9FFF)
    return cjk >= 4


def clean_belle_chat(row: dict) -> str:
    inst = str(row.get("instruction", "") or "")
    out = str(row.get("output", "") or "")
    full = f"{inst} {out}"
    full = re.sub(r"(?im)^(Human|Assistant|User)\s*[:：]\s*", "", full)
    full = re.sub(r"\s+", " ", full).strip()
    return full


def iter_large_conversational_corpus(converter, target_docs: int):
    """Stream ~5x larger conversational + bilingual corpus across 7 verified public HF datasets."""
    # 1. OpenSubtitles 20M (grouped 16 consecutive dialogue lines per block -> pure spoken Chinese!)
    sub_limit = int(target_docs * 0.36)
    print(f"Streaming up to {sub_limit:,} dialogue blocks (~{sub_limit * 16:,} lines) from OpenSubtitles...", flush=True)
    try:
        ds = load_dataset("FradSer/OpenSubtitles-en-zh-cn-20m", split="train", streaming=True)
        buf: list[str] = []
        blocks = 0
        for row in ds:
            line = str(row.get("target", "") or "").strip()
            line = re.sub(r"^[-–—\s]+", "", line)
            if not line or len(line) < 2:
                continue
            buf.append(line)
            if len(buf) >= 16:
                text = " ".join(buf)
                buf.clear()
                if converter is not None:
                    text = converter.convert(text)
                if is_clean_text(text):
                    yield "<APP_CHAT>", text[:1400]
                    blocks += 1
                    if blocks % 50_000 == 0:
                        print(f"  OpenSubtitles: {blocks:,}/{sub_limit:,}", flush=True)
                    if blocks >= sub_limit:
                        break
        print(f"  [done] collected {blocks:,} dialogue blocks from OpenSubtitles", flush=True)
    except Exception as exc:
        print(f"  [skip] OpenSubtitles: {exc}", flush=True)

    # 2. BelleGroup multiturn_chat_0.8M
    belle_limit = int(target_docs * 0.24)
    print(f"Streaming up to {belle_limit:,} multi-turn chats from BelleGroup/multiturn_chat_0.8M...", flush=True)
    try:
        ds = load_dataset("BelleGroup/multiturn_chat_0.8M", split="train", streaming=True)
        count = 0
        for row in ds:
            text = clean_belle_chat(row)
            if not text:
                continue
            if converter is not None:
                text = converter.convert(text)
            if is_clean_text(text):
                yield "<APP_CHAT>", text[:1500]
                count += 1
                if count % 50_000 == 0:
                    print(f"  BelleGroup: {count:,}/{belle_limit:,}", flush=True)
                if count >= belle_limit:
                    break
        print(f"  [done] collected {count:,} chats from BelleGroup", flush=True)
    except Exception as exc:
        print(f"  [skip] BelleGroup: {exc}", flush=True)

    # 3. Weibo + Douban colloquial social posts (take near-full datasets!)
    social_sources = [
        ("<APP_CHAT>", "dirtycomputer/weibo_senti_100k", "review", int(target_docs * 0.09)),
        ("<APP_CHAT>", "dirtycomputer/douban_movie_review", "Comment", int(target_docs * 0.07)),
    ]
    for tag, repo, col, limit in social_sources:
        print(f"Streaming up to {limit:,} posts from {repo}...", flush=True)
        try:
            ds = load_dataset(repo, split="train", streaming=True)
            count = 0
            for row in ds:
                text = str(row.get(col, "") or "").replace("\ufeff", "").strip()
                text = re.sub(r"\[[^\]]{1,8}\]", "", text)
                if converter is not None:
                    text = converter.convert(text)
                if is_clean_text(text):
                    yield tag, text[:1000]
                    count += 1
                    if count >= limit:
                        break
            print(f"  [done] collected {count:,} posts from {repo}", flush=True)
        except Exception as exc:
            print(f"  [skip] {repo}: {exc}", flush=True)

    # 4. Zhihu-KOL (Q&A)
    zhihu_limit = int(target_docs * 0.11)
    print(f"Streaming up to {zhihu_limit:,} Q&As from wangrui6/Zhihu-KOL...", flush=True)
    try:
        ds = load_dataset("wangrui6/Zhihu-KOL", split="train", streaming=True)
        count = 0
        for row in ds:
            q = str(row.get("INSTRUCTION", "") or "").strip()
            a = str(row.get("RESPONSE", "") or "").strip()
            text = f"{q} {a}".strip()
            if converter is not None:
                text = converter.convert(text)
            if is_clean_text(text):
                # Train both `<APP_DOC>` (Word/Notion/Obsidian/Outlook) and `<APP_GEN>` embeddings!
                tag = "<APP_DOC>" if (count % 2 == 0) else "<APP_GEN>"
                yield tag, text[:1500]
                count += 1
                if count % 25_000 == 0:
                    print(f"  Zhihu-KOL: {count:,}/{zhihu_limit:,}", flush=True)
                if count >= zhihu_limit:
                    break
        print(f"  [done] collected {count:,} Q&As from Zhihu-KOL", flush=True)
    except Exception as exc:
        print(f"  [skip] Zhihu-KOL: {exc}", flush=True)

    # 5. V2EX (real Chinese developer ZH+EN code-switching!)
    v2ex_limit = int(target_docs * 0.07)
    print(f"Streaming up to {v2ex_limit:,} posts from networkcat/V2EX...", flush=True)
    try:
        ds = load_dataset("networkcat/V2EX", split="train", streaming=True)
        count = 0
        for row in ds:
            title = str(row.get("title", "") or "").strip()
            content = str(row.get("content", "") or "").strip()
            text = f"{title} {content}".strip()
            if converter is not None:
                text = converter.convert(text)
            if is_clean_text(text):
                yield "<APP_CODE>", text[:1500]
                count += 1
                if count >= v2ex_limit:
                    break
        print(f"  [done] collected {count:,} posts from V2EX", flush=True)
    except Exception as exc:
        print(f"  [skip] V2EX: {exc}", flush=True)

    # 6. Spam-filtered FineWeb-2 Chinese
    fw_limit = int(target_docs * 0.07)
    print(f"Streaming up to {fw_limit:,} spam-filtered docs from HuggingFaceFW/fineweb-2...", flush=True)
    try:
        ds = load_dataset("HuggingFaceFW/fineweb-2", "cmn_Hani", split="train", streaming=True)
        count = 0
        for row in ds:
            text = str(row.get("text", "") or "").strip()
            if converter is not None:
                text = converter.convert(text)
            if is_clean_text(text):
                # Route formal web prose half to `<APP_DOC>` so Document-mode inference is well-trained!
                tag = "<APP_DOC>" if (count % 2 == 0) else "<APP_GEN>"
                yield tag, text[:1500]
                count += 1
                if count % 25_000 == 0:
                    print(f"  fineweb-2: {count:,}/{fw_limit:,}", flush=True)
                if count >= fw_limit:
                    break
        print(f"  [done] collected {count:,} clean docs from fineweb-2", flush=True)
    except Exception as exc:
        print(f"  [skip] fineweb-2: {exc}", flush=True)


# ---------- Multiprocessing Jieba Workers ----------
_G_VALID_QWEN: set[str] = set()
_G_TOK2ID: dict[str, int] = {}
_G_BOS_ID: int = 0
_G_UNK_ID: int = 1


def _init_count_worker(qwen_single_set: set[str]) -> None:
    global _G_VALID_QWEN
    import logging
    import jieba

    jieba.setLogLevel(logging.ERROR)
    for w in SPOKEN_CORE_PHRASES:
        if w in qwen_single_set:
            jieba.add_word(w, freq=100_000)
    _G_VALID_QWEN = qwen_single_set


def _count_chunk(texts: list[str]) -> tuple[Counter, Counter, Counter]:
    import jieba

    zh_chars: Counter[str] = Counter()
    zh_words: Counter[str] = Counter()
    en_words: Counter[str] = Counter()
    qset = _G_VALID_QWEN

    for text in texts:
        for seg in jieba.cut(text, HMM=False):
            if not seg or seg.isspace():
                continue
            c0 = seg[0]
            o0 = ord(c0)
            if 0x4E00 <= o0 <= 0x9FFF:
                if len(seg) == 1:
                    if seg in qset:
                        zh_chars[seg] += 1
                elif 2 <= len(seg) <= 4 and CJK_RE.match(seg):
                    if seg in qset and seg not in ARCHAIC_EXCLUDE:
                        zh_words[seg] += 1
                    else:
                        # Sub-split greedily into valid 2-char / 1-char Qwen single tokens
                        i = 0
                        n = len(seg)
                        while i < n:
                            if i + 2 <= n and seg[i : i + 2] in qset and seg[i : i + 2] not in ARCHAIC_EXCLUDE:
                                zh_words[seg[i : i + 2]] += 1
                                i += 2
                            else:
                                ch = seg[i]
                                if ch in qset:
                                    zh_chars[ch] += 1
                                i += 1
            elif c0.isascii() and c0.isalpha() and ASCII_WORD_RE.match(seg):
                w = seg if (seg.isupper() and len(seg) <= 5) else seg.lower()
                if w in qset:
                    en_words[w] += 1
    return zh_chars, zh_words, en_words


def _init_encode_worker(tok2id: dict[str, int]) -> None:
    global _G_TOK2ID, _G_BOS_ID, _G_UNK_ID
    import logging
    import jieba

    jieba.setLogLevel(logging.ERROR)
    for w in SPOKEN_CORE_PHRASES:
        if w in tok2id:
            jieba.add_word(w, freq=100_000)
    _G_TOK2ID = tok2id
    _G_BOS_ID = tok2id["<BOS>"]
    _G_UNK_ID = tok2id["<UNK>"]


def _encode_chunk(docs_chunk: list[tuple[str, str]]) -> np.ndarray:
    import jieba

    t2i = _G_TOK2ID
    bos = _G_BOS_ID
    unk = _G_UNK_ID
    out: list[int] = []

    for tag, text in docs_chunk:
        out.append(bos)
        out.append(t2i.get(tag, bos))
        for seg in jieba.cut(text, HMM=False):
            if not seg or seg.isspace():
                continue
            tid = t2i.get(seg)
            if tid is not None:
                out.append(tid)
                continue
            c0 = seg[0]
            o0 = ord(c0)
            if 0x4E00 <= o0 <= 0x9FFF:
                # Greedy 3 -> 2 -> 1 fallback within exact student vocab
                i = 0
                n = len(seg)
                while i < n:
                    if i + 3 <= n and seg[i : i + 3] in t2i:
                        out.append(t2i[seg[i : i + 3]])
                        i += 3
                    elif i + 2 <= n and seg[i : i + 2] in t2i:
                        out.append(t2i[seg[i : i + 2]])
                        i += 2
                    else:
                        out.append(t2i.get(seg[i], unk))
                        i += 1
            elif c0.isascii() and c0.isalpha():
                low = seg.lower()
                if low in t2i:
                    out.append(t2i[low])
            elif len(seg) == 1 and seg in PUNCT_SET and seg in t2i:
                out.append(t2i[seg])
    return np.array(out, dtype=np.uint16)


def build_qwen_single_token_map(teacher_name: str) -> dict[str, int]:
    """Return dict mapping every clean string that encodes as EXACTLY ONE Qwen2.5 token -> qwen_id."""
    from transformers import AutoTokenizer

    tok = AutoTokenizer.from_pretrained(teacher_name)
    vocab_size = len(tok)
    single_map: dict[str, int] = {}
    # Fast direct decode of all Qwen2.5 tokens + roundtrip verification for Chinese/ASCII/punct
    raw_vocab = tok.get_vocab()
    for _tok_str, tid in raw_vocab.items():
        if tid >= vocab_size:
            continue
        decoded = tok.decode([tid], skip_special_tokens=True)
        if not decoded or "\ufffd" in decoded or any(ch.isspace() for ch in decoded):
            continue
        # Only keep clean CJK words (1-4 chars), clean ASCII words (2-20 chars), or target punct
        if CJK_RE.match(decoded) and 1 <= len(decoded) <= 4:
            # Verify canonical re-encoding matches this exact single token ID
            if tok.encode(decoded, add_special_tokens=False) == [tid]:
                single_map[decoded] = tid
        elif ASCII_WORD_RE.match(decoded):
            if tok.encode(decoded, add_special_tokens=False) == [tid]:
                single_map[decoded] = tid
        elif len(decoded) == 1 and decoded in PUNCT_SET:
            if tok.encode(decoded, add_special_tokens=False) == [tid]:
                single_map[decoded] = tid
    print(f"Extracted {len(single_map):,} exact 1-to-1 single tokens from {teacher_name}", flush=True)
    return single_map


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out-dir", type=Path, default=Path("data/shards_v3"))
    parser.add_argument("--teacher", type=str, default="Qwen/Qwen2.5-3B")
    parser.add_argument("--vocab-size", type=int, default=16384)
    parser.add_argument("--max-docs", type=int, default=1_000_000)
    parser.add_argument("--workers", type=int, default=min(16, max(1, (os.cpu_count() or 4) - 4)))
    parser.add_argument("--val-ratio", type=float, default=0.008)
    args = parser.parse_args()

    args.out_dir.mkdir(parents=True, exist_ok=True)
    qwen_single_map = build_qwen_single_token_map(args.teacher)
    qwen_single_set = set(qwen_single_map.keys())

    raw_cache = args.out_dir / "raw_docs.tsv"
    docs: list[tuple[str, str]] = []
    if raw_cache.exists() and raw_cache.stat().st_size > 100_000_000:
        print(f"Loading cached raw docs from {raw_cache} ...", flush=True)
        with raw_cache.open("r", encoding="utf-8") as f:
            for line in f:
                parts = line.rstrip("\n").split("\t", 1)
                if len(parts) == 2:
                    docs.append((parts[0], parts[1]))
        print(f"Loaded {len(docs):,} cached docs.", flush=True)
    else:
        converter = maybe_opencc()
        with raw_cache.open("w", encoding="utf-8") as f:
            for tag, text in iter_large_conversational_corpus(converter, args.max_docs):
                clean_line = text.replace("\n", " ").replace("\t", " ")
                f.write(f"{tag}\t{clean_line}\n")
                docs.append((tag, clean_line))
        print(
            f"Collected & cached {len(docs):,} clean docs -> {raw_cache} "
            f"({raw_cache.stat().st_size / 1e6:.1f} MB)",
            flush=True,
        )

    rng = random.Random(42)
    rng.shuffle(docs)

    # Build 100% Qwen2.5-aligned 16,384-token vocabulary using parallel jieba counting
    # Sample up to 300K docs for vocab frequency counting (statistically identical to 1M, 3x faster!)
    sample_texts = [t for _, t in docs[: min(len(docs), 300_000)]]
    chunk_size = 5000
    text_chunks = [sample_texts[i : i + chunk_size] for i in range(0, len(sample_texts), chunk_size)]

    zh_char_counts: Counter[str] = Counter()
    zh_word_counts: Counter[str] = Counter()
    en_counts: Counter[str] = Counter()

    print(f"Counting jieba word frequencies across {len(sample_texts):,} docs on {args.workers} workers...", flush=True)
    with Pool(processes=args.workers, initializer=_init_count_worker, initargs=(qwen_single_set,)) as pool:
        for zc, zw, ew in tqdm(pool.imap_unordered(_count_chunk, text_chunks), total=len(text_chunks), desc="Jieba vocab"):
            zh_char_counts.update(zc)
            zh_word_counts.update(zw)
            en_counts.update(ew)

    vocab: list[str] = list(SPECIAL_TOKENS)
    seen = set(vocab)

    for ch in "，。！？：；.,!?:;":
        if ch in qwen_single_set and ch not in seen:
            vocab.append(ch)
            seen.add(ch)

    for w in SPOKEN_CORE_PHRASES:
        if w in qwen_single_set and w not in seen and w not in ARCHAIC_EXCLUDE:
            vocab.append(w)
            seen.add(w)

    zh_char_budget = int(args.vocab_size * 0.25)  # ~4,096 common Simplified chars
    zh_word_budget = int(args.vocab_size * 0.62)  # ~10,158 real modern jieba Chinese words!

    for tok, _ in zh_char_counts.most_common(zh_char_budget):
        if tok not in seen and tok not in ARCHAIC_EXCLUDE and len(vocab) < args.vocab_size:
            vocab.append(tok)
            seen.add(tok)
    for tok, _ in zh_word_counts.most_common(zh_word_budget):
        if tok not in seen and tok not in ARCHAIC_EXCLUDE and len(vocab) < args.vocab_size:
            vocab.append(tok)
            seen.add(tok)
    for tok, _ in en_counts.most_common(args.vocab_size):
        if tok not in seen and len(vocab) < args.vocab_size:
            vocab.append(tok)
            seen.add(tok)

    # Top up with any remaining valid Chinese words if needed
    for tok, _ in zh_word_counts.most_common():
        if len(vocab) >= args.vocab_size:
            break
        if tok not in seen and tok not in ARCHAIC_EXCLUDE:
            vocab.append(tok)
            seen.add(tok)

    while len(vocab) < args.vocab_size:
        vocab.append(f"<PAD_{len(vocab)}>")
    vocab = vocab[: args.vocab_size]
    tok2id = {t: i for i, t in enumerate(vocab)}

    # Build exact 1-to-1 Qwen2.5 token ID map (length 16,384; -1 only for special/pad tokens)
    qwen_map = [qwen_single_map.get(t, -1) for t in vocab]
    n_aligned = sum(1 for qid in qwen_map if qid >= 0)
    print(f"Vocab built: {len(vocab):,} tokens | Qwen2.5 1-to-1 aligned: {n_aligned:,}/{len(vocab) - len(SPECIAL_TOKENS):,}", flush=True)

    for bad in ("为什", "的问", "不知"):
        assert bad not in tok2id, f"Excluded fragment {bad} leaked into vocab!"
    for good in ("为什么", "不知道", "我是", "你的", "你是", "谁", "老师", "觉得", "是否"):
        assert good in tok2id and qwen_map[tok2id[good]] >= 0, f"Expected spoken word {good} missing or unaligned!"

    (args.out_dir / "vocab.json").write_text(json.dumps(vocab, ensure_ascii=False, indent=2), encoding="utf-8")
    (args.out_dir / "qwen_token_map.json").write_text(json.dumps(qwen_map), encoding="utf-8")

    # Parallel jieba encoding of ALL train & val documents -> uint16 binary shards
    split_idx = max(1, int(len(docs) * (1.0 - args.val_ratio)))
    for name, subset in [("train", docs[:split_idx]), ("val", docs[split_idx:])]:
        doc_chunks = [subset[i : i + chunk_size] for i in range(0, len(subset), chunk_size)]
        out_path = args.out_dir / f"{name}.bin"
        total_toks = 0
        with out_path.open("wb") as fout:
            with Pool(processes=args.workers, initializer=_init_encode_worker, initargs=(tok2id,)) as pool:
                for arr in tqdm(pool.imap(_encode_chunk, doc_chunks), total=len(doc_chunks), desc=f"Encoding {name}"):
                    arr.tofile(fout)
                    total_toks += len(arr)
        print(f"Wrote {total_toks:,} tokens -> {out_path} ({out_path.stat().st_size / 1e6:.1f} MB)", flush=True)


if __name__ == "__main__":
    main()

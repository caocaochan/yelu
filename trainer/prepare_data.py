#!/usr/bin/env python3
"""Stream conversational-first Simplified Chinese + bilingual ZH↔EN corpora from Hugging Face,
build a 100% clean real-word 16,384-token IME vocabulary (ZERO broken BPE fragments like `为什`/`的问`),
and export uint16 train.bin / val.bin shards.

Data mix (~70% everyday spoken Chinese & multi-turn dialogue + ~20% Q&A/code-switching + ~10% clean web):
  - FradSer/OpenSubtitles-en-zh-cn-20m (grouped movie/TV dialogue lines -> natural spoken Chinese!)
  - BelleGroup/multiturn_chat_0.8M (multi-turn Chinese conversations)
  - wangrui6/Zhihu-KOL (colloquial Chinese Q&A)
  - networkcat/V2EX (authentic developer ZH+EN code-switching)
  - dirtycomputer/weibo_senti_100k + dirtycomputer/douban_movie_review (everyday social posts)
  - HuggingFaceFW/fineweb-2 (cmn_Hani, strictly spam-filtered)
"""

from __future__ import annotations

import argparse
import json
import random
import re
from collections import Counter
from pathlib import Path

import numpy as np
from datasets import load_dataset
from tqdm import tqdm

SPECIAL_TOKENS = ["<BOS>", "<UNK>", "<APP_GEN>", "<APP_CHAT>", "<APP_CODE>", "<APP_DOC>"]

CJK_RE = re.compile(r"^[\u4e00-\u9fff]+$")
SPAM_KEYWORDS = (
    "老虎机", "棋牌", "博彩", "赌场", "菠菜", "下注", "葡京", "威尼斯人", "太阳城",
    "时时彩", "六合彩", "开奖", "北京赛车", "炸金花", "捕鱼达人", "色情", "成人视频",
    "代开发票", "办证", "高仿", "微信号", "加微信", "点击进入", "官网首页",
)

# Everyday spoken 2-3 char Chinese collocations that lexicons like rime-ice often omit
SPOKEN_CORE_PHRASES = {
    "我是", "你是", "他是", "她是", "这是", "那是", "我的", "你的", "他的", "她的",
    "不是", "就是", "我在", "你在", "他在", "我也", "你也", "我有", "你有", "我会",
    "你会", "我要", "你要", "我想", "你想", "我说", "你说", "我看", "你看", "我去",
    "你去", "我来", "你来", "我给", "你给", "我把", "你把", "不能", "不会", "不要",
    "不想", "没关系", "不好意思", "不知道", "为什么", "怎么样", "什么时候", "对不起",
    "谢谢你", "没问题", "可以吗", "好不好", "是不是", "有没有", "行不行", "能不能",
    "要不要", "怎么做", "多少钱", "在哪儿", "在哪里", "干什么", "说什么", "怎么了",
    "还好吧", "差不多", "真的吗", "太好了", "哈哈哈", "哈哈", "呵呵", "好的", "可以",
    "应该", "其实", "觉得", "可能", "一定", "非常", "确实", "比较", "特别", "有点",
    "一下", "一点", "一直", "一样", "那个", "这个", "这些", "那些", "这里", "那里",
    "我们", "你们", "他们", "她们", "大家", "自己", "别人", "老师", "学生", "朋友",
    "家人", "同学", "同事", "老板", "今天", "明天", "昨天", "晚上", "早上", "中午",
    "下午", "现在", "刚才", "以后", "以前", "一起", "吃饭", "睡觉", "回家", "上班",
    "下班", "公司", "学校", "工作", "学习", "问题", "时间", "地方", "东西", "时候",
    "意思", "办法", "情况", "结果", "原因", "机会", "生活", "世界", "中国", "北京",
    "上海", "手机", "电脑", "游戏", "电影", "音乐", "喜欢", "需要", "希望", "相信",
    "认为", "发现", "感觉", "知道", "明白", "了解", "记得", "忘记", "担心", "害怕",
    "开心", "高兴", "难过", "生气", "抱歉", "感谢", "帮忙", "帮我", "给你", "给我",
    "告诉", "问你", "问一下", "看看", "听听", "想想", "试试", "等等", "聊聊",
}


def maybe_opencc():
    try:
        from opencc import OpenCC  # type: ignore

        return OpenCC("t2s")
    except Exception:
        return None


def load_valid_zh_words(lexicon_tsv: Path) -> set[str]:
    """Load real Simplified Chinese 2-to-3-char words from rime-ice + spoken core phrases.
    Prevents broken BPE fragments like `为什` or `的问` from ever entering the model vocab!
    """
    valid: set[str] = set(SPOKEN_CORE_PHRASES)
    if lexicon_tsv.exists():
        for line in lexicon_tsv.read_text(encoding="utf-8", errors="ignore").splitlines():
            if not line or line.startswith("#"):
                continue
            parts = line.split("\t")
            if not parts:
                continue
            w = parts[0].strip()
            if 2 <= len(w) <= 3 and CJK_RE.match(w):
                valid.add(w)
    print(f"Loaded {len(valid):,} valid 2-3 char Simplified Chinese words for clean tokenization", flush=True)
    return valid


def is_clean_text(text: str) -> bool:
    if len(text) < 8:
        return False
    for kw in SPAM_KEYWORDS:
        if kw in text:
            return False
    # Require at least some Chinese characters
    cjk = sum(1 for ch in text if 0x4E00 <= ord(ch) <= 0x9FFF)
    return cjk >= 4


def pretokenize(text: str, word_set_3: set[str], word_set_2: set[str]) -> list[str]:
    """Fast greedy longest-match (3-char -> 2-char -> 1-char) real-word Chinese + English tokenizer."""
    tokens: list[str] = []
    n = len(text)
    i = 0
    while i < n:
        ch = text[i]
        o = ord(ch)
        if 0x4E00 <= o <= 0x9FFF:
            if i + 3 <= n and text[i : i + 3] in word_set_3:
                tokens.append(text[i : i + 3])
                i += 3
            elif i + 2 <= n and text[i : i + 2] in word_set_2:
                tokens.append(text[i : i + 2])
                i += 2
            else:
                tokens.append(ch)
                i += 1
        elif ch.isascii() and ch.isalpha():
            j = i + 1
            while j < n and text[j].isascii() and (text[j].isalnum() or text[j] == "_"):
                j += 1
            word = text[i:j]
            if len(word) <= 20:
                tokens.append(word if word.isupper() and len(word) <= 5 else word.lower())
            i = j
        elif ch in "，。！？：；.,!?:;":
            tokens.append(ch)
            i += 1
        else:
            i += 1
    return tokens


def clean_belle_chat(row: dict) -> str:
    inst = str(row.get("instruction", "") or "")
    out = str(row.get("output", "") or "")
    full = f"{inst}\n{out}"
    full = re.sub(r"(?im)^(Human|Assistant|User)\s*[:：]\s*", "", full)
    full = re.sub(r"\s+", " ", full).strip()
    return full


def iter_conversational_corpus(converter, target_docs: int):
    """Yield `(app_tag, cleaned_simplified_text)` across verified conversational-first HF datasets."""
    # 1. OpenSubtitles 20M (grouped 14 consecutive dialogue lines per block -> pure spoken Chinese!)
    sub_blocks_limit = int(target_docs * 0.34)
    print(f"Streaming up to {sub_blocks_limit:,} dialogue blocks (~{sub_blocks_limit * 14:,} lines) from OpenSubtitles...", flush=True)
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
            if len(buf) >= 14:
                text = " ".join(buf)
                buf.clear()
                if converter is not None:
                    text = converter.convert(text)
                if is_clean_text(text):
                    yield "<APP_CHAT>", text[:1200]
                    blocks += 1
                    if blocks >= sub_blocks_limit:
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
                yield "<APP_CHAT>", text[:1400]
                count += 1
                if count >= belle_limit:
                    break
        print(f"  [done] collected {count:,} chats from BelleGroup", flush=True)
    except Exception as exc:
        print(f"  [skip] BelleGroup: {exc}", flush=True)

    # 3. Weibo + Douban colloquial social posts
    social_sources = [
        ("<APP_CHAT>", "dirtycomputer/weibo_senti_100k", "review", int(target_docs * 0.08)),
        ("<APP_CHAT>", "dirtycomputer/douban_movie_review", "Comment", int(target_docs * 0.06)),
    ]
    for tag, repo, col, limit in social_sources:
        print(f"Streaming up to {limit:,} posts from {repo}...", flush=True)
        try:
            ds = load_dataset(repo, split="train", streaming=True)
            count = 0
            for row in ds:
                text = str(row.get(col, "") or "").replace("\ufeff", "").strip()
                text = re.sub(r"\[[^\]]{1,8}\]", "", text)  # strip [爱你] emoji brackets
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
    zhihu_limit = int(target_docs * 0.12)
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
                yield "<APP_GEN>", text[:1400]
                count += 1
                if count >= zhihu_limit:
                    break
        print(f"  [done] collected {count:,} Q&As from Zhihu-KOL", flush=True)
    except Exception as exc:
        print(f"  [skip] Zhihu-KOL: {exc}", flush=True)

    # 5. V2EX (real Chinese developer ZH+EN code-switching!)
    v2ex_limit = int(target_docs * 0.10)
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
                yield "<APP_CODE>", text[:1400]
                count += 1
                if count >= v2ex_limit:
                    break
        print(f"  [done] collected {count:,} posts from V2EX", flush=True)
    except Exception as exc:
        print(f"  [skip] V2EX: {exc}", flush=True)

    # 6. Spam-filtered FineWeb-2 Chinese (broad vocabulary & general fluency)
    fw_limit = int(target_docs * 0.10)
    print(f"Streaming up to {fw_limit:,} spam-filtered docs from HuggingFaceFW/fineweb-2...", flush=True)
    try:
        ds = load_dataset("HuggingFaceFW/fineweb-2", "cmn_Hani", split="train", streaming=True)
        count = 0
        for row in ds:
            text = str(row.get("text", "") or "").strip()
            if converter is not None:
                text = converter.convert(text)
            if is_clean_text(text):
                yield "<APP_GEN>", text[:1400]
                count += 1
                if count >= fw_limit:
                    break
        print(f"  [done] collected {count:,} clean docs from fineweb-2", flush=True)
    except Exception as exc:
        print(f"  [skip] fineweb-2: {exc}", flush=True)


def build_clean_vocab(
    docs: list[tuple[str, str]],
    valid_words: set[str],
    vocab_size: int,
) -> tuple[list[str], set[str], set[str]]:
    """Build a 16,384-token clean real-word vocabulary (ZERO broken BPE fragments)."""
    valid_3 = {w for w in valid_words if len(w) == 3}
    valid_2 = {w for w in valid_words if len(w) == 2}

    zh_char_counts: Counter[str] = Counter()
    zh_word_counts: Counter[str] = Counter()
    en_counts: Counter[str] = Counter()

    for _, text in tqdm(docs, desc="Counting clean word vocabulary"):
        for tok in pretokenize(text, valid_3, valid_2):
            if len(tok) == 1 and 0x4E00 <= ord(tok) <= 0x9FFF:
                zh_char_counts[tok] += 1
            elif len(tok) in (2, 3) and 0x4E00 <= ord(tok[0]) <= 0x9FFF:
                zh_word_counts[tok] += 1
            elif tok[0].isascii() and tok[0].isalpha() and len(tok) >= 2:
                en_counts[tok] += 1

    vocab = list(SPECIAL_TOKENS) + list("，。！？：；.,!?:;")
    seen = set(vocab)

    # Always include spoken core phrases first!
    for w in sorted(SPOKEN_CORE_PHRASES):
        if w not in seen:
            vocab.append(w)
            seen.add(w)

    zh_char_budget = int(vocab_size * 0.28)  # ~4,580 most common Simplified chars
    zh_word_budget = int(vocab_size * 0.56)  # ~9,175 real 2-3 char Chinese words!

    for tok, _ in zh_char_counts.most_common(zh_char_budget):
        if tok not in seen and len(vocab) < vocab_size:
            vocab.append(tok)
            seen.add(tok)
    for tok, _ in zh_word_counts.most_common(zh_word_budget):
        if tok not in seen and len(vocab) < vocab_size:
            vocab.append(tok)
            seen.add(tok)
    for tok, _ in en_counts.most_common(vocab_size):
        if tok not in seen and len(vocab) < vocab_size:
            vocab.append(tok)
            seen.add(tok)

    while len(vocab) < vocab_size:
        vocab.append(f"<PAD_{len(vocab)}>")
    vocab = vocab[:vocab_size]

    vocab_3 = {t for t in vocab if len(t) == 3 and CJK_RE.match(t)}
    vocab_2 = {t for t in vocab if len(t) == 2 and CJK_RE.match(t)}
    return vocab, vocab_3, vocab_2


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out-dir", type=Path, default=Path("data/shards_v2"))
    parser.add_argument("--lexicon-tsv", type=Path, default=Path("data/lexicons/zh_simplified.tsv"))
    parser.add_argument("--vocab-size", type=int, default=16384)
    parser.add_argument("--max-docs", type=int, default=260_000)
    parser.add_argument("--val-ratio", type=float, default=0.015)
    args = parser.parse_args()

    args.out_dir.mkdir(parents=True, exist_ok=True)
    converter = maybe_opencc()
    valid_words = load_valid_zh_words(args.lexicon_tsv)

    raw_cache = args.out_dir / "raw_docs.tsv"
    if raw_cache.exists() and raw_cache.stat().st_size > 10_000_000:
        docs = []
        with raw_cache.open("r", encoding="utf-8") as f:
            for line in f:
                parts = line.rstrip("\n").split("\t", 1)
                if len(parts) == 2:
                    docs.append((parts[0], parts[1]))
        print(f"Loaded {len(docs):,} cached conversational+bilingual docs from {raw_cache}", flush=True)
    else:
        docs = list(iter_conversational_corpus(converter, args.max_docs))
        if not docs:
            raise RuntimeError("No documents streamed.")
        print(f"Total clean conversational+bilingual docs collected: {len(docs):,}", flush=True)
        with raw_cache.open("w", encoding="utf-8") as f:
            for tag, text in docs:
                f.write(f"{tag}\t{text.replace(chr(10), ' ').replace(chr(9), ' ')}\n")
        print(f"Cached raw docs -> {raw_cache} ({raw_cache.stat().st_size / 1e6:.1f} MB)", flush=True)

    rng = random.Random(42)
    rng.shuffle(docs)

    vocab, vocab_3, vocab_2 = build_clean_vocab(docs, valid_words, args.vocab_size)
    tok2id = {t: i for i, t in enumerate(vocab)}

    # Verify zero broken BPE fragments leaked into vocab (all multi-char tokens are real lexicon words)
    for bad in ("为什", "的问"):
        assert bad not in tok2id, f"Broken fragment {bad} leaked into vocab!"
    for good in ("为什么", "不知道", "我是", "你的", "你是", "谁", "老师", "觉得"):
        assert good in tok2id, f"Expected spoken word {good} missing from vocab!"

    (args.out_dir / "vocab.json").write_text(json.dumps(vocab, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"Saved clean vocab ({len(vocab)} tokens: {len(vocab_3)} 3-char, {len(vocab_2)} 2-char ZH words)", flush=True)

    bos_id = tok2id["<BOS>"]
    unk_id = tok2id["<UNK>"]

    split_idx = max(1, int(len(docs) * (1.0 - args.val_ratio)))
    for name, subset in [("train", docs[:split_idx]), ("val", docs[split_idx:])]:
        ids: list[int] = []
        for tag, text in tqdm(subset, desc=f"Encoding {name}"):
            ids.append(bos_id)
            ids.append(tok2id.get(tag, bos_id))
            for tok in pretokenize(text, vocab_3, vocab_2):
                ids.append(tok2id.get(tok, unk_id))
        arr = np.array(ids, dtype=np.uint16)
        out_path = args.out_dir / f"{name}.bin"
        arr.tofile(out_path)
        print(f"Wrote {len(arr):,} tokens -> {out_path} ({out_path.stat().st_size / 1e6:.1f} MB)", flush=True)


if __name__ == "__main__":
    main()

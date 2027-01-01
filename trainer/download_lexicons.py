#!/usr/bin/env python3
"""Download and compile clean, frequency-calibrated Simplified Chinese + English lexicons.

Sources:
- mozillazg/pinyin-data (MIT): single-character Hanzi -> Pinyin readings
- mozillazg/phrase-pinyin-data (MIT): polyphone multi-character phrase readings
- fxsjy/jieba dict.txt (MIT): ~349K Simplified Chinese words with real frequencies
- hermitdave/FrequencyWords (CC BY-SA 4.0): conversational ZH & EN word frequencies

Outputs:
- data/lexicons/zh_simplified.tsv   (word<TAB>pinyin<TAB>freq)
- data/lexicons/en_freq.txt         (word<TAB>freq)
"""

from __future__ import annotations

import argparse
import re
import sys
import urllib.request
from pathlib import Path

TONE_MAP = str.maketrans(
    "āáǎàēéěèīíǐìōóǒòūúǔùǖǘǚǜü",
    "aaaaeeeeiiiioooouuuuvvvvv",
)

URLS = {
    "pinyin_single": "https://raw.githubusercontent.com/mozillazg/pinyin-data/master/pinyin.txt",
    "pinyin_phrase": "https://raw.githubusercontent.com/mozillazg/phrase-pinyin-data/master/large_pinyin.txt",
    "jieba_dict": "https://raw.githubusercontent.com/fxsjy/jieba/master/jieba/dict.txt",
    "zh_freq": "https://raw.githubusercontent.com/hermitdave/FrequencyWords/master/content/2018/zh_cn/zh_cn_50k.txt",
    "zh_freq_fallback": "https://raw.githubusercontent.com/hermitdave/FrequencyWords/master/content/2016/zh/zh_50k.txt",
    "en_freq": "https://raw.githubusercontent.com/hermitdave/FrequencyWords/master/content/2018/en/en_50k.txt",
}

# Match all Unicode CJK Ideograph blocks: BMP, Extensions A–J, Compatibility, and 〇 (U+3007).
CJK_RE = re.compile(
    r"^[\u3007\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\U00020000-\U0003347f]+$"
)
ASCII_WORD_RE = re.compile(r"^[A-Za-z][A-Za-z0-9_-]{1,23}$")


def strip_tones(py: str) -> str:
    s = py.lower().translate(TONE_MAP)
    s = re.sub(r"[^a-z\s']", "", s)
    return " ".join(s.split())


def download(url: str, dest: Path) -> bool:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.exists() and dest.stat().st_size > 1024:
        print(f"  [cached] {dest.name} ({dest.stat().st_size // 1024} KB)")
        return True
    print(f"  [fetch ] {url}")
    req = urllib.request.Request(url, headers={"User-Agent": "CustomIME-LexiconBuilder/1.0"})
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            dest.write_bytes(resp.read())
        print(f"  [saved ] {dest.name} ({dest.stat().st_size // 1024} KB)")
        return True
    except Exception as exc:
        print(f"  [warn  ] failed to fetch {url}: {exc}", file=sys.stderr)
        return False


def parse_single_char_pinyin(path: Path) -> dict[str, list[str]]:
    readings: dict[str, list[str]] = {}
    if not path.exists():
        return readings
    for raw in path.read_text(encoding="utf-8", errors="ignore").splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or ":" not in line or "#" not in line:
            continue
        left, comment = line.split("#", 1)
        ch = comment.strip()[:1]
        if not ch or not CJK_RE.match(ch):
            continue
        _, rhs = left.split(":", 1)
        pys = []
        for r in rhs.strip().split(","):
            py = strip_tones(r)
            if py and py not in pys:
                pys.append(py)
        if pys:
            readings[ch] = pys
    return readings


def parse_phrase_pinyin(path: Path, max_word_len: int = 5) -> dict[str, str]:
    phrases: dict[str, str] = {}
    if not path.exists():
        return phrases
    for raw in path.read_text(encoding="utf-8", errors="ignore").splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or ":" not in line:
            continue
        word, reading = line.split(":", 1)
        word = word.strip()
        if not CJK_RE.match(word) or len(word) > max_word_len:
            continue
        py = strip_tones(reading)
        if py and len(py.split()) == len(word):
            phrases[word] = py
    return phrases


def parse_zh_frequencies(jieba_path: Path, sub_freq_path: Path) -> dict[str, int]:
    freqs: dict[str, int] = {}
    # 1. Jieba MIT dictionary (`word freq pos`)
    if jieba_path.exists():
        for raw in jieba_path.read_text(encoding="utf-8", errors="ignore").splitlines():
            parts = raw.strip().split()
            if len(parts) < 2:
                continue
            w = parts[0]
            if not CJK_RE.match(w) or len(w) > 5:
                continue
            try:
                f = max(1, int(parts[1]))
            except ValueError:
                continue
            freqs[w] = max(freqs.get(w, 0), f)

    # 2. Conversational subtitle frequencies (boost everyday spoken phrasing!)
    if sub_freq_path.exists():
        for raw in sub_freq_path.read_text(encoding="utf-8", errors="ignore").splitlines():
            parts = raw.strip().split()
            if len(parts) < 2:
                continue
            w = parts[0]
            if not CJK_RE.match(w) or len(w) > 5:
                continue
            try:
                f = max(1, int(parts[1]))
            except ValueError:
                continue
            # Scale conversational counts nicely alongside Jieba counts
            freqs[w] = max(freqs.get(w, 0), f * 2)
    return freqs


def build_english_freq(src: Path, dest: Path, max_words: int) -> int:
    if not src.exists():
        return 0
    rows: list[tuple[str, int]] = []
    seen: set[str] = set()
    for raw in src.read_text(encoding="utf-8", errors="ignore").splitlines():
        parts = raw.strip().split()
        if len(parts) < 2:
            continue
        word = parts[0]
        if not ASCII_WORD_RE.match(word):
            continue
        low = word.lower()
        if low in seen:
            continue
        try:
            freq = max(1, int(parts[1]))
        except ValueError:
            continue
        seen.add(low)
        rows.append((word, freq))
        if len(rows) >= max_words:
            break
    with dest.open("w", encoding="utf-8") as f:
        for word, freq in rows:
            f.write(f"{word}\t{freq}\n")
    return len(rows)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out-dir", type=Path, default=Path("data/lexicons"))
    parser.add_argument("--max-zh", type=int, default=100_000, help="Keep top N Chinese entries by freq")
    parser.add_argument("--max-en", type=int, default=40_000, help="Keep top N English words by freq")
    args = parser.parse_args()

    raw_dir = args.out_dir / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    print("Downloading open ZH/EN lexicons & frequency tables...")
    f_single = raw_dir / "pinyin.txt"
    f_phrase = raw_dir / "large_pinyin.txt"
    f_jieba = raw_dir / "jieba_dict.txt"
    f_zh_freq = raw_dir / "zh_cn_50k.txt"
    f_en_freq = raw_dir / "en_50k.txt"

    download(URLS["pinyin_single"], f_single)
    download(URLS["pinyin_phrase"], f_phrase)
    download(URLS["jieba_dict"], f_jieba)
    if not download(URLS["zh_freq"], f_zh_freq):
        download(URLS["zh_freq_fallback"], f_zh_freq)
    download(URLS["en_freq"], f_en_freq)

    char_pys = parse_single_char_pinyin(f_single)
    phrase_pys = parse_phrase_pinyin(f_phrase, max_word_len=5)
    freqs = parse_zh_frequencies(f_jieba, f_zh_freq)

    print(
        f"Loaded readings: {len(char_pys)} single chars, {len(phrase_pys)} polyphone phrases; "
        f"{len(freqs)} frequency-weighted Simplified ZH words"
    )

    zh_entries: dict[tuple[str, str], int] = {}

    # 1. Include common single characters with empirically-weighted polyphone readings!
    # Compute each character's actual reading share across all frequency-weighted multi-char
    # words so rare/archaic secondary readings (`她=chi`, `会=kuai`, `说=shui`, `也=yi`,
    # `给=ji`, `或=yu`) NEVER inherit a fraction of the primary reading's massive frequency!
    from collections import Counter, defaultdict

    reading_votes: dict[str, Counter] = defaultdict(Counter)
    for word, freq in freqs.items():
        if len(word) < 2:
            continue
        if word in phrase_pys:
            syls = phrase_pys[word].split()
        else:
            syls = [char_pys[c][0] for c in word if c in char_pys]
        if len(syls) == len(word):
            for ch, s in zip(word, syls):
                reading_votes[ch][s] += max(1, freq)

    for ch, pys in char_pys.items():
        base_f = freqs.get(ch, 5)
        votes = reading_votes.get(ch)
        total_v = sum(votes.values()) if votes else 0
        for idx, py in enumerate(pys):
            if total_v > 0:
                share = votes.get(py, 0) / total_v
                if share >= 0.02:
                    w_f = max(1, int(base_f * share))
                elif idx == 0 and votes.get(py, 0) == 0 and base_f >= 50:
                    w_f = max(1, int(base_f * 0.25))
                else:
                    # Archaic / dialect secondary reading: keep searchable, never pollute Top-5!
                    w_f = max(1, min(5, int(base_f * share)))
            else:
                w_f = base_f if idx == 0 else max(1, min(5, base_f // (20 * (idx + 1))))
            zh_entries[(ch, py)] = max(zh_entries.get((ch, py), 0), w_f)

    # 2. Frequency-weighted multi-character Simplified Chinese words
    for word, freq in freqs.items():
        if len(word) < 2:
            continue
        if word in phrase_pys:
            py = phrase_pys[word]
        else:
            parts = [char_pys[c][0] for c in word if c in char_pys]
            if len(parts) != len(word):
                continue
            py = " ".join(parts)
        zh_entries[(word, py)] = max(zh_entries.get((word, py), 0), freq)

    # Keep ALL Unihan single characters (BMP + Extensions A–J, ~40K+ chars) so rare
    # characters like 𰻞 (U+30EDE) are always findable, plus top frequency-weighted phrases.
    singles = [(w, py, fr) for (w, py), fr in zh_entries.items() if len(w) == 1]
    singles.sort(key=lambda x: x[2], reverse=True)

    phrases = [(w, py, fr) for (w, py), fr in zh_entries.items() if len(w) > 1]
    phrases.sort(key=lambda x: x[2], reverse=True)
    phrases = phrases[: max(0, args.max_zh)]

    all_zh = singles + phrases
    all_zh.sort(key=lambda x: x[2], reverse=True)

    zh_out = args.out_dir / "zh_simplified.tsv"
    with zh_out.open("w", encoding="utf-8") as f:
        for word, py, freq in all_zh:
            f.write(f"{word}\t{py}\t{freq}\n")
    print(f"Wrote {len(all_zh)} frequency-calibrated Chinese entries -> {zh_out}")

    en_out = args.out_dir / "en_freq.txt"
    en_count = build_english_freq(f_en_freq, en_out, args.max_en)
    print(f"Wrote {en_count} English entries -> {en_out}")


if __name__ == "__main__":
    main()

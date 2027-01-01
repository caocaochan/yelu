#!/usr/bin/env python3
"""Curated lexicon builder & 4-corpus Zipf frequency calibrator for data/ime_full.imedict.

Preserves 100% of base single-character Unihan coverage (BMP + Ext A-J), EN words (40K),
conversational bigrams (100K), and trigrams, then enriches & calibrates 2-4 char
Simplified Chinese words using:
  1. 4-corpus frequency rank ensemble:
     - SUBTLEX-CH (spoken Mandarin film/TV subtitles)
     - BLCUmixed (15B-char BLCU BCC Mixed Corpus)
     - BilibiliSmall (modern Chinese internet, food, tech, slang, daily life)
     - Webnovel (vivid idioms, chengyu, modern literary/conversational Mandarin)
  2. CC-CEDICT (CC BY-SA 4.0) — ~104K human-edited entries with verified Pinyin
  3. Tsinghua THUOCL (food, IT, chengyu, diming, medical, animal, caijing, car, law)
  4. Jieba MIT dictionary (freq >= 5)
"""

from __future__ import annotations

import argparse
import json
import math
import pathlib
import re
import sys
import zipfile

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from download_lexicons import parse_phrase_pinyin, parse_single_char_pinyin
from enrich_bigrams import is_spam, read_imedict, write_imedict

SIMP_CJK_RE = re.compile(r"^[\u4e00-\u9fff]+$")
CEDICT_LINE_RE = re.compile(r"^(\S+)\s+(\S+)\s+\[([^\]]+)\]\s+/(.+)/")
BASE_ZH_COUNT = 155_077


def parse_cedict(path: pathlib.Path) -> dict[str, list[str]]:
    """Return {simplified_word: [apostrophe_joined_pinyin, ...]} preserving ALL valid
    polyphonic readings (e.g. `长大` -> `zhang'da`, `chang'da`; `行长` -> `hang'zhang`)."""
    out: dict[str, list[str]] = {}
    if not path.exists():
        return out
    for raw in path.read_text(encoding="utf-8", errors="ignore").splitlines():
        if not raw or raw.startswith("#"):
            continue
        m = CEDICT_LINE_RE.match(raw)
        if not m:
            continue
        _trad, simp, py_raw, defs = m.groups()
        if not (2 <= len(simp) <= 4) or not SIMP_CJK_RE.match(simp):
            continue
        if defs.startswith("variant of ") or defs.startswith("old variant of "):
            continue
        syls: list[str] = []
        valid = True
        for tok in py_raw.strip().split():
            t = tok.lower().replace("u:", "v")
            t = re.sub(r"[1-5]$", "", t)
            if not t.isalpha() or not t.isascii():
                valid = False
                break
            if t == "r":
                t = "er"
            syls.append(t)
        if not valid or len(syls) != len(simp):
            continue
        py_str = "'".join(syls)
        readings = out.setdefault(simp, [])
        if py_str not in readings:
            readings.append(py_str)
    return out


def parse_thuocl(raw_dir: pathlib.Path) -> dict[str, int]:
    """Parse all THUOCL_*.txt files into {word: max_freq}."""
    freqs: dict[str, int] = {}
    for p in sorted(raw_dir.glob("THUOCL_*.txt")):
        for raw in p.read_text(encoding="utf-8", errors="ignore").splitlines():
            parts = raw.strip().split()
            if len(parts) < 2:
                continue
            w = parts[0]
            if not (2 <= len(w) <= 4) or not SIMP_CJK_RE.match(w):
                continue
            try:
                f = max(1, int(parts[1]))
            except ValueError:
                continue
            if f > freqs.get(w, 0):
                freqs[w] = f
    return freqs


def parse_yomitan_freq_zip(zip_path: pathlib.Path, max_rank: int | None = None) -> dict[str, int]:
    """Parse a Yomitan frequency zip (`term_meta_bank_*.json`) into {word: best_rank} (1 = top)."""
    ranks: dict[str, int] = {}
    if not zip_path.exists():
        return ranks
    with zipfile.ZipFile(zip_path) as z:
        for name in z.namelist():
            if not name.startswith("term_meta_bank_") or not name.endswith(".json"):
                continue
            rows = json.loads(z.read(name).decode("utf-8"))
            for row in rows:
                if len(row) < 3 or row[1] != "freq":
                    continue
                w = row[0]
                if not isinstance(w, str) or not (2 <= len(w) <= 4) or not SIMP_CJK_RE.match(w):
                    continue
                val = row[2]
                if isinstance(val, dict):
                    val = val.get("value")
                if not isinstance(val, (int, float)) or val <= 0:
                    continue
                r = int(val)
                if max_rank is not None and r > max_rank:
                    continue
                prev = ranks.get(w)
                if prev is None or r < prev:
                    ranks[w] = r
    return ranks


def rank_to_log_prob(
    subtlex_rank: int | None,
    blcu_rank: int | None,
    bili_rank: int | None,
    novel_rank: int | None,
) -> float | None:
    """Blend 4-corpus Zipf ranks (1 = top word) into calibrated log_prob in [-10.8, -0.5]."""
    eff: list[float] = []
    if subtlex_rank is not None:
        eff.append(max(1.0, subtlex_rank * 0.80))
    if blcu_rank is not None:
        eff.append(float(max(1, blcu_rank)))
    if bili_rank is not None:
        # BilibiliSmall is huge & modern (great for everyday food/tech/slang)
        eff.append(max(1.0, bili_rank * 0.90))
    if novel_rank is not None:
        eff.append(max(1.0, novel_rank * 1.10))
    if not eff:
        return None
    eff.sort()
    # Combine top 1-2 ranks smoothly; words present in >=2 independent corpora get a clean boost
    if len(eff) >= 2:
        r = eff[0] * 0.65 + math.sqrt(eff[0] * eff[1]) * 0.35
        # Small corroboration bonus when present in 3+ corpora
        if len(eff) >= 3:
            r = max(1.0, r * 0.88)
    else:
        r = eff[0] * 1.25
    lp = -0.55 - 0.90 * math.log(r)
    return round(max(-10.8, min(-0.55, lp)), 4)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--extra-dicts-dir",
        type=pathlib.Path,
        default=None,
        help="Optional folder containing [ZH Freq] BLCUmixed.zip & [ZH Freq] SUBTLEX-CH.zip",
    )
    parser.add_argument(
        "--megadict-freq-dir",
        type=pathlib.Path,
        default=None,
        help="Optional folder containing BilibiliSmall.zip & Webnovel.zip",
    )
    args = parser.parse_args()

    dict_path = pathlib.Path("data/ime_full.imedict")
    base_backup = pathlib.Path("data/ime_full.base.imedict")
    raw_dir = pathlib.Path("data/lexicons/raw")

    if base_backup.exists():
        zh, en, bigrams, trigrams = read_imedict(base_backup)
    else:
        zh, en, bigrams, trigrams = read_imedict(dict_path)
        if len(zh) > BASE_ZH_COUNT:
            zh = zh[:BASE_ZH_COUNT]
        write_imedict(base_backup, zh, en, bigrams, trigrams)
        print(f"Saved clean base snapshot -> {base_backup} ({len(zh)} ZH)")

    print(f"Base dict: {len(zh)} ZH, {len(en)} EN, {len(bigrams)} bigrams, {len(trigrams)} trigrams")

    char_pys = parse_single_char_pinyin(raw_dir / "pinyin.txt")
    phrase_pys = parse_phrase_pinyin(raw_dir / "large_pinyin.txt", max_word_len=4)
    cedict_pys = parse_cedict(raw_dir / "cedict_ts.u8")
    thuocl_freqs = parse_thuocl(raw_dir)

    blcu_ranks: dict[str, int] = {}
    subtlex_ranks: dict[str, int] = {}
    if args.extra_dicts_dir and args.extra_dicts_dir.exists():
        blcu_ranks = parse_yomitan_freq_zip(args.extra_dicts_dir / "[ZH Freq] BLCUmixed.zip")
        subtlex_ranks = parse_yomitan_freq_zip(args.extra_dicts_dir / "[ZH Freq] SUBTLEX-CH.zip")

    bili_ranks: dict[str, int] = {}
    novel_ranks: dict[str, int] = {}
    if args.megadict_freq_dir and args.megadict_freq_dir.exists():
        bili_ranks = parse_yomitan_freq_zip(
            args.megadict_freq_dir / "BilibiliSmall.zip", max_rank=120_000
        )
        novel_ranks = parse_yomitan_freq_zip(
            args.megadict_freq_dir / "Webnovel.zip", max_rank=80_000
        )

    jieba_freqs: dict[str, int] = {}
    jieba_path = raw_dir / "jieba_dict.txt"
    if jieba_path.exists():
        for raw in jieba_path.read_text(encoding="utf-8", errors="ignore").splitlines():
            parts = raw.strip().split()
            if len(parts) < 2:
                continue
            w = parts[0]
            if not (2 <= len(w) <= 4) or not SIMP_CJK_RE.match(w):
                continue
            try:
                f = max(1, int(parts[1]))
            except ValueError:
                continue
            if f > jieba_freqs.get(w, 0):
                jieba_freqs[w] = f

    print(
        f"Loaded sources: {len(blcu_ranks)} BLCUmixed, {len(subtlex_ranks)} SUBTLEX-CH, "
        f"{len(bili_ranks)} BilibiliSmall(<=120K), {len(novel_ranks)} Webnovel(<=80K), "
        f"{len(cedict_pys)} CC-CEDICT, {len(thuocl_freqs)} THUOCL, {len(jieba_freqs)} Jieba"
    )

    def resolve_pinyins(w: str) -> list[str]:
        if w in cedict_pys:
            return cedict_pys[w]
        if w in phrase_pys:
            return ["'".join(phrase_pys[w].split())]
        parts = [char_pys[c][0] for c in w if c in char_pys]
        if len(parts) == len(w):
            return ["'".join(parts)]
        return []

    def resolve_pinyin(w: str) -> str | None:
        pys = resolve_pinyins(w)
        return pys[0] if pys else None

    # 1. Calibrate existing multi-char entries using the 4-corpus rank ensemble!
    recalibrated = 0
    new_zh: list[tuple[str, str, float]] = []
    existing_words: set[str] = set()
    existing_pairs: set[tuple[str, str]] = set()
    for py, w, lp in zh:
        if 2 <= len(w) <= 4:
            rank_lp = rank_to_log_prob(
                subtlex_ranks.get(w),
                blcu_ranks.get(w),
                bili_ranks.get(w),
                novel_ranks.get(w),
            )
            if rank_lp is not None:
                blended = round(0.40 * lp + 0.60 * rank_lp, 4)
                lp = max(lp, blended) if rank_lp > lp else round(0.60 * lp + 0.40 * rank_lp, 4)
                recalibrated += 1
        new_zh.append((py, w, lp))
        existing_words.add(w)
        existing_pairs.add((py, w))
    zh = new_zh

    added_freq_corpus = 0
    added_cedict = 0
    added_thuocl = 0
    added_jieba = 0

    def try_add(w: str, py: str | None, lp: float) -> bool:
        if not py or is_spam(w) or (py, w) in existing_pairs:
            return False
        zh.append((py, w, lp))
        existing_words.add(w)
        existing_pairs.add((py, w))
        return True

    # Ensure alternate valid polyphone readings from CC-CEDICT are never locked out!
    added_polyphones = 0
    for w, pys in cedict_pys.items():
        if len(pys) > 1 and not is_spam(w):
            base_lp = rank_to_log_prob(
                subtlex_ranks.get(w),
                blcu_ranks.get(w),
                bili_ranks.get(w),
                novel_ranks.get(w),
            ) or -5.5
            for alt_idx, py in enumerate(pys):
                if try_add(w, py, round(base_lp - 0.15 * alt_idx, 4)):
                    added_polyphones += 1
    if added_polyphones:
        print(f"  Preserved {added_polyphones:,} additional CC-CEDICT polyphone readings")

    # 2. Add missing words from the 4-corpus ensemble (require either BLCU/SUBTLEX OR
    # top-60K Bilibili/Webnovel OR corroborated by CC-CEDICT/THUOCL/Jieba so zero noise sneaks in!)
    all_ranked = (
        set(blcu_ranks.keys())
        | set(subtlex_ranks.keys())
        | set(bili_ranks.keys())
        | set(novel_ranks.keys())
    )
    for w in all_ranked:
        if w in existing_words or is_spam(w):
            continue
        br = bili_ranks.get(w)
        nr = novel_ranks.get(w)
        in_core_freq = (w in blcu_ranks) or (w in subtlex_ranks)
        in_lexicon = (w in cedict_pys) or (w in thuocl_freqs) or (w in jieba_freqs) or (w in phrase_pys)
        in_top_modern = (br is not None and br <= 80_000) or (nr is not None and nr <= 40_000)
        if not (in_core_freq or in_lexicon or in_top_modern):
            continue
        py = resolve_pinyin(w)
        rank_lp = rank_to_log_prob(subtlex_ranks.get(w), blcu_ranks.get(w), br, nr)
        if py and rank_lp is not None and try_add(w, py, rank_lp):
            added_freq_corpus += 1

    # 3. Remaining CC-CEDICT human-edited words (calibrated cleanly below ranked corpus words)
    for w, py in cedict_pys.items():
        if w in existing_words or is_spam(w):
            continue
        tf = thuocl_freqs.get(w, 0)
        jf = jieba_freqs.get(w, 0)
        signal = max(jf * 2, tf)
        lp = round(max(-10.8, min(-9.4, -10.8 + 0.14 * math.log1p(signal))), 4) if signal > 0 else -10.5
        if try_add(w, py, lp):
            added_cedict += 1

    # 4. Remaining THUOCL domain words (food, IT, chengyu, places, medical, animals, finance, cars, law)
    for w, tf in thuocl_freqs.items():
        if w in existing_words or is_spam(w):
            continue
        py = resolve_pinyin(w)
        lp = round(max(-10.9, min(-9.6, -10.9 + 0.14 * math.log1p(tf))), 4)
        if try_add(w, py, lp):
            added_thuocl += 1

    # 5. Remaining Jieba words with freq >= 5
    for w, jf in jieba_freqs.items():
        if jf < 5 or w in existing_words or is_spam(w):
            continue
        py = resolve_pinyin(w)
        lp = round(max(-11.1, min(-9.8, -11.1 + 0.16 * math.log1p(jf))), 4)
        if try_add(w, py, lp):
            added_jieba += 1

    write_imedict(dict_path, zh, en, bigrams, trigrams)
    size_mb = dict_path.stat().st_size / (1024 * 1024)
    print(
        f"Rebuilt {dict_path}: recalibrated={recalibrated}, +{added_freq_corpus} 4-corpus, "
        f"+{added_cedict} CC-CEDICT, +{added_thuocl} THUOCL, +{added_jieba} Jieba(>=5) "
        f"-> total {len(zh)} ZH ({size_mb:.2f} MB)"
    )

    by_w = {w: (py, lp) for py, w, lp in zh}
    for check in [
        "小笼包", "中国人", "支付宝", "麻辣烫", "螺蛳粉", "煎饼果子",
        "宫保鸡丁", "麻婆豆腐", "肉夹馍", "云计算", "深度学习",
        "打工人", "内卷", "躺平", "显眼包", "遥遥领先", "原神", "二次元",
        "胡说八道", "一举两得", "应机立断", "不厌其烦", "比翼齐飞",
    ]:
        print(
            f"  verify {check}: {by_w.get(check)} "
            f"(SUB={subtlex_ranks.get(check)}, BLCU={blcu_ranks.get(check)}, "
            f"BILI={bili_ranks.get(check)}, NOVEL={novel_ranks.get(check)})"
        )


if __name__ == "__main__":
    main()

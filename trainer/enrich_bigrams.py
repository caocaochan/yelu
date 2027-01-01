"""Enrich data/ime_full.imedict with real Chinese bigrams & high-frequency conversational phrases
extracted from our clean conversational corpus (e.g. data/shards_v2/train.bin + vocab.json).

Uses multi-syllable phrase alignment across the 100K+ rime-ice lexicon to determine each
character's true primary Mandarin pronunciation (e.g. 是 -> shi, 的 -> de, never archaic ti/di)
and strips gambling/spam keywords so bigrams stay clean and conversational.
"""

from __future__ import annotations

import argparse
import json
import math
import pathlib
import struct
from collections import Counter, defaultdict

import numpy as np

MAGIC = b"IMEDICT1"

SPAM_KEYWORDS = (
    "老虎机", "棋牌", "博彩", "赌场", "娱乐城", "时时彩", "六合彩",
    "捕鱼", "炸金花", "百家乐", "葡京", "威尼斯人", "太阳城", "赌博",
    "色情", "裸聊", "代孕", "办证", "外围女", "一夜情", "澳门威尼斯", "澳门葡京", "澳门赌场",
)


def is_spam(s: str) -> bool:
    return any(kw in s for kw in SPAM_KEYWORDS)


def is_cjk_str(s: str) -> bool:
    if not s:
        return False
    for ch in s:
        cp = ord(ch)
        if not (0x4E00 <= cp <= 0x9FFF or 0x3400 <= cp <= 0x4DBF or 0x20000 <= cp <= 0x3347F):
            return False
    return True


def read_imedict(path: pathlib.Path):
    data = path.read_bytes()
    assert data[:8] == MAGIC, "Invalid IMEDICT1 magic"
    pos = 8

    def read_u32():
        nonlocal pos
        v = struct.unpack_from("<I", data, pos)[0]
        pos += 4
        return v

    def read_f32():
        nonlocal pos
        v = struct.unpack_from("<f", data, pos)[0]
        pos += 4
        return v

    def read_str():
        nonlocal pos
        n = struct.unpack_from("<H", data, pos)[0]
        pos += 2
        s = data[pos : pos + n].decode("utf-8")
        pos += n
        return s

    zh = []
    for _ in range(read_u32()):
        zh.append((read_str(), read_str(), read_f32()))

    en = []
    for _ in range(read_u32()):
        en.append((read_str(), read_f32()))

    bigrams = []
    for _ in range(read_u32()):
        bigrams.append((read_str(), read_str(), read_f32()))

    trigrams = []
    for _ in range(read_u32()):
        trigrams.append((read_str(), read_str(), read_str(), read_f32()))

    return zh, en, bigrams, trigrams


def write_imedict(path: pathlib.Path, zh, en, bigrams, trigrams):
    parts = [MAGIC]

    def put_str(s: str):
        b = s.encode("utf-8")
        parts.append(struct.pack("<H", len(b)))
        parts.append(b)

    parts.append(struct.pack("<I", len(zh)))
    for py, word, lp in zh:
        put_str(py)
        put_str(word)
        parts.append(struct.pack("<f", lp))

    parts.append(struct.pack("<I", len(en)))
    for word, lp in en:
        put_str(word)
        parts.append(struct.pack("<f", lp))

    parts.append(struct.pack("<I", len(bigrams)))
    for w1, w2, lp in bigrams:
        put_str(w1)
        put_str(w2)
        parts.append(struct.pack("<f", lp))

    parts.append(struct.pack("<I", len(trigrams)))
    for w1, w2, w3, lp in trigrams:
        put_str(w1)
        put_str(w2)
        put_str(w3)
        parts.append(struct.pack("<f", lp))

    path.write_bytes(b"".join(parts))


def main():
    root = pathlib.Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser()
    parser.add_argument("--dict", type=pathlib.Path, default=root / "data" / "ime_full.imedict")
    parser.add_argument("--shards-dir", type=pathlib.Path, default=root / "data" / "shards_v3")
    parser.add_argument("--max-bigrams", type=int, default=180_000)
    parser.add_argument("--max-trigrams", type=int, default=60_000)
    args = parser.parse_args()

    dict_path = args.dict
    vocab_path = args.shards_dir / "vocab.json"
    train_bin = args.shards_dir / "train.bin"

    print(f"Loading base {dict_path} ...")
    zh, en, orig_bigrams, orig_trigrams = read_imedict(dict_path)
    # Strip any legacy spam bigrams before merging clean conversational bigrams
    orig_bigrams = [(w1, w2, lp) for w1, w2, lp in orig_bigrams if not (is_spam(w1) or is_spam(w2))]
    print(f"  Base: {len(zh):,} ZH, {len(en):,} EN, {len(orig_bigrams):,} bigrams, {len(orig_trigrams):,} trigrams")

    # 1. Determine each character's TRUE primary Mandarin pronunciation by counting
    #    (char, syllable) usage across ALL 100K+ multi-syllable words in the lexicon!
    #    (Weights higher-frequency words more heavily -> 是=shi, 的=de, 了=le, 着=zhe, 长=chang, etc.)
    char_py_votes: dict[str, Counter] = defaultdict(Counter)
    char_fallback_py: dict[str, tuple[str, float]] = {}
    existing_zh_pairs: dict[tuple[str, str], float] = {}

    for py, word, lp in zh:
        existing_zh_pairs[(py, word)] = max(existing_zh_pairs.get((py, word), -99.0), lp)
        syls = py.split("'")
        if len(syls) == len(word) and len(word) >= 2 and is_cjk_str(word):
            weight = math.exp(max(-12.0, lp))
            for ch, s in zip(word, syls):
                char_py_votes[ch][s] += weight
        elif len(word) == 1 and len(syls) == 1 and is_cjk_str(word):
            prev = char_fallback_py.get(word)
            if prev is None or lp > prev[1]:
                char_fallback_py[word] = (py, lp)

    char_best_py: dict[str, str] = {}
    for ch, counter in char_py_votes.items():
        char_best_py[ch] = counter.most_common(1)[0][0]
    for ch, (py, _) in char_fallback_py.items():
        char_best_py.setdefault(ch, py)

    # Sanity verify primary readings of common polyphonic chars!
    for ch, expected in [("我", "wo"), ("是", "shi"), ("你", "ni"), ("的", "de"), ("了", "le"), ("得", "de")]:
        got = char_best_py.get(ch)
        print(f"  Primary reading `{ch}` -> `{got}` (expected `{expected}`)")
        assert got == expected, f"Bad primary reading for {ch}: got {got}, expected {expected}"

    # 2. Load training corpus vocab & tokens
    vocab_data = json.loads(vocab_path.read_text(encoding="utf-8"))
    if isinstance(vocab_data, dict) and "id_to_token" in vocab_data:
        id_to_tok = vocab_data["id_to_token"]
    elif isinstance(vocab_data, dict) and "tokens" in vocab_data:
        id_to_tok = vocab_data["tokens"]
    elif isinstance(vocab_data, list):
        id_to_tok = vocab_data
    else:
        max_id = max(vocab_data.values())
        id_to_tok = [""] * (max_id + 1)
        for tok, idx in vocab_data.items():
            id_to_tok[idx] = tok

    print(f"Streaming {train_bin} ({train_bin.stat().st_size // 2:,} tokens, vocab={len(id_to_tok):,}) ...")
    arr = np.fromfile(train_bin, dtype=np.uint16)
    unigram_counts = np.bincount(arr, minlength=len(id_to_tok))

    # Precompute each token's strongest right-neighbor conditional probability so we NEVER
    # promote incomplete BPE subword fragments (e.g., `为什` where P(么|为什)=0.99, or `的问` where P(题|的问)=0.98)!
    a = arr[:-1].astype(np.uint32)
    b = arr[1:].astype(np.uint32)
    valid = (a >= 4) & (b >= 4)
    keys = (a[valid] << 16) | b[valid]
    uniq_keys, counts = np.unique(keys, return_counts=True)
    mask = counts >= 12
    uniq_keys = uniq_keys[mask]
    counts = counts[mask]
    order = np.argsort(-counts)
    uniq_keys = uniq_keys[order]
    counts = counts[order]

    max_right_cnt: dict[int, int] = {}
    for k, cnt in zip(uniq_keys, counts):
        id1 = int(k >> 16)
        if id1 not in max_right_cnt:
            max_right_cnt[id1] = int(cnt)

    # Build word -> known multi-syllable pinyin readings from base lexicon so polyphonic
    # compounds (`音乐`, `长大`, `便宜`, `行长`) NEVER get corrupted by single-char fallback!
    word_to_pys: dict[str, list[str]] = defaultdict(list)
    for py, w, _lp in zh:
        if len(w) >= 2 and py not in word_to_pys[w]:
            word_to_pys[w].append(py)

    # 3. Promote everyday 2-to-4-char COMPLETE Chinese words/phrases from the conversational corpus
    #    (captures spoken combos like 我是, 你的, 我的, 不是, 就是, 这是 and calibrates everyday
    #     spoken words like 我是/老师 above Wikipedia/web words like 网上/历史!)
    total_tokens = max(1.0, float(len(arr)))
    ref_count = total_tokens * 0.00014  # scales smoothly with corpus size (~3,600 at 26M, ~14,000 at 100M)
    added_vocab_phrases = 0
    skipped_fragments = 0
    for tid, tok in enumerate(id_to_tok):
        if tid < 4 or not (2 <= len(tok) <= 4) or not is_cjk_str(tok) or is_spam(tok):
            continue
        cnt = int(unigram_counts[tid])
        if cnt < 40:
            continue
        known_pys = word_to_pys.get(tok)
        if known_pys:
            target_pys = known_pys
        elif all(ch in char_best_py for ch in tok):
            target_pys = ["'".join(char_best_py[ch] for ch in tok)]
        else:
            continue
        cal_lp = max(-5.8, min(-0.85, -1.55 + 0.85 * math.log(float(cnt) / ref_count)))
        for py in target_pys:
            old_lp = existing_zh_pairs.get((py, tok))
            if old_lp is None:
                # Reject incomplete fragments where >55% of occurrences are followed by 1 fixed token
                right_ratio = float(max_right_cnt.get(tid, 0)) / float(cnt)
                if right_ratio >= 0.55:
                    skipped_fragments += 1
                    continue
                existing_zh_pairs[(py, tok)] = cal_lp
                added_vocab_phrases += 1
            elif cnt >= 250 and cal_lp > old_lp + 0.25:
                existing_zh_pairs[(py, tok)] = max(old_lp, cal_lp)
    print(f"  Promoted {added_vocab_phrases:,} complete spoken phrases (filtered out {skipped_fragments:,} fragments)")

    # 4. Extract top N clean Chinese/bilingual conversational bigrams
    bigram_map: dict[tuple[str, str], float] = {(w1, w2): lp for w1, w2, lp in orig_bigrams}
    max_bg = args.max_bigrams
    added_bg = 0
    added_2char = 0
    for k, cnt in zip(uniq_keys, counts):
        id1 = int(k >> 16)
        id2 = int(k & 0xFFFF)
        w1 = id_to_tok[id1]
        w2 = id_to_tok[id2]
        if not w1 or not w2 or is_spam(w1) or is_spam(w2):
            continue
        w1_ok = is_cjk_str(w1) or (w1.isascii() and w1.isalpha() and len(w1) >= 2)
        w2_ok = is_cjk_str(w2) or (w2.isascii() and w2.isalpha() and len(w2) >= 2)
        if not (w1_ok and w2_ok) or not (is_cjk_str(w1) or is_cjk_str(w2)):
            continue

        c1 = float(unigram_counts[id1]) + 10.0
        lp = max(-8.5, min(-0.15, math.log(float(cnt) / c1)))

        if added_bg < max_bg and (w1, w2) not in bigram_map:
            bigram_map[(w1, w2)] = lp
            added_bg += 1

        if (
            added_2char < 2_500
            and cnt >= 150
            and len(w1) == 1
            and len(w2) == 1
            and is_cjk_str(w1)
            and is_cjk_str(w2)
            and w1 in char_best_py
            and w2 in char_best_py
        ):
            phrase = w1 + w2
            if not is_spam(phrase):
                py = f"{char_best_py[w1]}'{char_best_py[w2]}"
                phrase_lp = max(-5.8, min(-1.1, -1.55 + 0.85 * math.log(float(cnt) / ref_count)))
                old_lp = existing_zh_pairs.get((py, phrase))
                if old_lp is None or phrase_lp > old_lp + 0.4:
                    existing_zh_pairs[(py, phrase)] = phrase_lp
                    added_2char += 1

        if added_bg >= max_bg and added_2char >= 2_500:
            break

    # 5. Extract top clean Chinese conversational trigrams (`w1, w2, w3`) so Stage-1 N-gram LM
    #    has real 3-token context instead of only 19 seed trigrams!
    trigram_map: dict[tuple[str, str, str], float] = {
        (w1, w2, w3): lp
        for w1, w2, w3, lp in orig_trigrams
        if not (is_spam(w1) or is_spam(w2) or is_spam(w3))
    }
    added_tg = 0
    if args.max_trigrams > 0 and len(arr) >= 3:
        t1 = arr[:-2].astype(np.uint64)
        t2 = arr[1:-1].astype(np.uint64)
        t3 = arr[2:].astype(np.uint64)
        tvalid = (t1 >= 6) & (t2 >= 6) & (t3 >= 6)
        tkeys = (t1[tvalid] << 32) | (t2[tvalid] << 16) | t3[tvalid]
        ut_keys, ut_counts = np.unique(tkeys, return_counts=True)
        tmask = ut_counts >= 15
        ut_keys = ut_keys[tmask]
        ut_counts = ut_counts[tmask]
        torder = np.argsort(-ut_counts)
        bg_counts_lookup = {int(k): int(c) for k, c in zip(uniq_keys, counts)}
        for k, cnt in zip(ut_keys[torder], ut_counts[torder]):
            id1 = int((k >> 32) & 0xFFFF)
            id2 = int((k >> 16) & 0xFFFF)
            id3 = int(k & 0xFFFF)
            w1, w2, w3 = id_to_tok[id1], id_to_tok[id2], id_to_tok[id3]
            if not (is_cjk_str(w1) and is_cjk_str(w2) and is_cjk_str(w3)):
                continue
            if is_spam(w1) or is_spam(w2) or is_spam(w3):
                continue
            bg_c = float(bg_counts_lookup.get((id1 << 16) | id2, int(cnt))) + 5.0
            lp = max(-8.5, min(-0.15, math.log(float(cnt) / bg_c)))
            if (w1, w2, w3) not in trigram_map:
                trigram_map[(w1, w2, w3)] = lp
                added_tg += 1
                if added_tg >= args.max_trigrams:
                    break

    new_zh = [(py, word, lp) for (py, word), lp in existing_zh_pairs.items()]
    new_bigrams = [(w1, w2, lp) for (w1, w2), lp in bigram_map.items()]
    new_trigrams = [(w1, w2, w3, lp) for (w1, w2, w3), lp in trigram_map.items()]

    for py, w in [("wo'shi", "我是"), ("wan'shang", "晚上"), ("ni'de", "你的"), ("nan'dao", "难道"), ("lao'shi", "老师")]:
        print(f"  Check ({py}, {w}) -> log_prob = {existing_zh_pairs.get((py, w))}")

    write_imedict(dict_path, new_zh, en, new_bigrams, new_trigrams)
    print(
        f"Updated {dict_path} ({dict_path.stat().st_size / (1024*1024):.2f} MB): "
        f"{len(new_zh):,} ZH (+{added_vocab_phrases:,} corpus phrases, +{added_2char:,} 2-char), "
        f"{len(en):,} EN, {len(new_bigrams):,} bigrams (+{added_bg:,}), {len(new_trigrams):,} trigrams (+{added_tg:,})"
    )


if __name__ == "__main__":
    main()

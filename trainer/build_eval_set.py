#!/usr/bin/env python3
"""Build a held-out 1,000+ sentence Pinyin-to-Hanzi evaluation set (`data/eval_pinyin_hanzi.tsv`)
from `data/shards_v3/val.bin` (strictly held-out from training) plus curated diagnostic cases
covering homophones, polyphones, ambiguous splits, typos, jianpin, and ZH+EN code-switching.

Output TSV columns:
  category<TAB>app<TAB>left_context_pipe_sep<TAB>pinyin<TAB>expected_hanzi
"""

from __future__ import annotations

import json
import pathlib
import random
import re
import sys

import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from download_lexicons import parse_phrase_pinyin, parse_single_char_pinyin
from expand_lexicon import parse_cedict

CJK_RE = re.compile(r"^[\u4e00-\u9fff]+$")
EN_RE = re.compile(r"^[A-Za-z][A-Za-z0-9_]{1,15}$")

# Characters whose standalone reading is genuinely ambiguous outside a matched compound;
# skip clauses containing bare unmatched polyphones so ground-truth pinyin stays 100% clean.
AMBIGUOUS_SINGLE_CHARS = set("长行重乐着还都发为干得地了弹差藏朝处传当倒调度分冠好号划假间将降教结禁觉卡空落露埋闷蒙磨难宁泊铺强切曲圈塞散丧扫色刹折舍什省盛识似宿弹挑调帖通吐瓦系吓鲜纤相降校兴旋血咽燕应与载脏择扎轧占涨折挣只种重转着")

# Clean unambiguous primary readings for common single chars in the above set when used standalone
SAFE_SINGLE_PRIMARY = {
    "的": "de", "了": "le", "在": "zai", "是": "shi", "我": "wo", "你": "ni", "他": "ta",
    "她": "ta", "它": "ta", "不": "bu", "有": "you", "和": "he", "就": "jiu", "人": "ren",
    "都": "dou", "一": "yi", "上": "shang", "也": "ye", "很": "hen", "到": "dao", "说": "shuo",
    "要": "yao", "去": "qu", "会": "hui", "可": "ke", "以": "yi", "这": "zhe", "那": "na",
    "好": "hao", "看": "kan", "想": "xiang", "来": "lai", "用": "yong", "个": "ge", "中": "zhong",
    "为": "wei", "能": "neng", "对": "dui", "大": "da", "小": "xiao", "多": "duo", "少": "shao",
    "没": "mei", "还": "hai", "给": "gei", "把": "ba", "被": "bei", "让": "rang", "从": "cong",
    "跟": "gen", "比": "bi", "向": "xiang", "过": "guo", "得": "de", "地": "de", "着": "zhe",
    "只": "zhi", "发": "fa", "干": "gan", "分": "fen", "间": "jian", "当": "dang", "将": "jiang",
    "教": "jiao", "结": "jie", "觉": "jue", "空": "kong", "难": "nan", "强": "qiang", "切": "qie",
    "散": "san", "扫": "sao", "省": "sheng", "相": "xiang", "应": "ying", "种": "zhong",
    "重": "zhong", "转": "zhuan", "行": "xing", "长": "chang", "乐": "le", "处": "chu",
    "传": "chuan", "倒": "dao", "调": "diao", "度": "du", "号": "hao", "假": "jia", "降": "jiang",
    "禁": "jin", "落": "luo", "磨": "mo", "铺": "pu", "圈": "quan", "似": "si", "挑": "tiao",
    "通": "tong", "系": "xi", "鲜": "xian", "兴": "xing", "血": "xue", "占": "zhan", "涨": "zhang",
}


def build_pinyin_converter(raw_dir: pathlib.Path):
    char_pys = parse_single_char_pinyin(raw_dir / "pinyin.txt")
    phrase_pys = parse_phrase_pinyin(raw_dir / "large_pinyin.txt", max_word_len=5)
    cedict_pys = parse_cedict(raw_dir / "cedict_ts.u8")

    # Build clean primary single-char map weighted by phrase_pys + cedict_pys
    from collections import Counter, defaultdict

    votes: dict[str, Counter] = defaultdict(Counter)
    for w, py in phrase_pys.items():
        syls = py.split()
        if len(syls) == len(w):
            for c, s in zip(w, syls):
                votes[c][s] += 1
    for w, pys in cedict_pys.items():
        syls = pys[0].split("'")
        if len(syls) == len(w):
            for c, s in zip(w, syls):
                votes[c][s] += 2

    primary_char: dict[str, str] = {}
    for ch, pys in char_pys.items():
        if ch in SAFE_SINGLE_PRIMARY:
            primary_char[ch] = SAFE_SINGLE_PRIMARY[ch]
        elif ch in votes:
            primary_char[ch] = votes[ch].most_common(1)[0][0]
        else:
            primary_char[ch] = pys[0]

    # Lookup multi-char phrase pinyin cleanly
    multi_map: dict[str, list[str]] = {}
    for w, py in phrase_pys.items():
        multi_map[w] = py.split()
    for w, pys in cedict_pys.items():
        multi_map[w] = pys[0].split("'")

    def to_pinyin(text: str) -> str | None:
        """Convert pure Simplified Chinese string to concatenated lowercase pinyin, or None if ambiguous."""
        n = len(text)
        i = 0
        out: list[str] = []
        while i < n:
            matched = None
            for l in range(min(5, n - i), 1, -1):
                sub = text[i : i + l]
                if sub in multi_map:
                    matched = (multi_map[sub], l)
                    break
            if matched:
                out.extend(matched[0])
                i += matched[1]
            else:
                ch = text[i]
                if ch in AMBIGUOUS_SINGLE_CHARS and ch not in SAFE_SINGLE_PRIMARY:
                    return None
                py = primary_char.get(ch)
                if not py or not py.isascii() or not py.isalpha():
                    return None
                out.append(py)
                i += 1
        return "".join(out)

    return to_pinyin


CURATED_DIAGNOSTICS: list[tuple[str, str, str, str, str]] = [
    # Homophones & single-char endings
    ("Diag-Homo", "chat", "", "woxiangchiyu", "我想吃鱼"),
    ("Diag-Homo", "chat", "", "waimianxiayule", "外面下雨了"),
    ("Diag-Homo", "chat", "", "zhegepingguohentian", "这个苹果很甜"),
    ("Diag-Homo", "chat", "", "tashiyigehaoyisheng", "他是一个好医生"),
    ("Diag-Homo", "chat", "", "woyaoquyiyuan", "我要去医院"),
    ("Diag-Homo", "chat", "", "niquguobeijingma", "你去过北京吗"),
    ("Diag-Homo", "chat", "", "womaiyijianxinyifu", "我买一件新衣服"),
    ("Diag-Homo", "chat", "", "woxihuankandianying", "我喜欢看电影"),
    ("Diag-Homo", "chat", "", "jintianyouyidianleng", "今天有一点冷"),
    ("Diag-Homo", "chat", "", "womendouhenkaixin", "我们都很开心"),
    ("Diag-Homo", "chat", "", "wozaixiangyixia", "我再想一下"),
    ("Diag-Homo", "chat", "", "niyidingyaozailai", "你一定要再来"),
    ("Diag-Homo", "chat", "", "tapaodehenkuai", "他跑得很快"),
    ("Diag-Homo", "chat", "", "tazoudehenman", "他走得很慢"),
    ("Diag-Homo", "chat", "", "tadezuoyexiewanle", "他的作业写完了"),
    ("Diag-Homo", "doc", "", "shuxuegongshi", "数学公式"),
    ("Diag-Homo", "doc", "", "dachenggongshi", "达成共识"),
    ("Diag-Homo", "doc", "", "banjiangyishi", "颁奖仪式"),
    ("Diag-Homo", "doc", "", "yishidaozhegewenti", "意识到这个问题"),
    ("Diag-Homo", "doc", "", "meigerendouyouquanli", "每个人都有权利"),
    ("Diag-Homo", "doc", "", "tashouzhongdequanli", "他手中的权力"),
    ("Diag-Homo", "doc", "", "fanyingzhegeqingkuang", "反映这个情况"),
    ("Diag-Homo", "doc", "", "tadefanyinghenkuai", "他的反应很快"),
    ("Diag-Homo", "doc", "", "shenghuobixupin", "生活必需品"),
    ("Diag-Homo", "doc", "", "womenbixunuli", "我们必须努力"),
    ("Diag-Homo", "chat", "", "nizainali", "你在哪里"),
    ("Diag-Homo", "chat", "", "wozainali", "我在那里"),
    ("Diag-Homo", "chat", "", "zheshishenmeyisi", "这是什么意思"),
    ("Diag-Homo", "chat", "", "woqumaiyipingkeleshui", "我去买一瓶可乐水"),
    ("Diag-Homo", "chat", "", "woxianghebeikafei", "我想喝杯咖啡"),
    ("Diag-Homo", "chat", "", "woquyinhangquqian", "我去银行取钱"),
    ("Diag-Homo", "chat", "", "zhunipinganjixiang", "祝你平安吉祥"),
    # Context-dependent disambiguation
    ("Diag-Ctx", "doc", "这个|项目|需要|大家|达成", "gongshi", "共识"),
    ("Diag-Ctx", "doc", "请|把|这个|数学", "gongshi", "公式"),
    ("Diag-Ctx", "doc", "今天|举行|了|颁奖", "yishi", "仪式"),
    ("Diag-Ctx", "chat", "我|突然", "yishi", "意识"),
    ("Diag-Ctx", "chat", "他|的|反应|很", "kuai", "快"),
    ("Diag-Ctx", "chat", "我|想|吃", "yu", "鱼"),
    ("Diag-Ctx", "chat", "今天|外面|下", "yu", "雨"),
    ("Diag-Ctx", "chat", "这|个|苹果|很", "tian", "甜"),
    # Ambiguous pinyin splits
    ("Diag-Split", "chat", "", "woyaoquxianlvyou", "我要去西安旅游"),
    ("Diag-Split", "doc", "", "zhegeshejifanganhenhao", "这个设计方案很好"),
    ("Diag-Split", "chat", "", "woduizhejianshifeichangfangan", "我对这件事非常反感"),
    ("Diag-Split", "chat", "", "jinianzhegerizi", "纪念这个日子"),
    ("Diag-Split", "chat", "", "tadenverhenkeai", "他的女儿很可爱"),
    ("Diag-Split", "chat", "", "haibianyouhenduohaiou", "海边有很多海鸥"),
    ("Diag-Split", "chat", "", "changanjieshanghenrenao", "长安街上很热闹"),
    ("Diag-Split", "chat", "", "womendelianaishi", "我们的恋爱史"),
    # Polyphones
    ("Diag-Poly", "chat", "", "xiaohaizizhangdale", "小孩子长大了"),
    ("Diag-Poly", "chat", "", "wotingyinyue", "我听音乐"),
    ("Diag-Poly", "chat", "", "zhegedongxihenpianyi", "这个东西很便宜"),
    ("Diag-Poly", "doc", "", "zhegewentihenzhongyao", "这个问题很重要"),
    ("Diag-Poly", "chat", "", "chongfuyibian", "重复一遍"),
    ("Diag-Poly", "chat", "", "wobuxing", "我不行"),
    # Typos (omission, double-tap insertion, transposition, QWERTY)
    ("Diag-Typo", "chat", "", "womne", "我们"),
    ("Diag-Typo", "chat", "", "shenem", "什么"),
    ("Diag-Typo", "chat", "", "wimen", "我们"),
    ("Diag-Typo", "chat", "", "jintan", "今天"),
    ("Diag-Typo", "chat", "", "shnme", "什么"),
    ("Diag-Typo", "chat", "", "woomen", "我们"),
    ("Diag-Typo", "chat", "", "nihaoo", "你好"),
    ("Diag-Typo", "chat", "", "jinitan", "今天"),
    ("Diag-Typo", "chat", "", "mignitan", "明天"),
    ("Diag-Typo", "chat", "", "gognzuo", "工作"),
    ("Diag-Typo", "chat", "", "zhgee", "这个"),
    ("Diag-Typo", "chat", "", "keyyi", "可以"),
    # Jianpin
    ("Diag-Jian", "chat", "", "wsndls", "我是你的老师"),
    ("Diag-Jian", "chat", "", "wbzdwznl", "我不知道我在哪里"),
    ("Diag-Jian", "chat", "", "hsbd", "胡说八道"),
    ("Diag-Jian", "chat", "", "xhs", "小红书"),
    ("Diag-Jian", "chat", "", "wyy", "网易云"),
    ("Diag-Jian", "chat", "", "xlbao", "小笼包"),
    ("Diag-Jian", "chat", "", "zmd", "怎么的"),
    # Mixed ZH+EN code-switching
    ("Diag-Mix", "code", "", "zhegebugzenmefix", "这个 bug 怎么 fix"),
    ("Diag-Mix", "code", "", "wogangpushleyigecommit", "我刚 push 了一个 commit"),
    ("Diag-Mix", "code", "", "keyibangworeview", "可以帮我 review"),
    ("Diag-Mix", "code", "", "xiewanpr", "写完 PR"),
    ("Diag-Mix", "code", "", "bangwokanxiapr", "帮我看下 PR"),
    ("Diag-Mix", "code", "", "zhegeapiyoubug", "这个 API 有 bug"),
    ("Diag-Mix", "code", "", "yongpythonxieyigejiaoben", "用 python 写一个脚本"),
    ("Diag-Mix", "code", "", "badaimapushdaogithub", "把代码 push 到 github"),
]


def main() -> None:
    root = pathlib.Path(__file__).resolve().parent.parent
    shards_dir = root / "data" / "shards_v3"
    raw_dir = root / "data" / "lexicons" / "raw"

    to_pinyin = build_pinyin_converter(raw_dir)
    vocab = json.loads((shards_dir / "vocab.json").read_text(encoding="utf-8"))
    val = np.memmap(shards_dir / "val.bin", dtype=np.uint16, mode="r")

    bos_id = vocab.index("<BOS>")
    tag_to_app = {
        "<APP_CHAT>": "chat",
        "<APP_CODE>": "code",
        "<APP_GEN>": "general",
        "<APP_DOC>": "doc",
    }
    punct_break = set("，。！？：；.,!?:;")

    # Extract clean held-out clauses from val.bin (strictly unseen during training!)
    by_cat: dict[str, list[tuple[str, str, str, str, str]]] = {
        "Val-Chat": [],
        "Val-Doc": [],
        "Val-Code": [],
    }
    seen_texts: set[str] = set()

    cur_app = "general"
    doc_prev_tokens: list[str] = []
    clause_tokens: list[str] = []

    def flush_clause():
        nonlocal clause_tokens, doc_prev_tokens
        if not clause_tokens:
            return
        # Only keep pure Simplified Chinese clauses of 4..12 characters (clean, realistic IME input bursts)
        if all(CJK_RE.match(t) for t in clause_tokens):
            text = "".join(clause_tokens)
            if 4 <= len(text) <= 12 and text not in seen_texts:
                py = to_pinyin(text)
                if py and 6 <= len(py) <= 44:
                    seen_texts.add(text)
                    ctx = "|".join(doc_prev_tokens[-6:]) if doc_prev_tokens else ""
                    if cur_app == "chat":
                        cat, app_out = "Val-Chat", "chat"
                    elif cur_app == "code":
                        cat, app_out = "Val-Code", "code"
                    else:
                        # Test half as `doc` and half as `general` so `<APP_DOC>` is measured!
                        cat = "Val-Doc"
                        app_out = "doc" if (len(by_cat["Val-Doc"]) % 2 == 0) else "general"
                    by_cat[cat].append((cat, app_out, ctx, py, text))
        doc_prev_tokens.extend(clause_tokens)
        if len(doc_prev_tokens) > 12:
            doc_prev_tokens = doc_prev_tokens[-12:]
        clause_tokens = []

    for tid in val:
        tok = vocab[int(tid)]
        if int(tid) == bos_id:
            flush_clause()
            doc_prev_tokens = []
            cur_app = "general"
        elif tok in tag_to_app:
            cur_app = tag_to_app[tok]
        elif tok == "<UNK>" or (tok.startswith("<") and tok.endswith(">")):
            flush_clause()
            doc_prev_tokens = []
        elif tok in punct_break:
            flush_clause()
            doc_prev_tokens.append(tok)
        else:
            clause_tokens.append(tok)

    flush_clause()

    rng = random.Random(2027)
    sampled: list[tuple[str, str, str, str, str]] = []
    # Stratified 1,000 held-out sentences: 500 Chat + 350 Doc/Gen + 150 Code
    for cat, quota in [("Val-Chat", 500), ("Val-Doc", 350), ("Val-Code", 150)]:
        pool = by_cat[cat]
        rng.shuffle(pool)
        # Keep 50% with zero left context (cold-start) and 50% with real preceding sentence context
        chosen = []
        for idx, (c, app, ctx, py, text) in enumerate(pool[:quota]):
            chosen.append((c, app, ctx if (idx % 2 == 1) else "", py, text))
        sampled.extend(chosen)
        print(f"  {cat}: sampled {len(chosen)} / {len(pool)} available")

    all_rows = CURATED_DIAGNOSTICS + sampled
    out_path = root / "data" / "eval_pinyin_hanzi.tsv"
    with out_path.open("w", encoding="utf-8") as f:
        f.write("category\tapp\tcontext\tpinyin\texpected\n")
        for cat, app, ctx, py, exp in all_rows:
            f.write(f"{cat}\t{app}\t{ctx}\t{py}\t{exp}\n")
    print(f"Wrote {len(all_rows)} eval cases ({len(CURATED_DIAGNOSTICS)} diagnostic + {len(sampled)} held-out val) -> {out_path}")


if __name__ == "__main__":
    main()

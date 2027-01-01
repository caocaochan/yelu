//! Mandarin Hanyu Pinyin syllable table, fuzzy-pinyin rules, abbreviated-initial
//! matching, DAG multi-segmentation, and fast English/code cluster detection.

use std::collections::HashSet;
use std::sync::OnceLock;

/// Complete standard Mandarin Pinyin syllable set (without tones, using `v` for `ü` where needed).
pub const VALID_SYLLABLES: &[&str] = &[
    "a", "ai", "an", "ang", "ao",
    "ba", "bai", "ban", "bang", "bao", "bei", "ben", "beng", "bi", "bian", "biang", "biao", "bie", "bin", "bing", "bo", "bu",
    "ca", "cai", "can", "cang", "cao", "ce", "cen", "ceng", "cha", "chai", "chan", "chang", "chao", "che", "chen", "cheng", "chi", "chong", "chou", "chu", "chua", "chuai", "chuan", "chuang", "chui", "chun", "chuo", "ci", "cong", "cou", "cu", "cuan", "cui", "cun", "cuo",
    "da", "dai", "dan", "dang", "dao", "de", "dei", "den", "deng", "di", "dia", "dian", "diao", "die", "ding", "diu", "dong", "dou", "du", "duan", "dui", "dun", "duo",
    "e", "ei", "en", "eng", "er",
    "fa", "fan", "fang", "fei", "fen", "feng", "fiao", "fo", "fou", "fu",
    "ga", "gai", "gan", "gang", "gao", "ge", "gei", "gen", "geng", "gong", "gou", "gu", "gua", "guai", "guan", "guang", "gui", "gun", "guo",
    "ha", "hai", "han", "hang", "hao", "he", "hei", "hen", "heng", "hong", "hou", "hu", "hua", "huai", "huan", "huang", "hui", "hun", "huo",
    "ji", "jia", "jian", "jiang", "jiao", "jie", "jin", "jing", "jiong", "jiu", "ju", "juan", "jue", "jun",
    "ka", "kai", "kan", "kang", "kao", "ke", "kei", "ken", "keng", "kong", "kou", "ku", "kua", "kuai", "kuan", "kuang", "kui", "kun", "kuo",
    "la", "lai", "lan", "lang", "lao", "le", "lei", "leng", "li", "lia", "lian", "liang", "liao", "lie", "lin", "ling", "liu", "lo", "long", "lou", "lu", "luan", "lue", "lun", "luo", "lv", "lve",
    "ma", "mai", "man", "mang", "mao", "me", "mei", "men", "meng", "mi", "mian", "miao", "mie", "min", "ming", "miu", "mo", "mou", "mu",
    "na", "nai", "nan", "nang", "nao", "ne", "nei", "nen", "neng", "ni", "nian", "niang", "niao", "nie", "nin", "ning", "niu", "nong", "nou", "nu", "nuan", "nue", "nun", "nuo", "nv", "nve",
    "o", "ou",
    "pa", "pai", "pan", "pang", "pao", "pei", "pen", "peng", "pi", "pian", "piao", "pie", "pin", "ping", "po", "pou", "pu",
    "qi", "qia", "qian", "qiang", "qiao", "qie", "qin", "qing", "qiong", "qiu", "qu", "quan", "que", "qun",
    "ran", "rang", "rao", "re", "ren", "reng", "ri", "rong", "rou", "ru", "rua", "ruan", "rui", "run", "ruo",
    "sa", "sai", "san", "sang", "sao", "se", "sen", "seng", "sha", "shai", "shan", "shang", "shao", "she", "shei", "shen", "sheng", "shi", "shou", "shu", "shua", "shuai", "shuan", "shuang", "shui", "shun", "shuo", "si", "song", "sou", "su", "suan", "sui", "sun", "suo",
    "ta", "tai", "tan", "tang", "tao", "te", "tei", "teng", "ti", "tian", "tiao", "tie", "ting", "tong", "tou", "tu", "tuan", "tui", "tun", "tuo",
    "wa", "wai", "wan", "wang", "wei", "wen", "weng", "wo", "wu",
    "xi", "xia", "xian", "xiang", "xiao", "xie", "xin", "xing", "xiong", "xiu", "xu", "xuan", "xue", "xun",
    "ya", "yan", "yang", "yao", "ye", "yi", "yin", "ying", "yo", "yong", "you", "yu", "yuan", "yue", "yun",
    "za", "zai", "zan", "zang", "zao", "ze", "zei", "zen", "zeng", "zha", "zhai", "zhan", "zhang", "zhao", "zhe", "zhei", "zhen", "zheng", "zhi", "zhong", "zhou", "zhu", "zhua", "zhuai", "zhuan", "zhuang", "zhui", "zhun", "zhuo", "zi", "zong", "zou", "zu", "zuan", "zui", "zun", "zuo",
];

pub const INITIALS: &[&str] = &[
    "b", "p", "m", "f", "d", "t", "n", "l", "g", "k", "h", "j", "q", "x",
    "zh", "ch", "sh", "r", "z", "c", "s", "y", "w",
];

fn syllable_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| VALID_SYLLABLES.iter().copied().collect())
}

fn prefix_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        let mut set = HashSet::new();
        for &syl in VALID_SYLLABLES {
            for end in 1..=syl.len() {
                set.insert(&syl[..end]);
            }
        }
        set
    })
}

pub fn is_valid_syllable(s: &str) -> bool {
    syllable_set().contains(s)
}

pub fn is_valid_syllable_prefix(s: &str) -> bool {
    prefix_set().contains(s)
}

pub fn is_initial(s: &str) -> bool {
    INITIALS.contains(&s)
}

/// Extract the phonetic initial of a full pinyin syllable (used for abbreviated indexing).
/// E.g., `"shuang" -> "sh"`, `"wo" -> "w"`, `"an" -> "a"`.
pub fn syllable_initial(syl: &str) -> &str {
    if syl.starts_with("zh") || syl.starts_with("ch") || syl.starts_with("sh") {
        &syl[..2]
    } else if !syl.is_empty() {
        &syl[..1]
    } else {
        ""
    }
}

/// Single-letter abbreviation key for ultra-compact initial queries (`"shuang" -> 's'`, `"wo" -> 'w'`).
pub fn syllable_first_char(syl: &str) -> Option<char> {
    syl.chars().next()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FuzzyConfig {
    pub z_zh: bool,
    pub c_ch: bool,
    pub s_sh: bool,
    pub n_l: bool,
    pub f_h: bool,
    pub r_l: bool,
    pub an_ang: bool,
    pub en_eng: bool,
    pub in_ing: bool,
}

impl FuzzyConfig {
    pub fn any_enabled(&self) -> bool {
        self.z_zh
            || self.c_ch
            || self.s_sh
            || self.n_l
            || self.f_h
            || self.r_l
            || self.an_ang
            || self.en_eng
            || self.in_ing
    }

    /// Expand a syllable into its canonical form plus enabled fuzzy equivalents,
    /// composing initial AND final rules (e.g. `zang` -> `zhang`, `zan`, `zhan`).
    pub fn expand(&self, syl: &str) -> Vec<(String, f32)> {
        let mut out = vec![(syl.to_string(), 0.0f32)];
        if !self.any_enabled() {
            return out;
        }

        // 1) Collect initial-transformed variants (0 or 1 initial swap).
        let mut init_variants: Vec<(String, f32)> = vec![(syl.to_string(), 0.0)];
        let mut push_init = |s: String| {
            if !init_variants.iter().any(|(x, _)| x == &s) {
                init_variants.push((s, -1.2));
            }
        };
        if self.z_zh {
            if let Some(rest) = syl.strip_prefix("zh") {
                push_init(format!("z{rest}"));
            } else if let Some(rest) = syl.strip_prefix('z') {
                push_init(format!("zh{rest}"));
            }
        }
        if self.c_ch {
            if let Some(rest) = syl.strip_prefix("ch") {
                push_init(format!("c{rest}"));
            } else if let Some(rest) = syl.strip_prefix('c') {
                push_init(format!("ch{rest}"));
            }
        }
        if self.s_sh {
            if let Some(rest) = syl.strip_prefix("sh") {
                push_init(format!("s{rest}"));
            } else if let Some(rest) = syl.strip_prefix('s') {
                push_init(format!("sh{rest}"));
            }
        }
        if self.n_l {
            if let Some(rest) = syl.strip_prefix('n') {
                push_init(format!("l{rest}"));
            } else if let Some(rest) = syl.strip_prefix('l') {
                push_init(format!("n{rest}"));
            }
        }
        if self.f_h {
            if let Some(rest) = syl.strip_prefix('f') {
                push_init(format!("h{rest}"));
            } else if let Some(rest) = syl.strip_prefix('h') {
                push_init(format!("f{rest}"));
            }
        }
        if self.r_l {
            if let Some(rest) = syl.strip_prefix('r') {
                push_init(format!("l{rest}"));
            } else if let Some(rest) = syl.strip_prefix('l') {
                push_init(format!("r{rest}"));
            }
        }

        // 2) Compose final rules on top of every initial variant.
        let mut all_variants: Vec<(String, f32)> = Vec::with_capacity(init_variants.len() * 2);
        for (base, base_cost) in init_variants {
            all_variants.push((base.clone(), base_cost));
            let composed_cost = if base_cost < 0.0 { -2.0 } else { -1.2 };
            if self.an_ang {
                if let Some(stem) = base.strip_suffix("ang") {
                    all_variants.push((format!("{stem}an"), composed_cost));
                } else if let Some(stem) = base.strip_suffix("an") {
                    all_variants.push((format!("{stem}ang"), composed_cost));
                }
            }
            if self.en_eng {
                if let Some(stem) = base.strip_suffix("eng") {
                    all_variants.push((format!("{stem}en"), composed_cost));
                } else if let Some(stem) = base.strip_suffix("en") {
                    all_variants.push((format!("{stem}eng"), composed_cost));
                }
            }
            if self.in_ing {
                if let Some(stem) = base.strip_suffix("ing") {
                    all_variants.push((format!("{stem}in"), composed_cost));
                } else if let Some(stem) = base.strip_suffix("in") {
                    all_variants.push((format!("{stem}ing"), composed_cost));
                }
            }
        }

        for (c, cost) in all_variants {
            if c != syl && is_valid_syllable(&c) && !out.iter().any(|(s, _)| s == &c) {
                out.push((c, cost));
            }
        }
        out
    }
}

/// Normalize `lüe`/`nüe` spellings (`lve` <-> `lue`, `nve` <-> `nue`) so both forms match.
pub fn alternate_v_syllable(syl: &str) -> Option<&'static str> {
    match syl {
        "lue" => Some("lve"),
        "lve" => Some("lue"),
        "nue" => Some("nve"),
        "nve" => Some("nue"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SyllableKind {
    Exact,
    TailPrefix,
    InitialAbbrev,
    TypoCorrection,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SyllableEdge {
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub kind: SyllableKind,
    /// Log-probability penalty (0.0 for exact full syllable, negative for abbrev/partial).
    pub cost: f32,
}

/// Standard QWERTY physical key neighbors for spatial typo correction (`wimen` -> `women`).
fn qwerty_neighbors(b: u8) -> &'static [u8] {
    match b {
        b'q' => b"wa",
        b'w' => b"qesa",
        b'e' => b"wsdr",
        b'r' => b"edft",
        b't' => b"rfgy",
        b'y' => b"tghu",
        b'u' => b"yhji",
        b'i' => b"ujko",
        b'o' => b"iklp",
        b'p' => b"ol",
        b'a' => b"qwsz",
        b's' => b"awedxz",
        b'd' => b"serfcx",
        b'f' => b"drtgvc",
        b'g' => b"ftyhbv",
        b'h' => b"gyujnb",
        b'j' => b"huikmn",
        b'k' => b"jiolm",
        b'l' => b"kop",
        b'z' => b"asx",
        b'x' => b"zsdc",
        b'c' => b"xdfv",
        b'v' => b"cfgb",
        b'b' => b"vghn",
        b'n' => b"bhjm",
        b'm' => b"njk",
        _ => b"",
    }
}

/// Build a DAG of valid Pinyin syllable edges over a lowercase ASCII buffer.
/// Supports apostrophe separators (`xi'an`), full syllables, tail prefixes while typing,
/// initial abbreviations (`sm` -> `s` + `m`), AND spatial/transposition typo correction
/// (`womne` -> `wo'men`, `shenem` -> `shen'me`, `jinitan` -> `jin'tian`).
pub fn build_syllable_dag(input: &str) -> Vec<Vec<SyllableEdge>> {
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut adj: Vec<Vec<SyllableEdge>> = vec![Vec::new(); n + 1];

    for i in 0..n {
        if bytes[i] == b'\'' {
            continue;
        }
        if !bytes[i].is_ascii_lowercase() {
            continue;
        }

        let max_len = (n - i).min(7);
        let mut found_exact = false;

        for len in (1..=max_len).rev() {
            let slice = &input[i..i + len];
            if !slice.bytes().all(|b| b.is_ascii_lowercase()) {
                continue;
            }
            // Consume any trailing apostrophes (`xi'an`, `xi''an`) in one hop.
            let mut end = i + len;
            while end < n && bytes[end] == b'\'' {
                end += 1;
            }

            if len <= 6 && is_valid_syllable(slice) {
                found_exact = true;
                // Penalize splitting a valid syllable via an un-apostrophized bare 1-letter vowel
                // (`bao` -> `ba` + `o` = `吧哦`, `duo` -> `du` + `o` = `都哦`, `hua` -> `hu` + `a` = `胡啊`).
                // Explicit apostrophe (`ba'o`) still pays 0.0!
                let bare_vowel_split = len == 1
                    && i > 0
                    && bytes[i - 1] != b'\''
                    && matches!(slice, "a" | "e" | "o")
                    && (i.saturating_sub(5)..i).any(|s| {
                        let span = &input[s..=i];
                        span.bytes().all(|b| b.is_ascii_lowercase()) && is_valid_syllable(span)
                    });
                adj[i].push(SyllableEdge {
                    start: i,
                    end,
                    text: slice.to_string(),
                    kind: SyllableKind::Exact,
                    cost: if bare_vowel_split { -2.8 } else { 0.0 },
                });
                // Omitted medial `i`/`u` recovery on short multi-syllable words (e.g. `jintan` ->
                // `jin'tian` (`今天`), `huan` from `han`), strictly guarded to `n <= 8` and before
                // `a`/`e`/`o` so long clean sentences (`zaitijian...` -> never `tuijian`) have zero
                // false-positive typo triggers!
                if (5..=8).contains(&n) && len >= 2 && len <= 4 {
                    let sbytes = slice.as_bytes();
                    let split_at = if slice.starts_with("zh") || slice.starts_with("ch") || slice.starts_with("sh") {
                        2
                    } else if is_initial(&slice[..1]) {
                        1
                    } else {
                        0
                    };
                    if split_at > 0
                        && split_at < len
                        && matches!(sbytes[split_at], b'a' | b'e' | b'o')
                    {
                        for &med in &[b'i', b'u'] {
                            let mut ins = [0u8; 6];
                            ins[..split_at].copy_from_slice(&sbytes[..split_at]);
                            ins[split_at] = med;
                            ins[split_at + 1..len + 1].copy_from_slice(&sbytes[split_at..len]);
                            if let Ok(cand) = std::str::from_utf8(&ins[..len + 1]) {
                                if is_valid_syllable(cand)
                                    && !adj[i].iter().any(|e| e.end == end && e.text == cand)
                                {
                                    adj[i].push(SyllableEdge {
                                        start: i,
                                        end,
                                        text: cand.to_string(),
                                        kind: SyllableKind::TypoCorrection,
                                        cost: -3.55,
                                    });
                                }
                            }
                        }
                    }
                }
            } else if len <= 6 && i + len == n && is_valid_syllable_prefix(slice) {
                let cost = if len == 1 { -1.6 } else { -0.8 };
                adj[i].push(SyllableEdge {
                    start: i,
                    end,
                    text: slice.to_string(),
                    kind: SyllableKind::TailPrefix,
                    cost,
                });
            } else if len >= 2 {
                let mut added_typo = 0usize;
                let mut buf = [0u8; 7];
                buf[..len].copy_from_slice(slice.as_bytes());

                // 0) Double-tap / repeated-letter deduplication (`woo`->`wo`, `haoo`->`hao`, `yyi`->`yi`):
                // Mandarin Pinyin never has identical consecutive letters inside a single syllable!
                if len >= 2 {
                    for k in 0..(len - 1) {
                        if buf[k] == buf[k + 1] {
                            let mut dedup = [0u8; 6];
                            dedup[..k].copy_from_slice(&buf[..k]);
                            dedup[k..len - 1].copy_from_slice(&buf[k + 1..len]);
                            if let Ok(cand) = std::str::from_utf8(&dedup[..len - 1]) {
                                if is_valid_syllable(cand)
                                    && !adj[i].iter().any(|e| e.end == end && e.text == cand)
                                {
                                    adj[i].push(SyllableEdge {
                                        start: i,
                                        end,
                                        text: cand.to_string(),
                                        kind: SyllableKind::TypoCorrection,
                                        cost: -2.25,
                                    });
                                    added_typo += 1;
                                }
                            }
                            break;
                        }
                    }
                }

                // 1) Adjacent-letter transposition typo correction (`mne`->`men`, `em`->`me`, `tina`->`tian`, `itan`->`tian`)
                // Guard against hijacking standalone 2-letter zero-initial jianpin (`am`->`按摩`, `el`->`饿了`, `em`->`噩梦`):
                // only run 2-letter transposition when embedded inside a longer word (`n >= 4 && i > 0`).
                let allow_transpose = (len >= 3 && len <= 6) || (len == 2 && n >= 4 && i > 0);
                if allow_transpose {
                    for k in 0..(len - 1) {
                        if buf[k] == buf[k + 1] {
                            continue;
                        }
                        buf.swap(k, k + 1);
                        if let Ok(cand) = std::str::from_utf8(&buf[..len]) {
                            if is_valid_syllable(cand)
                                && !adj[i].iter().any(|e| e.end == end && e.text == cand)
                            {
                                adj[i].push(SyllableEdge {
                                    start: i,
                                    end,
                                    text: cand.to_string(),
                                    kind: SyllableKind::TypoCorrection,
                                    cost: -2.45,
                                });
                                added_typo += 1;
                                if added_typo >= 2 {
                                    break;
                                }
                            }
                        }
                        buf.swap(k, k + 1);
                    }
                }

                // 1b) Missing-vowel omission recovery on invalid consonant clusters (`shn`->`shen` in `shnme`):
                // Guard `len >= 3` so 2-letter jianpin (`wm`, `sm`, `nh`, `zn`) is never hijacked.
                if added_typo == 0 && len >= 3 && len <= 5 {
                    let mut om_added = 0usize;
                    for pos in 1..=len {
                        for &v in b"aeiou" {
                            let mut ins = [0u8; 6];
                            ins[..pos].copy_from_slice(&buf[..pos]);
                            ins[pos] = v;
                            ins[pos + 1..len + 1].copy_from_slice(&buf[pos..len]);
                            if let Ok(cand) = std::str::from_utf8(&ins[..len + 1]) {
                                if is_valid_syllable(cand)
                                    && !adj[i].iter().any(|e| e.end == end && e.text == cand)
                                {
                                    adj[i].push(SyllableEdge {
                                        start: i,
                                        end,
                                        text: cand.to_string(),
                                        kind: SyllableKind::TypoCorrection,
                                        cost: -2.65,
                                    });
                                    added_typo += 1;
                                    om_added += 1;
                                    if om_added >= 2 {
                                        break;
                                    }
                                }
                            }
                        }
                        if om_added >= 2 {
                            break;
                        }
                    }
                }

                // 2) Spatial QWERTY 1-key neighbor typo correction (`wimen`->`women`, `nihso`->`nihao`)
                // Only run on spans containing a true vowel (`a/e/i/o/u`, NOT `y`!) so consonant
                // jianpin like `yj`/`yd`/`ys`/`yw`/`ls` are NEVER hijacked by bogus 1-syllable typos!
                let has_vowel = buf[..len]
                    .iter()
                    .any(|b| matches!(b, b'a' | b'e' | b'i' | b'o' | b'u'));
                if added_typo == 0 && has_vowel && len >= 2 && len <= 5 {
                    for k in 0..len {
                        let orig = buf[k];
                        let mut per_pos = 0usize;
                        for &nb in qwerty_neighbors(orig) {
                            buf[k] = nb;
                            if let Ok(cand) = std::str::from_utf8(&buf[..len]) {
                                if is_valid_syllable(cand)
                                    && !adj[i].iter().any(|e| e.end == end && e.text == cand)
                                {
                                    adj[i].push(SyllableEdge {
                                        start: i,
                                        end,
                                        text: cand.to_string(),
                                        kind: SyllableKind::TypoCorrection,
                                        cost: -3.25,
                                    });
                                    per_pos += 1;
                                    if per_pos >= 3 {
                                        break;
                                    }
                                }
                            }
                        }
                        buf[k] = orig;
                    }
                }
            }
        }

        // Allow 2-char initials (`zh`, `ch`, `sh`) and 1-char initials (`b`..`w`) as abbreviations.
        if i + 2 <= n {
            let two = &input[i..i + 2];
            if matches!(two, "zh" | "ch" | "sh") {
                let end = if i + 2 < n && bytes[i + 2] == b'\'' {
                    i + 3
                } else {
                    i + 2
                };
                adj[i].push(SyllableEdge {
                    start: i,
                    end,
                    text: two.to_string(),
                    kind: SyllableKind::InitialAbbrev,
                    cost: -2.2,
                });
            }
        }
        let one = &input[i..i + 1];
        if is_initial(one) || matches!(one, "a" | "e" | "o") {
            let end = if i + 1 < n && bytes[i + 1] == b'\'' {
                i + 2
            } else {
                i + 1
            };
            // Slightly steeper penalty if an exact multi-char syllable already started here
            // (or for zero-initial vowel letters `a`/`e`/`o` which also exist as full syllables).
            let cost = if found_exact { -2.8 } else { -2.0 };
            adj[i].push(SyllableEdge {
                start: i,
                end,
                text: one.to_string(),
                kind: SyllableKind::InitialAbbrev,
                cost,
            });
        }
    }

    adj
}

/// Fast forward-max-match Pinyin segmentation for displaying clean preedit (`women -> wo'men`).
pub fn format_preedit(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if looks_strongly_english_or_code(raw) {
        return raw.to_string();
    }
    let lower = raw.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let n = bytes.len();
    let mut parts = Vec::new();
    let mut i = 0;

    while i < n {
        if bytes[i] == b'\'' {
            i += 1;
            continue;
        }
        if !bytes[i].is_ascii_lowercase() {
            let start = i;
            while i < n && !bytes[i].is_ascii_lowercase() {
                i += 1;
            }
            parts.push(raw[start..i].to_string());
            continue;
        }

        let mut matched = None;
        let max_len = (n - i).min(6);
        for len in (1..=max_len).rev() {
            let slice = &lower[i..i + len];
            if !slice.bytes().all(|b| b.is_ascii_lowercase()) {
                continue;
            }
            if is_valid_syllable(slice) {
                // Only avoid a greedy syllable split when the remainder cannot start cleanly
                // (e.g., `jinian` -> `ji'nian` instead of `jin` + invalid `ian`).
                if len >= 2
                    && i + len < n
                    && bytes[i + len].is_ascii_lowercase()
                    && !is_clean_pinyin_sequence(&lower[i + len..])
                    && is_valid_syllable(&lower[i..i + len - 1])
                    && is_clean_pinyin_sequence(&lower[i + len - 1..])
                {
                    continue;
                }
                matched = Some(len);
                break;
            }
        }

        if let Some(len) = matched {
            parts.push(raw[i..i + len].to_string());
            i += len;
        } else {
            // Tail prefix or non-pinyin letter
            let rem = &lower[i..];
            if is_valid_syllable_prefix(rem) {
                parts.push(raw[i..].to_string());
                break;
            }
            parts.push(raw[i..i + 1].to_string());
            i += 1;
        }
    }

    parts.join("'")
}

/// Returns `true` if a raw input span clearly represents English or code rather than Pinyin.
pub fn looks_strongly_english_or_code(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    // Any uppercase letter or code punctuation signals English/identifier immediately.
    if raw.bytes().any(|b| {
        b.is_ascii_uppercase() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'#')
    }) {
        return true;
    }
    let lower = raw.to_ascii_lowercase();

    // If the entire lowercase string cleanly segments into full Mandarin Pinyin syllables,
    // it is not an impossible-pinyin cluster (English words that happen to collide with
    // pinyin are still scored cleanly in the joint bilingual lattice).
    if is_clean_pinyin_sequence(&lower) {
        return false;
    }

    // Pure lowercase consonant-only strings (`mmqm` -> 莫名其妙, `ssqs` -> 实事求是, `ttxs` -> 天天向上)
    // contain no vowels and are Chinese jianpin abbreviations, NOT English words/code!
    let has_vowel = lower.bytes().any(|b| matches!(b, b'a' | b'e' | b'i' | b'o' | b'u'));
    if !has_vowel
        && lower.len() >= 2
        && lower.bytes().all(|b| b.is_ascii_lowercase() && b != b'v')
    {
        return false;
    }

    // `v` is only legal in pinyin after `l` or `n` (`lv`, `nv`, `lve`, `nve`).
    for (idx, b) in lower.bytes().enumerate() {
        if b == b'v' {
            let prev = idx.checked_sub(1).and_then(|p| lower.as_bytes().get(p)).copied();
            if !matches!(prev, Some(b'l' | b'n')) {
                return true;
            }
        }
    }

    const STRICT_NON_PINYIN: &[&str] = &[
        "th", "str", "spr", "scr", "ck", "ght", "ph", "wh", "wr", "ll", "ss", "tt", "pp", "ff",
        "mm", "dd", "bb", "cc", "rr", "zz", "ee", "oo", "ea", "oa", "io", "ae", "oe", "eu", "au",
        "ive", "tion", "ment", "ness", "able", "ight", "ould", "bug", "fix", "git", "var", "let",
        "pub",
    ];

    if lower.len() >= 3 {
        for &pat in STRICT_NON_PINYIN {
            if lower.contains(pat) {
                if pat == "io"
                    && (lower.contains("jiong")
                        || lower.contains("qiong")
                        || lower.contains("xiong")
                        || lower.contains("aiou")
                        || lower.contains("eiou")
                        || lower.contains("iou"))
                {
                    continue;
                }
                return true;
            }
        }
    }
    false
}

/// Returns whether a string consists purely of valid full pinyin syllables (no abbrevs needed).
pub fn is_clean_pinyin_sequence(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    let n = lower.len();
    if n == 0 {
        return false;
    }
    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for i in 0..n {
        if !dp[i] {
            continue;
        }
        if lower.as_bytes()[i] == b'\'' {
            dp[i + 1] = true;
            continue;
        }
        for len in 1..=(n - i).min(6) {
            if is_valid_syllable(&lower[i..i + len]) {
                dp[i + len] = true;
            }
        }
    }
    dp[n]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_mandarin_syllables() {
        assert!(is_valid_syllable("shuang"));
        assert!(is_valid_syllable("lv"));
        assert!(is_valid_syllable("ni"));
        assert!(!is_valid_syllable("the"));
        assert!(!is_valid_syllable("bug"));
        assert!(!is_valid_syllable("fix"));
    }

    #[test]
    fn builds_dag_with_exact_and_abbrev() {
        let dag = build_syllable_dag("women");
        assert!(dag[0].iter().any(|e| e.text == "wo" && e.kind == SyllableKind::Exact));
        assert!(dag[2].iter().any(|e| e.text == "men" && e.kind == SyllableKind::Exact));

        let abbrev = build_syllable_dag("sm");
        assert!(abbrev[0].iter().any(|e| e.text == "s" && e.kind == SyllableKind::InitialAbbrev));
        assert!(abbrev[1].iter().any(|e| e.text == "m" && e.kind == SyllableKind::InitialAbbrev));
    }

    #[test]
    fn detects_english_and_code_clusters() {
        assert!(looks_strongly_english_or_code("CamelCase"));
        assert!(looks_strongly_english_or_code("foo_bar"));
        assert!(looks_strongly_english_or_code("struct"));
        assert!(looks_strongly_english_or_code("commit"));
        assert!(looks_strongly_english_or_code("version"));
        assert!(!looks_strongly_english_or_code("womenmingtian"));
        assert!(!looks_strongly_english_or_code("lvse"));
        assert!(!looks_strongly_english_or_code("mingtian"));
    }

    #[test]
    fn formats_preedit_cleanly() {
        assert_eq!(format_preedit("womenmingtian"), "wo'men'ming'tian");
        assert_eq!(format_preedit("fangan"), "fang'an");
        assert_eq!(format_preedit("HelloWorld"), "HelloWorld");
    }
}

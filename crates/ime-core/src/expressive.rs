//! Zero-dependency expressive input helpers:
//! - Dynamic local date / time / weekday expansions (`rq`, `sj`, `xq`, `riqi`, `shijian`, `xingqi`)
//! - `v`-mode special input: Chinese numerals (`v123` -> `一百二十三` / `壹佰贰拾叁` / `一二三`),
//!   circled numbers, math/arrows/Greek/units/symbol pickers (`v`, `vs`, `va`, `vg`, `vu`, `ve`)
//! - Curated inline Chinese-pinyin emoji candidates (`kaixin` -> `😊`, `dianzan` -> `👍`, etc.)

#[derive(Debug, Clone)]
pub struct ExpressiveItem {
    pub text: String,
    pub hint: String,
    /// When `true`, item may take top rank (e.g., `v123`, `v` mode).
    /// When `false`, item is inserted as a secondary candidate so it never steals `#1`
    /// from normal Chinese words (e.g., `kaixin` -> `开心` #1, `😊` #2).
    pub primary: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct LocalDateTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub weekday: u16, // 0 = Sunday .. 6 = Saturday
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

/// Read the system's local wall-clock time using native Win32 `GetLocalTime` (zero crates!).
pub fn now_local() -> LocalDateTime {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct SystemTimeWin {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
        }
        let mut st = SystemTimeWin::default();
        unsafe {
            GetLocalTime(&mut st);
        }
        LocalDateTime {
            year: st.year,
            month: st.month,
            day: st.day,
            weekday: st.day_of_week % 7,
            hour: st.hour,
            minute: st.minute,
            second: st.second,
        }
    }
    #[cfg(not(windows))]
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let days = (secs / 86400) as i64;
        let sod = (secs % 86400) as u32;
        let (year, month, day) = civil_from_days(days);
        // 1970-01-01 was Thursday (4)
        let weekday = ((days + 4).rem_euclid(7)) as u16;
        LocalDateTime {
            year: year as u16,
            month: month as u16,
            day: day as u16,
            weekday,
            hour: (sod / 3600) as u16,
            minute: ((sod % 3600) / 60) as u16,
            second: (sod % 60) as u16,
        }
    }
}

#[cfg(not(windows))]
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

/// Returns `true` when `raw` is an active `v`-mode prefix that should accept digits and `.`
/// directly into the composition buffer (instead of committing candidate #1..#9).
pub fn is_v_mode_prefix(raw: &str) -> bool {
    let b = raw.as_bytes();
    if b.is_empty() || !matches!(b[0], b'v' | b'V') {
        return false;
    }
    // Pure `v` OR `v` followed by digits/decimal points (e.g. `v123`, `v3.14`).
    // Normal English words like `video` / `version` return `false` so digits still select candidates!
    b.len() == 1 || b[1..].iter().all(|c| c.is_ascii_digit() || *c == b'.')
}

/// Lookup `v`-mode special candidates (numerals, financial uppercase, symbols, math, Greek, arrows, emoji).
pub fn lookup_v_mode(lower: &str) -> Vec<ExpressiveItem> {
    if !lower.starts_with('v') {
        return Vec::new();
    }
    let rest = &lower[1..];
    if rest.is_empty() {
        return [
            ("→", "符号"),
            ("←", "符号"),
            ("↑", "符号"),
            ("↓", "符号"),
            ("✓", "符号"),
            ("✗", "符号"),
            ("★", "符号"),
            ("☆", "符号"),
            ("•", "符号"),
            ("℃", "符号"),
            ("±", "数学"),
            ("×", "数学"),
            ("÷", "数学"),
            ("≠", "数学"),
            ("≤", "数学"),
            ("≥", "数学"),
            ("≈", "数学"),
            ("∞", "数学"),
            ("©", "符号"),
            ("™", "符号"),
            ("€", "符号"),
            ("£", "符号"),
            ("¥", "符号"),
        ]
        .into_iter()
        .map(|(t, h)| ExpressiveItem {
            text: t.to_string(),
            hint: h.to_string(),
            primary: true,
        })
        .collect();
    }

    // Category pickers (`vs`/`vmath`, `va`/`varrow`, `vg`/`vgreek`, `vu`/`vunit`, `ve`/`vemoji`)
    let cat: Option<(&'static [&'static str], &'static str)> = match rest {
        "s" | "math" => Some((
            &[
                "±", "×", "÷", "≠", "≤", "≥", "≈", "≡", "∞", "√", "∑", "∏", "∫", "∂", "∆", "∇",
                "∈", "∉", "⊂", "∪", "∩", "∀", "∃", "∴", "∵", "°", "′", "″", "‰",
            ],
            "数学",
        )),
        "a" | "arrow" => Some((
            &[
                "→", "←", "↑", "↓", "↔", "↕", "⇒", "⇐", "⇔", "↗", "↘", "↙", "↖", "➜", "➤", "↩",
            ],
            "箭头",
        )),
        "g" | "greek" => Some((
            &[
                "α", "β", "γ", "δ", "ε", "ζ", "η", "θ", "λ", "μ", "ν", "ξ", "π", "ρ", "σ", "τ",
                "φ", "χ", "ψ", "ω", "Δ", "Θ", "Λ", "Π", "Σ", "Φ", "Ψ", "Ω",
            ],
            "希腊",
        )),
        "u" | "unit" => Some((
            &[
                "℃", "℉", "㎡", "㎥", "‰", "‱", "㎜", "㎝", "㎞", "㎏", "㎎", "㎖", "Ω", "μm", "°",
            ],
            "单位",
        )),
        "e" | "emoji" => Some((
            &[
                "😊", "😂", "❤️", "👍", "🔥", "🎉", "✨", "🙏", "😭", "🤔", "😎", "🚀", "💻",
                "☕", "✅", "❌", "⚠️", "⭐", "🌙", "💪",
            ],
            "表情",
        )),
        _ => None,
    };
    if let Some((syms, tag)) = cat {
        return syms
            .iter()
            .map(|&s| ExpressiveItem {
                text: s.to_string(),
                hint: tag.to_string(),
                primary: true,
            })
            .collect();
    }

    // Numeric conversion: `v123`, `v2027`, `v3.14`
    if rest.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && rest.bytes().any(|b| b.is_ascii_digit())
        && rest.bytes().filter(|&b| b == b'.').count() <= 1
    {
        return format_v_number(rest);
    }

    Vec::new()
}

fn format_v_number(num_str: &str) -> Vec<ExpressiveItem> {
    let mut out = Vec::new();
    let (int_part, frac_part) = match num_str.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (num_str, None),
    };

    if let Ok(val) = int_part.parse::<u64>() {
        let mut lower_zh = int_to_chinese(val, false);
        let mut upper_zh = int_to_chinese(val, true);
        if let Some(frac) = frac_part {
            if !frac.is_empty() {
                lower_zh.push('点');
                lower_zh.push_str(&digits_to_chinese(frac, false));
                upper_zh.push('点');
                upper_zh.push_str(&digits_to_chinese(frac, true));
            }
        }
        out.push(ExpressiveItem {
            text: lower_zh,
            hint: "数字".to_string(),
            primary: true,
        });
        out.push(ExpressiveItem {
            text: upper_zh,
            hint: "大写".to_string(),
            primary: true,
        });

        // Circled number ①..⑳ for 1..=20
        if frac_part.is_none() && (1..=20).contains(&val) {
            if let Some(c) = char::from_u32(0x2460 + (val as u32 - 1)) {
                out.push(ExpressiveItem {
                    text: c.to_string(),
                    hint: "序号".to_string(),
                    primary: true,
                });
            }
        }
    }

    // Digit-by-digit reading (useful for years like `v2027` -> `二〇二七`)
    if frac_part.is_none() && int_part.len() >= 2 && int_part.len() <= 12 {
        let year_style = digits_to_year_chinese(int_part);
        if !out.iter().any(|x| x.text == year_style) {
            out.push(ExpressiveItem {
                text: year_style,
                hint: "逐位".to_string(),
                primary: true,
            });
        }
    }

    out
}

fn digits_to_chinese(s: &str, financial: bool) -> String {
    const LOW: [char; 10] = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    const HI: [char; 10] = ['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖'];
    let tbl = if financial { &HI } else { &LOW };
    s.bytes()
        .filter_map(|b| b.is_ascii_digit().then(|| tbl[(b - b'0') as usize]))
        .collect()
}

fn digits_to_year_chinese(s: &str) -> String {
    const YEAR_DIGITS: [char; 10] = ['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    s.bytes()
        .filter_map(|b| b.is_ascii_digit().then(|| YEAR_DIGITS[(b - b'0') as usize]))
        .collect()
}

fn int_to_chinese(mut n: u64, financial: bool) -> String {
    const LOW_D: [char; 10] = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    const HI_D: [char; 10] = ['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖'];
    const LOW_U: [&str; 4] = ["", "十", "百", "千"];
    const HI_U: [&str; 4] = ["", "拾", "佰", "仟"];
    const BIG_U: [&str; 5] = ["", "万", "亿", "兆", "京"];

    if n == 0 {
        return "零".to_string();
    }
    let digits = if financial { &HI_D } else { &LOW_D };
    let units = if financial { &HI_U } else { &LOW_U };

    let mut groups = Vec::new();
    while n > 0 {
        groups.push((n % 10000) as u32);
        n /= 10000;
    }

    let mut result = String::new();
    let mut need_zero = false;
    for (g_idx, &g) in groups.iter().enumerate().rev() {
        if g == 0 {
            if !result.is_empty() {
                need_zero = true;
            }
            continue;
        }
        if need_zero || (!result.is_empty() && g < 1000) {
            result.push('零');
        }
        need_zero = false;

        let mut g_str = String::new();
        let mut g_zero = false;
        let parts = [g / 1000, (g / 100) % 10, (g / 10) % 10, g % 10];
        for (i, &d) in parts.iter().enumerate() {
            let unit_idx = 3 - i;
            if d == 0 {
                if !g_str.is_empty() {
                    g_zero = true;
                }
            } else {
                if g_zero {
                    g_str.push('零');
                    g_zero = false;
                }
                if !financial
                    && result.is_empty()
                    && g_str.is_empty()
                    && unit_idx == 1
                    && d == 1
                {
                    g_str.push_str(units[unit_idx]);
                } else {
                    g_str.push(digits[d as usize]);
                    g_str.push_str(units[unit_idx]);
                }
            }
        }
        result.push_str(&g_str);
        if g_idx < BIG_U.len() {
            result.push_str(BIG_U[g_idx]);
        }
    }
    result
}

/// Dynamic date / time / weekday expansions (secondary candidates so normal words stay `#1`).
pub fn lookup_datetime(lower: &str, now: LocalDateTime) -> Vec<ExpressiveItem> {
    const WEEKDAYS_FULL: [&str; 7] = [
        "星期日",
        "星期一",
        "星期二",
        "星期三",
        "星期四",
        "星期五",
        "星期六",
    ];
    const WEEKDAYS_SHORT: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];

    match lower {
        "rq" | "riqi" | "jintian" => vec![
            ExpressiveItem {
                text: format!("{}年{}月{}日", now.year, now.month, now.day),
                hint: "日期".to_string(),
                primary: false,
            },
            ExpressiveItem {
                text: format!("{:04}-{:02}-{:02}", now.year, now.month, now.day),
                hint: "日期".to_string(),
                primary: false,
            },
        ],
        "sj" | "shijian" => vec![
            ExpressiveItem {
                text: format!("{:02}:{:02}", now.hour, now.minute),
                hint: "时间".to_string(),
                primary: false,
            },
            ExpressiveItem {
                text: format!("{:02}:{:02}:{:02}", now.hour, now.minute, now.second),
                hint: "时间".to_string(),
                primary: false,
            },
        ],
        "xq" | "xingqi" | "zhouji" => vec![
            ExpressiveItem {
                text: WEEKDAYS_FULL[(now.weekday as usize) % 7].to_string(),
                hint: "星期".to_string(),
                primary: false,
            },
            ExpressiveItem {
                text: WEEKDAYS_SHORT[(now.weekday as usize) % 7].to_string(),
                hint: "星期".to_string(),
                primary: false,
            },
        ],
        _ => Vec::new(),
    }
}

/// Curated Chinese-pinyin -> emoji lookup (secondary candidates, never hijacks `#1`).
pub fn lookup_emoji(lower: &str) -> Vec<ExpressiveItem> {
    let emojis: &[&str] = match lower {
        "kaixin" | "gaoxing" | "weixiao" => &["😊", "😄"],
        "haha" | "hahaha" | "daxiao" | "xiaoku" => &["😂", "🤣"],
        "aixin" | "xinxin" | "xihuan" | "ai" => &["❤️", "🥰"],
        "zan" | "dianzan" | "bang" | "niubi" => &["👍", "👏"],
        "ok" | "haode" => &["👌", "✅"],
        "ku" | "liulei" | "nanguo" | "shangxin" => &["😭", "😢"],
        "shengqi" | "fennu" | "qisile" => &["😠", "😤"],
        "wuyu" | "han" | "ganga" => &["😅", "😑"],
        "sikao" | "xiangxiang" => &["🤔"],
        "kuai" | "shandian" => &["⚡"],
        "huo" | "huoyan" | "re" => &["🔥"],
        "xingxing" | "shanshan" => &["⭐", "✨"],
        "taiyang" | "qingtian" => &["☀️"],
        "yueliang" | "wanshang" | "wanan" => &["🌙"],
        "xiayu" | "yutian" => &["🌧️"],
        "xiaxue" | "xuetian" => &["❄️"],
        "kafei" => &["☕"],
        "naicha" => &["🧋"],
        "pijiu" | "hejiu" => &["🍺"],
        "dangao" | "shengri" => &["🎂"],
        "liwu" => &["🎁"],
        "qingzhu" | "gongxi" | "sahua" => &["🎉", "🥳"],
        "feiji" => &["✈️"],
        "huojian" => &["🚀"],
        "diannao" | "daima" => &["💻"],
        "shouji" => &["📱"],
        "yinle" | "gequ" => &["🎵"],
        "mao" | "xiaomao" | "maomi" => &["🐱"],
        "gou" | "xiaogou" | "gougou" => &["🐶"],
        "xiongmao" => &["🐼"],
        "jiayou" => &["💪"],
        "xiexie" | "ganxie" | "baituo" => &["🙏"],
        "zaijian" | "baibai" => &["👋"],
        "zhuyi" | "jinggao" => &["⚠️"],
        "duigou" | "wancheng" | "chenggong" => &["✅"],
        "chahao" | "cuowu" | "shibai" => &["❌"],
        "bug" => &["🐛"],
        "qian" | "facai" | "hongbao" => &["💰", "🧧"],
        "hua" | "meigui" | "xianhua" => &["🌹", "🌸"],
        "shuijiao" | "kunle" => &["😴"],
        "chifan" | "ganfan" => &["🍚", "🍜"],
        "baobao" | "yongbao" => &["🤗"],
        "qidao" => &["🙏"],
        "yinyue" => &["🎵"],
        "shijian" => &["⏰"],
        _ => &[],
    };

    emojis
        .iter()
        .map(|&e| ExpressiveItem {
            text: e.to_string(),
            hint: "表情".to_string(),
            primary: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v_mode_numerals_and_symbols() {
        assert!(is_v_mode_prefix("v"));
        assert!(is_v_mode_prefix("v123"));
        assert!(is_v_mode_prefix("v3.14"));
        assert!(!is_v_mode_prefix("video"));
        assert!(!is_v_mode_prefix("version"));

        let items = lookup_v_mode("v123");
        assert_eq!(items[0].text, "一百二十三");
        assert_eq!(items[1].text, "壹佰贰拾叁");

        let y = lookup_v_mode("v2027");
        assert!(y.iter().any(|i| i.text == "二千零二十七"));
        assert!(y.iter().any(|i| i.text == "二〇二七"));

        let c = lookup_v_mode("v5");
        assert!(c.iter().any(|i| i.text == "⑤"));

        let g = lookup_v_mode("vg");
        assert!(g.iter().any(|i| i.text == "π"));
    }

    #[test]
    fn datetime_and_emoji_helpers() {
        let dt = LocalDateTime {
            year: 2027,
            month: 1,
            day: 1,
            weekday: 5,
            hour: 21,
            minute: 6,
            second: 35,
        };
        let r = lookup_datetime("rq", dt);
        assert_eq!(r[0].text, "2027年1月1日");
        assert_eq!(r[1].text, "2027-01-01");
        assert_eq!(lookup_datetime("sj", dt)[0].text, "21:06");
        assert_eq!(lookup_datetime("xq", dt)[0].text, "星期五");

        let em = lookup_emoji("kaixin");
        assert_eq!(em[0].text, "😊");
        assert_eq!(em[0].hint, "表情");
        assert!(!em[0].primary);
    }
}

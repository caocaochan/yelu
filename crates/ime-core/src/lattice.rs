//! Joint Simplified Chinese + English Bilingual Lattice & K-Best Beam Decoder.
//!
//! Simultaneously evaluates Pinyin syllable paths (exact, fuzzy, tail-prefix, abbreviated)
//! and English word/identifier paths in one unified scoring graph—eliminating Shift-key
//! modal switching while supporting mixed sentences like `我刚 push 了一个 commit`.

use std::collections::HashSet;

use crate::expressive::{lookup_datetime, lookup_emoji, lookup_v_mode, now_local};
use crate::lm::LanguageModel;
use crate::memory::{AppContext, PersonalMemory};
use crate::pinyin::{
    alternate_v_syllable, build_syllable_dag, format_preedit, is_clean_pinyin_sequence,
    is_valid_syllable, looks_strongly_english_or_code, FuzzyConfig, SyllableKind,
};
use crate::script::{
    is_mixed_script_hybrid, is_simplified_only, is_traditional_only, matches_script_mode,
    to_traditional, ScriptMode,
};
use crate::trie::{EnglishTrie, PinyinLexicon};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenLang {
    Chinese,
    English,
    Mixed,
}

#[derive(Debug, Clone)]
pub struct DecodedCandidate {
    pub text: String,
    pub hint: String,
    pub tokens: Vec<String>,
    pub score: f32,
    pub lang: TokenLang,
    pub consumed_bytes: usize,
    pub is_prediction: bool,
}

#[derive(Debug, Clone)]
pub struct DecoderConfig {
    pub beam_width: usize,
    pub max_candidates: usize,
    pub smart_spacing: bool,
    pub script_mode: ScriptMode,
    pub fuzzy: FuzzyConfig,
    pub emoji_candidates: bool,
    pub expressive_helpers: bool,
}

impl Default for DecoderConfig {
    fn default() -> Self {
        Self {
            beam_width: 28,
            max_candidates: 100,
            smart_spacing: true,
            script_mode: ScriptMode::Simplified,
            fuzzy: FuzzyConfig::default(),
            emoji_candidates: true,
            expressive_helpers: true,
        }
    }
}

#[derive(Debug, Clone)]
struct LatticeEdge {
    end: usize,
    text: String,
    lang: TokenLang,
    base_score: f32,
    /// Non-LM score component (pinyin/typo/fuzzy/abbrev/English-prior/override cost)
    /// preserved at full weight during Stage-2 neural reranking.
    acoustic_cost: f32,
    is_exact_full: bool,
    is_abbrev_or_tail: bool,
    /// If this Chinese edge ends with an `InitialAbbrev` syllable, holds that syllable's
    /// byte start offset so beam search can penalize ripping a full Pinyin syllable in half
    /// right before a lowercase English edge (e.g. `xiexienill` -> `xie'xie'n` + `ill`).
    trailing_abbrev_start: Option<usize>,
}

#[derive(Debug, Clone)]
struct BeamState {
    score: f32,
    acoustic_personal: f32,
    stage1_lm: f32,
    tokens: Vec<String>,
    token_ends: Vec<usize>,
    langs: Vec<TokenLang>,
    all_exact_full: bool,
    used_abbrev_or_tail: bool,
    trailing_abbrev_start: Option<usize>,
}

/// Decode a raw ASCII input buffer into ranked Simplified Chinese, English, and Mixed candidates.
pub fn decode_bilingual_lattice<M: LanguageModel>(
    raw: &str,
    left_context: &[String],
    app: AppContext,
    zh_lex: &PinyinLexicon,
    en_trie: &EnglishTrie,
    lm: &M,
    memory: &PersonalMemory,
    first_letter_predictions: &[(String, f32)],
    cfg: &DecoderConfig,
) -> Vec<DecodedCandidate> {
    if raw.is_empty() {
        return Vec::new();
    }

    let n = raw.len();
    let lower = raw.to_ascii_lowercase();
    let has_upper_or_code_punct = raw.bytes().any(|b| {
        b.is_ascii_uppercase() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'#')
    });
    let is_known_en_word = en_trie.lookup_exact(&lower).is_some();
    let is_known_en_prefix = !en_trie.lookup_prefix(&lower, 1).is_empty();
    let is_known_en = is_known_en_word || memory.has_english_word(&lower);
    // Only treat the ENTIRE buffer as `strong_en` when it actually looks like a single English
    // word / code identifier — NOT a lowercase mixed ZH+EN or jianpin buffer (`woainbb`,
    // `badaimapushdaogithub`, `zhegeapiyoubug`) that happens to contain a double consonant or
    // embedded English word!
    let strong_en = has_upper_or_code_punct
        || (looks_strongly_english_or_code(raw) && (is_known_en || is_known_en_prefix));
    let clean_py = !strong_en && is_clean_pinyin_sequence(&lower);
    let is_single_exact_syllable =
        !strong_en && !lower.contains('\'') && is_valid_syllable(&lower);

    let mut edges: Vec<Vec<LatticeEdge>> = vec![Vec::new(); n + 1];

    // 1) Build Chinese Pinyin edges (1..=4 syllable spans) unless input is clearly code/uppercase.
    if !raw.bytes().any(|b| b.is_ascii_uppercase() || matches!(b, b'_' | b'/' | b':')) {
        let syl_dag = build_syllable_dag(&lower);
        add_chinese_word_edges(
            &syl_dag,
            n,
            is_single_exact_syllable,
            zh_lex,
            memory,
            &cfg.fuzzy,
            cfg.script_mode,
            &mut edges,
        );

        // Cross-syllable 1-swap recovery (`zhgee` -> `zhege` -> `这个`, `gognzuo` -> `gongzuo`):
        // Only runs when the whole lowercase buffer isn't already clean pinyin or a known English word!
        if !clean_py && !is_known_en_word && !has_upper_or_code_punct && (4..=12).contains(&n) {
            let mut buf = lower.as_bytes().to_vec();
            let mut tried: HashSet<String> = HashSet::new();
            for k in 0..(n - 1) {
                if buf[k] == buf[k + 1] || !buf[k].is_ascii_lowercase() || !buf[k + 1].is_ascii_lowercase() {
                    continue;
                }
                buf.swap(k, k + 1);
                if let Ok(swapped) = std::str::from_utf8(&buf) {
                    if is_clean_pinyin_sequence(swapped) && tried.insert(swapped.to_string()) {
                        let pre = format_preedit(swapped);
                        let syl_cnt = pre.split('\'').count();
                        for entry in zh_lex.lookup_exact(&pre).iter().take(6) {
                            let ok_script = match cfg.script_mode {
                                ScriptMode::Simplified => !entry.text.chars().any(is_traditional_only),
                                ScriptMode::Traditional | ScriptMode::Both => !is_mixed_script_hybrid(&entry.text),
                            };
                            if ok_script {
                                push_lattice_edge(
                                    &mut edges[0],
                                    n,
                                    entry.text.clone(),
                                    TokenLang::Chinese,
                                    entry.log_prob - 2.6 + multi_syl_bonus(syl_cnt),
                                    -2.6,
                                    false,
                                    false,
                                    None,
                                );
                            }
                        }
                    }
                }
                buf.swap(k, k + 1);
            }
        }
    }

    // 2) Build English word / prefix / passthrough edges at every valid ASCII span.
    add_english_edges(raw, &lower, strong_en, clean_py, app, en_trie, memory, &mut edges);

    // 3) K-Best Beam Search over the joint bilingual DAG.
    let mut beams: Vec<Vec<BeamState>> = vec![Vec::new(); n + 1];
    beams[0].push(BeamState {
        score: 0.0,
        acoustic_personal: 0.0,
        stage1_lm: 0.0,
        tokens: Vec::new(),
        token_ends: Vec::new(),
        langs: Vec::new(),
        all_exact_full: true,
        used_abbrev_or_tail: false,
        trailing_abbrev_start: None,
    });

    let switch_penalty = match app {
        AppContext::Code => -0.35,
        AppContext::Chat => -0.55,
        AppContext::Document | AppContext::General => -0.80,
    };

    for pos in 0..n {
        if beams[pos].is_empty() || edges[pos].is_empty() {
            continue;
        }
        let (left_beams, right_beams) = beams.split_at_mut(pos + 1);
        let current_beams = &left_beams[pos];
        for state in current_beams {
            for edge in &edges[pos] {
                if memory.is_banned(&edge.text) {
                    continue;
                }
                let prev2 = prev_token(left_context, &state.tokens, 2);
                let prev1 = prev_token(left_context, &state.tokens, 1);

                let lm_score = lm.score_next(prev2, prev1, &edge.text);
                let personal_score = memory.score_candidate(prev2, prev1, &edge.text, app);
                let lang_switch = match state.langs.last() {
                    Some(&prev_lang) if prev_lang != edge.lang => switch_penalty,
                    _ => 0.0,
                };
                // Penalize ripping an exact Pinyin syllable in half via `InitialAbbrev` right
                // before a lowercase English edge (e.g. `xiexienill` -> `xie'xie'n` + `ill`,
                // `tashill` -> `ta's` + `hill` / `ta'sh` + `ill`, `wodegg` -> `wo'd` + `egg`).
                let mut mid_syl_en_penalty = 0.0f32;
                if state.langs.last() == Some(&TokenLang::Chinese) && edge.lang == TokenLang::English {
                    if let Some(abbrev_start) = state.trailing_abbrev_start {
                        let edge_has_upper = edge.text.bytes().any(|b| b.is_ascii_uppercase());
                        if !edge_has_upper && abbrev_start < pos {
                            let max_k = (abbrev_start + 6).min(n);
                            if ((pos + 1)..=max_k)
                                .any(|k| is_valid_syllable(&lower[abbrev_start..k]))
                            {
                                mid_syl_en_penalty = -5.5;
                            }
                        }
                    }
                }

                let new_acoustic_personal = state.acoustic_personal
                    + edge.acoustic_cost
                    + personal_score
                    + lang_switch
                    + mid_syl_en_penalty;
                let new_stage1_lm =
                    state.stage1_lm + (edge.base_score - edge.acoustic_cost) + lm_score * 0.85;
                let new_score = new_acoustic_personal + new_stage1_lm;
                let mut tokens = state.tokens.clone();
                tokens.push(edge.text.clone());
                let mut token_ends = state.token_ends.clone();
                token_ends.push(edge.end);
                let mut langs = state.langs.clone();
                langs.push(edge.lang);

                right_beams[edge.end - (pos + 1)].push(BeamState {
                    score: new_score,
                    acoustic_personal: new_acoustic_personal,
                    stage1_lm: new_stage1_lm,
                    tokens,
                    token_ends,
                    langs,
                    all_exact_full: state.all_exact_full && edge.is_exact_full,
                    used_abbrev_or_tail: state.used_abbrev_or_tail || edge.is_abbrev_or_tail,
                    trailing_abbrev_start: edge.trailing_abbrev_start,
                });
            }
        }

        // Prune downstream beams lazily when we visit each node, or eagerly if large.
        for next_pos in (pos + 1)..=n {
            if beams[next_pos].len() > cfg.beam_width * 2 {
                prune_beams(&mut beams[next_pos], cfg.beam_width);
            }
        }
    }

    prune_beams(&mut beams[n], cfg.beam_width);

    let mut candidates: Vec<DecodedCandidate> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // Inject high-priority first-letter filtered predictions (when user typed 1–2 chars after commit).
    if raw.len() <= 2 && !first_letter_predictions.is_empty() {
        for (pred_text, pred_score) in first_letter_predictions.iter().take(2) {
            if !memory.is_banned(pred_text) && seen.insert(pred_text.clone()) {
                let lang = classify_text_lang(pred_text);
                candidates.push(DecodedCandidate {
                    text: pred_text.clone(),
                    hint: String::new(),
                    tokens: vec![pred_text.clone()],
                    score: *pred_score + 1.2,
                    lang,
                    consumed_bytes: n,
                    is_prediction: true,
                });
            }
        }
    }

    // When the entire input is clean full Pinyin and at least one exact full-syllable Chinese beam exists,
    // demote beams that hacked up valid syllables via `TailPrefix` / `InitialAbbrev` (e.g. `shangban` -> `上把你`).
    let has_exact_full_zh_beam = clean_py
        && beams[n]
            .iter()
            .any(|s| s.all_exact_full && s.langs.iter().any(|l| *l == TokenLang::Chinese));

    // Add full-span beam results (suppressing mixed S+T hybrids & respecting ScriptMode).
    for state in &beams[n] {
        if has_exact_full_zh_beam && state.used_abbrev_or_tail {
            continue;
        }
        let joined = join_tokens(&state.tokens, cfg.smart_spacing);
        if memory.is_banned(&joined) || is_mixed_script_hybrid(&joined) {
            continue;
        }
        if cfg.script_mode == ScriptMode::Simplified && joined.chars().any(is_traditional_only) {
            continue;
        }
        if !seen.insert(joined.clone()) {
            continue;
        }
        let lang = aggregate_lang(&state.langs);
        candidates.push(DecodedCandidate {
            text: joined,
            hint: String::new(),
            tokens: state.tokens.clone(),
            score: state.score,
            lang,
            consumed_bytes: n,
            is_prediction: false,
        });
    }

    // Add English prefix completions if the entire buffer is an English prefix (e.g., `comp` -> `commit`, `compile`).
    if raw.len() >= 2 && raw.bytes().all(|b| b.is_ascii_alphabetic()) {
        let en_prefs = en_trie.lookup_prefix(&lower, 4);
        let en_bonus = if strong_en {
            1.8
        } else if !clean_py && raw.len() >= 3 {
            0.9
        } else if app == AppContext::Code && raw.len() >= 3 && !is_single_exact_syllable {
            -0.3
        } else if is_single_exact_syllable {
            -4.5
        } else {
            -2.8
        };
        for entry in en_prefs {
            let text = preserve_case_if_needed(raw, &entry.text);
            if memory.is_banned(&text) || !seen.insert(text.clone()) {
                continue;
            }
            let prev2 = prev_token(left_context, &[], 2);
            let prev1 = prev_token(left_context, &[], 1);
            let missing_chars = entry.text.len().saturating_sub(raw.len()) as f32;
            let prefix_penalty = missing_chars * 0.75;
            let score = entry.log_prob
                + en_bonus
                - prefix_penalty
                + lm.score_next(prev2, prev1, &text) * 0.7
                + memory.score_candidate(prev2, prev1, &text, app);
            candidates.push(DecodedCandidate {
                text: text.clone(),
                hint: String::new(),
                tokens: vec![text],
                score,
                lang: TokenLang::English,
                consumed_bytes: n,
                is_prediction: false,
            });
        }
    }

    // Direct Unicode hex lookup: typing `u30ede` or `u4e2d` surfaces that exact Unicode character!
    if let Some(ch) = parse_unicode_hex_query(&lower) {
        let s = ch.to_string();
        if seen.insert(s.clone()) {
            candidates.push(DecodedCandidate {
                text: s.clone(),
                hint: format!("U+{:04X}", ch as u32),
                tokens: vec![s],
                score: 12.0,
                lang: classify_text_lang(&ch.to_string()),
                consumed_bytes: n,
                is_prediction: false,
            });
        }
    }

    // `v`-mode special input: Chinese numerals (`v123`, `v3.14`), circled numbers, symbols, math, Greek, arrows, emoji!
    let mut is_v_special = false;
    if cfg.expressive_helpers {
        let v_items = lookup_v_mode(&lower);
        if !v_items.is_empty() {
            is_v_special = true;
            for (i, item) in v_items.into_iter().enumerate() {
                if !memory.is_banned(&item.text) && seen.insert(item.text.clone()) {
                    candidates.push(DecodedCandidate {
                        text: item.text.clone(),
                        hint: item.hint,
                        tokens: vec![item.text],
                        score: 11.5 - (i as f32) * 0.04,
                        lang: TokenLang::Chinese,
                        consumed_bytes: n,
                        is_prediction: false,
                    });
                }
            }
        }
    }

    // Add personal dynamic-lexicon exact/abbrev overrides for whole raw string.
    // Respect script mode AND Layer-2 demotions, and keep the boost well-calibrated so
    // explicit teachings win cleanly while a single accidental pick can still be demoted
    // or beaten by strong neural context!
    let prev1_ctx = left_context.last().map(|s| s.as_str());
    for (word, boost) in memory.lookup_pinyin_override(&lower) {
        let allowed_script = match cfg.script_mode {
            ScriptMode::Simplified => !word.chars().any(is_traditional_only),
            ScriptMode::Traditional | ScriptMode::Both => !is_mixed_script_hybrid(&word),
        };
        if !memory.is_banned(&word) && allowed_script {
            let lang = classify_text_lang(&word);
            let dem = memory.demotion_penalty(prev1_ctx, &word);
            let override_score = boost + 2.8 - dem;
            if let Some(existing) = candidates.iter_mut().find(|c| c.text == word) {
                existing.score = existing.score.max(override_score);
            } else {
                seen.insert(word.clone());
                candidates.push(DecodedCandidate {
                    text: word.clone(),
                    hint: String::new(),
                    tokens: vec![word],
                    score: override_score,
                    lang,
                    consumed_bytes: n,
                    is_prediction: false,
                });
            }
        }
    }

    // Always include raw ASCII passthrough as a fallback option so user can never be trapped,
    // but keep it well below real Chinese candidates when valid Chinese paths exist and the
    // buffer is not an actual English dictionary word (covers both full Pinyin and jianpin like `wsndls`).
    let best_zh_score = beams[n]
        .iter()
        .filter(|s| s.langs.iter().any(|l| *l == TokenLang::Chinese))
        .map(|s| s.score)
        .fold(f32::NEG_INFINITY, f32::max);
    let has_zh_beam = best_zh_score.is_finite();
    if seen.insert(raw.to_string()) {
        let raw_score = if has_upper_or_code_punct || (strong_en && !has_zh_beam) {
            -1.5
        } else if (clean_py || has_zh_beam) && !is_known_en_word {
            // Anchor relative to the best Chinese/Mixed beam so multi-word mixed sentences
            // (`badaimapushdaogithub`, `zhegeapiyoubug`) and jianpin (`wsndls`) never lose #1
            // to raw ASCII passthrough (Enter still commits raw ASCII!).
            let floor = if app == AppContext::Code { -18.0 } else { -26.0 };
            (best_zh_score - 6.0).min(floor)
        } else if strong_en {
            -1.5
        } else if app == AppContext::Code {
            -6.5
        } else {
            -9.5
        };
        candidates.push(DecodedCandidate {
            text: raw.to_string(),
            hint: String::new(),
            tokens: vec![raw.to_string()],
            score: raw_score,
            lang: TokenLang::English,
            consumed_bytes: n,
            is_prediction: false,
        });
    }

    candidates.sort_by(|a, b| b.score.total_cmp(&a.score));

    // Stage 2: Exact prefix-shared AVX2 batch neural reranking using true normalized sequence
    // log-probabilities `sum_t log P(w_t | ctx, w_<t)`.
    // We combine `acoustic_personal + 0.30 * stage1_lm + 1.0 * neural_log_p` (keeping pinyin/typo/
    // personal memory at full 1.0 weight while letting the 19.3M Transformer dominate contextual
    // disambiguation!) and shift the reranked pool to match Stage-1's best Chinese anchor so
    // ZH-vs-EN boundaries remain perfectly calibrated.
    let best_zh_stage1 = candidates
        .iter()
        .filter(|c| c.lang != TokenLang::English && !c.is_prediction && c.consumed_bytes == n)
        .map(|c| c.score)
        .fold(f32::NEG_INFINITY, f32::max);
    let rerank_indices: Vec<usize> = candidates
        .iter()
        .enumerate()
        .take(24)
        .filter(|(_, c)| {
            c.lang != TokenLang::English
                && !c.is_prediction
                && c.consumed_bytes == n
                && c.score >= best_zh_stage1 - 10.5
        })
        .take(14)
        .map(|(i, _)| i)
        .collect();
    if !rerank_indices.is_empty() && lm.has_neural_rerank() {
        let slices: Vec<&[String]> = rerank_indices
            .iter()
            .map(|&i| candidates[i].tokens.as_slice())
            .collect();
        let nn_log_ps = lm.rerank_batch_for_app(app, left_context, &slices);
        let mut raw_new_scores: Vec<f32> = Vec::with_capacity(rerank_indices.len());
        let mut best_old = f32::NEG_INFINITY;
        let mut best_new = f32::NEG_INFINITY;
        for (&idx, &nn_lp) in rerank_indices.iter().zip(nn_log_ps.iter()) {
            let cand = &candidates[idx];
            best_old = best_old.max(cand.score);
            // Look up Stage-1 `(acoustic_personal, stage1_lm, used_abbrev_or_tail)` from `beams[n]`.
            let (ac_pers, s1_lm, used_abbrev) = beams[n]
                .iter()
                .find(|b| b.tokens == cand.tokens)
                .map(|b| {
                    (
                        b.acoustic_personal + (cand.score - b.score),
                        b.stage1_lm,
                        b.used_abbrev_or_tail,
                    )
                })
                .unwrap_or((cand.score, 0.0, false));
            // For cold-start single-word jianpin (`ssqs` -> `实事求是`, `hsbd` -> `胡说八道`),
            // keep stronger 4-corpus lexicon prior weight so OOV 4-char chengyu aren't outscored
            // by arbitrary 3-token splits (`三十七岁`).
            let combined = if left_context.is_empty() && used_abbrev && cand.tokens.len() == 1 {
                ac_pers + 0.78 * s1_lm + 0.35 * nn_lp
            } else {
                ac_pers + 0.32 * s1_lm + nn_lp
            };
            best_new = best_new.max(combined);
            raw_new_scores.push(combined);
        }
        let shift = if best_old.is_finite() && best_new.is_finite() {
            best_old - best_new
        } else {
            0.0
        };
        for (&idx, combined) in rerank_indices.iter().zip(raw_new_scores) {
            candidates[idx].score = combined + shift;
        }
    } else if !rerank_indices.is_empty() {
        let slices: Vec<&[String]> = rerank_indices
            .iter()
            .map(|&i| candidates[i].tokens.as_slice())
            .collect();
        let bonuses = lm.rerank_batch_for_app(app, left_context, &slices);
        for (&idx, bonus) in rerank_indices.iter().zip(bonuses) {
            candidates[idx].score += bonus;
        }
    }

    candidates.sort_by(|a, b| b.score.total_cmp(&a.score));

    let allow_lex_for_script = |text: &str| -> bool {
        match cfg.script_mode {
            ScriptMode::Simplified => !text.chars().any(is_traditional_only),
            // In Traditional mode, keep Simplified dictionary entries until post-decode `to_traditional`!
            ScriptMode::Traditional | ScriptMode::Both => !is_mixed_script_hybrid(text),
        }
    };

    // Append remaining exact whole-input lexicon matches AFTER Stage-2 reranking — both single-syllable
    // Unihan (`shi` -> all 411 chars) AND multi-syllable homophones (`yishi` -> all 35 words) —
    // anchored strictly below beam-ranked Chinese candidates so rare Unihan chars (`湴`, `璶`)
    // NEVER jump ahead of common LM-scored characters (`办`, `半`, `班`, `版`, `金`, `近`)!
    let mut has_exact_lex_matches = false;
    if !strong_en && clean_py {
        let trimmed_low = lower.trim_matches('\'');
        let exact_key = if trimmed_low.contains('\'') {
            trimmed_low.to_string()
        } else {
            format_preedit(trimmed_low)
        };
        let mut exact_keys: Vec<String> = vec![exact_key];
        if let Some(alt_v) = alternate_v_syllable(trimmed_low) {
            exact_keys.push(alt_v.to_string());
        }
        // For ambiguous segmentations (`fangan` -> `fang'an` vs `fan'gan`), also collect exact
        // homophones matching the winning beam's split if different from greedy `format_preedit`!
        if !trimmed_low.contains('\'') && trimmed_low.len() >= 4 {
            for split in 1..trimmed_low.len() {
                let (a, b) = trimmed_low.split_at(split);
                if is_valid_syllable(a) && is_valid_syllable(b) {
                    let alt_k = format!("{a}'{b}");
                    if !exact_keys.contains(&alt_k) {
                        exact_keys.push(alt_k);
                    }
                }
            }
        }
        if !exact_keys.iter().any(|k| k == trimmed_low) {
            exact_keys.push(trimmed_low.to_string());
        }

        let mut combined_matches: Vec<&crate::trie::WordEntry> = Vec::new();
        for k in &exact_keys {
            combined_matches.extend(zh_lex.lookup_exact(k).iter());
        }
        if !combined_matches.is_empty() {
            has_exact_lex_matches = true;
            let min_beam_zh_score = candidates
                .iter()
                .filter(|c| c.lang != TokenLang::English && c.consumed_bytes == n)
                .map(|c| c.score)
                .fold(f32::INFINITY, f32::min);
            let mut tail_entries: Vec<DecodedCandidate> = Vec::new();
            let mut first_tail_lp: Option<f32> = None;
            for entry in combined_matches
                .into_iter()
                .filter(|e| allow_lex_for_script(&e.text))
            {
                if !memory.is_banned(&entry.text) && seen.insert(entry.text.clone()) {
                    let base_lp = *first_tail_lp.get_or_insert(entry.log_prob);
                    let score = if min_beam_zh_score.is_finite() {
                        (min_beam_zh_score - 0.5) - (base_lp - entry.log_prob).max(0.0)
                    } else {
                        entry.log_prob - 3.5
                    };
                    tail_entries.push(DecodedCandidate {
                        text: entry.text.clone(),
                        hint: String::new(),
                        tokens: vec![entry.text.clone()],
                        score,
                        lang: TokenLang::Chinese,
                        consumed_bytes: n,
                        is_prediction: false,
                    });
                }
            }
            if !tail_entries.is_empty() {
                candidates.extend(tail_entries);
                candidates.sort_by(|a, b| b.score.total_cmp(&a.score));
            }
        }
    }

    // Surface clean fragment-by-fragment prefix candidates so users can either accept the full
    // sentence (#1) OR pick left-to-right word/character fragments just like Microsoft Pinyin / Sogou!
    if !is_single_exact_syllable {
        let top_full_idx = candidates
            .iter()
            .position(|c| c.consumed_bytes == n && c.lang != TokenLang::English && !c.is_prediction);
        if let Some(top_idx) = top_full_idx {
            let top_full_ref = &candidates[top_idx];
            let top_token_ends: Vec<usize> = beams[n]
                .iter()
                .find(|s| s.tokens == top_full_ref.tokens)
                .map(|s| s.token_ends.clone())
                .unwrap_or_default();
            let has_multi_token = top_token_ends.iter().any(|&e| e > 0 && e < n);

            // Collect canonical syllable boundaries of `format_preedit(&lower)` (never splits inside a syllable).
            let pre = format_preedit(&lower);
            let mut syl_boundaries: Vec<usize> = Vec::new();
            let mut byte_pos = 0usize;
            for part in pre.split('\'') {
                byte_pos += part.len();
                if byte_pos < n && lower.as_bytes().get(byte_pos) == Some(&b'\'') {
                    byte_pos += 1;
                }
                if byte_pos > 0 && byte_pos < n {
                    syl_boundaries.push(byte_pos);
                }
            }

            let allow_partial = |text: &str| -> bool {
                !text.is_empty()
                    && !memory.is_banned(text)
                    && !is_mixed_script_hybrid(text)
                    && (cfg.script_mode != ScriptMode::Simplified
                        || !text.chars().any(is_traditional_only))
            };

            let first_syl_end = syl_boundaries.first().copied();

            // Helper: collect leading-syllable (1-char) alternatives with `consumed_bytes = pos1`.
            let collect_first_char_alts =
                |pos1: usize, seen_set: &mut HashSet<String>| -> Vec<DecodedCandidate> {
                    let mut out = Vec::new();
                    let seg1 = lower[..pos1].trim_end_matches('\'');
                    let mut push_word = |w: &str, sc: f32| {
                        if allow_partial(w) && seen_set.insert(w.to_string()) {
                            out.push(DecodedCandidate {
                                text: w.to_string(),
                                hint: String::new(),
                                tokens: vec![w.to_string()],
                                score: sc,
                                lang: TokenLang::Chinese,
                                consumed_bytes: pos1,
                                is_prediction: false,
                            });
                        }
                    };
                    if is_valid_syllable(seg1) {
                        for entry in zh_lex
                            .lookup_exact(seg1)
                            .iter()
                            .filter(|e| allow_lex_for_script(&e.text))
                            .take(40)
                        {
                            push_word(&entry.text, entry.log_prob);
                        }
                    } else {
                        for entry in zh_lex
                            .lookup_abbrev(seg1)
                            .iter()
                            .chain(zh_lex.lookup_first_char_abbrev(seg1).iter())
                            .filter(|e| allow_lex_for_script(&e.text))
                            .take(24)
                        {
                            push_word(&entry.text, entry.log_prob);
                        }
                    }
                    out
                };

            if syl_boundaries.len() >= 2 || has_multi_token {
                // Multi-syllable / multi-token input (3+ syllables or mixed ZH+EN like `zhegebugzenmefix`).
                let top_full = candidates[top_idx].clone();

                // Build ordered primary split offsets (descending length):
                // all internal token boundaries of top-1 + 2-syllable prefix + 1-syllable prefix.
                let mut primary_splits: Vec<usize> = top_token_ends
                    .iter()
                    .copied()
                    .filter(|&e| e > 0 && e < n)
                    .collect();
                if let Some(&pos2) = syl_boundaries.get(1) {
                    if !primary_splits.contains(&pos2) {
                        primary_splits.push(pos2);
                    }
                }
                if let Some(pos1) = first_syl_end {
                    if !primary_splits.contains(&pos1) {
                        primary_splits.push(pos1);
                    }
                }
                primary_splits.sort_unstable_by(|a, b| b.cmp(a));
                primary_splits.dedup();

                let mut primary_partials: Vec<DecodedCandidate> = Vec::new();
                for &pos in &primary_splits {
                    // 1) If `pos` is an exact token boundary of `top_full`, slice `top_full.tokens` directly
                    // so every fragment is 100% coherent with the #1 sentence!
                    if let Some(tok_idx) = top_token_ends.iter().position(|&e| e == pos) {
                        let prefix_tokens = top_full.tokens[..=tok_idx].to_vec();
                        let joined = join_tokens(&prefix_tokens, cfg.smart_spacing);
                        if allow_partial(&joined) && seen.insert(joined.clone()) {
                            let lang = classify_text_lang(&joined);
                            primary_partials.push(DecodedCandidate {
                                text: joined,
                                hint: String::new(),
                                tokens: prefix_tokens,
                                score: top_full.score,
                                lang,
                                consumed_bytes: pos,
                                is_prediction: false,
                            });
                            continue;
                        }
                    }

                    // 2) Otherwise take the strongest clean Chinese beam ending at `pos` (e.g. `我不`, `我`, `不好`, `不`).
                    let mut best_for_pos: Vec<BeamState> = beams[pos]
                        .iter()
                        .filter(|s| {
                            s.langs.iter().any(|l| *l == TokenLang::Chinese)
                                && (!clean_py || s.all_exact_full)
                        })
                        .cloned()
                        .collect();
                    if best_for_pos.is_empty() {
                        best_for_pos = beams[pos]
                            .iter()
                            .filter(|s| s.langs.iter().any(|l| *l == TokenLang::Chinese))
                            .cloned()
                            .collect();
                    }
                    prune_beams(&mut best_for_pos, 3);

                    let mut added = false;
                    for st in best_for_pos {
                        let joined = join_tokens(&st.tokens, cfg.smart_spacing);
                        if allow_partial(&joined) && seen.insert(joined.clone()) {
                            let lang = aggregate_lang(&st.langs);
                            primary_partials.push(DecodedCandidate {
                                text: joined,
                                hint: String::new(),
                                tokens: st.tokens,
                                score: st.score,
                                lang,
                                consumed_bytes: pos,
                                is_prediction: false,
                            });
                            added = true;
                            break;
                        }
                    }

                    // 3) Fallback for 1-syllable first char if beam didn't emit a clean single char
                    if !added && Some(pos) == first_syl_end {
                        let seg1 = lower[..pos].trim_end_matches('\'');
                        let first_entry: Option<(&str, f32)> = if is_valid_syllable(seg1) {
                            zh_lex
                                .lookup_exact(seg1)
                                .iter()
                                .find(|e| matches_script_mode(&e.text, cfg.script_mode) && allow_partial(&e.text))
                                .map(|e| (e.text.as_str(), e.log_prob))
                        } else {
                            zh_lex
                                .lookup_abbrev(seg1)
                                .iter()
                                .chain(zh_lex.lookup_first_char_abbrev(seg1).iter())
                                .find(|e| matches_script_mode(&e.text, cfg.script_mode) && allow_partial(&e.text))
                                .map(|e| (e.text.as_str(), e.log_prob))
                        };
                        if let Some((etext, elp)) = first_entry {
                            if seen.insert(etext.to_string()) {
                                primary_partials.push(DecodedCandidate {
                                    text: etext.to_string(),
                                    hint: String::new(),
                                    tokens: vec![etext.to_string()],
                                    score: elp,
                                    lang: TokenLang::Chinese,
                                    consumed_bytes: pos,
                                    is_prediction: false,
                                });
                            }
                        }
                    }
                }

                // Collect alternative leading-word (2-syllable) fragments for Page 2+
                let mut alt_first_words: Vec<DecodedCandidate> = Vec::new();
                if let Some(&pos2) = syl_boundaries.get(1) {
                    let mut b2: Vec<BeamState> = beams[pos2]
                        .iter()
                        .filter(|s| {
                            s.langs.iter().any(|l| *l == TokenLang::Chinese)
                                && (!clean_py || s.all_exact_full)
                        })
                        .cloned()
                        .collect();
                    prune_beams(&mut b2, 8);
                    for st in b2 {
                        let joined = join_tokens(&st.tokens, cfg.smart_spacing);
                        if allow_partial(&joined) && seen.insert(joined.clone()) {
                            alt_first_words.push(DecodedCandidate {
                                text: joined,
                                hint: String::new(),
                                tokens: st.tokens,
                                score: st.score,
                                lang: aggregate_lang(&st.langs),
                                consumed_bytes: pos2,
                                is_prediction: false,
                            });
                            if alt_first_words.len() >= 8 {
                                break;
                            }
                        }
                    }
                    // Also check direct 2-syllable exact/abbrev lexicon entries (`wb` -> `微博`, `完毕`, `文本`).
                    let seg2_raw = lower[..pos2].trim_end_matches('\'');
                    let seg2_pre = format_preedit(seg2_raw);
                    let lex2: Vec<(String, f32)> = if clean_py {
                        zh_lex
                            .lookup_exact(&seg2_pre)
                            .iter()
                            .take(12)
                            .map(|e| (e.text.clone(), e.log_prob))
                            .collect()
                    } else {
                        zh_lex
                            .lookup_abbrev(&seg2_pre)
                            .iter()
                            .chain(zh_lex.lookup_first_char_abbrev(seg2_raw).iter())
                            .take(12)
                            .map(|e| (e.text.clone(), e.log_prob))
                            .collect()
                    };
                    for (etext, elp) in lex2 {
                        if alt_first_words.len() >= 12 {
                            break;
                        }
                        if matches_script_mode(&etext, cfg.script_mode)
                            && allow_partial(&etext)
                            && seen.insert(etext.clone())
                        {
                            alt_first_words.push(DecodedCandidate {
                                text: etext.clone(),
                                hint: String::new(),
                                tokens: vec![etext],
                                score: elp,
                                lang: TokenLang::Chinese,
                                consumed_bytes: pos2,
                                is_prediction: false,
                            });
                        }
                    }
                }

                // Collect alternative first-character fragments for Page 2+
                let alt_first_chars = first_syl_end
                    .map(|pos1| collect_first_char_alts(pos1, &mut seen))
                    .unwrap_or_default();

                // Split primary partials into Page-1 slots (up to 4: longest..shortest, always preserving
                // first-word and first-char on Page 1 even for very long 10-word sentences!) and overflow.
                let (page1_partials, overflow_partials) = if primary_partials.len() <= 4 {
                    (primary_partials, Vec::new())
                } else {
                    let k = primary_partials.len();
                    let mut p1 = Vec::with_capacity(4);
                    let mut ov = Vec::with_capacity(k - 4);
                    for (i, item) in primary_partials.into_iter().enumerate() {
                        if i < 2 || i >= k - 2 {
                            p1.push(item);
                        } else {
                            ov.push(item);
                        }
                    }
                    (p1, ov)
                };

                // Separate leading predictions/overrides before `top_idx` (if any) and remaining full-span candidates.
                let mut reordered: Vec<DecodedCandidate> = Vec::with_capacity(
                    candidates.len()
                        + page1_partials.len()
                        + overflow_partials.len()
                        + alt_first_words.len()
                        + alt_first_chars.len(),
                );
                let mut remaining_full: Vec<DecodedCandidate> = Vec::new();
                for (i, c) in candidates.into_iter().enumerate() {
                    if i <= top_idx {
                        reordered.push(c);
                    } else {
                        remaining_full.push(c);
                    }
                }

                // Page 1 slots #2..#5: clean descending word/char fragments!
                reordered.extend(page1_partials);
                // Any middle fragments on very long sentences go right next
                reordered.extend(overflow_partials);
                // Up to 3 genuinely competitive runner-up full-sentence conversions (e.g. `我不知道我在那里`, `我是你的历史`);
                // low-scoring/garbled full-sentence beams go to the tail behind leading word/char alternatives.
                let mut close_full: Vec<DecodedCandidate> = Vec::new();
                let mut tail_full: Vec<DecodedCandidate> = Vec::new();
                for c in remaining_full {
                    if close_full.len() < 3
                        && c.lang != TokenLang::English
                        && c.score >= top_full.score - 4.5
                    {
                        close_full.push(c);
                    } else {
                        tail_full.push(c);
                    }
                }
                reordered.extend(close_full);
                // Leading alternative words & single characters so user can build ANY sentence fragment-by-fragment!
                reordered.extend(alt_first_words);
                reordered.extend(alt_first_chars);
                // Tail: lower-scoring full-sentence alternatives & raw ASCII fallback
                reordered.extend(tail_full);

                candidates = reordered;
            } else if let Some(pos1) = first_syl_end {
                // 2-syllable input (e.g. `yishi`, `nihao`, `women`):
                // Keep ALL exact 2-syllable whole-word matches first, then expose single-char
                // first-syllable candidates so users can always fall back to char-by-char selection!
                let alt_first_chars = collect_first_char_alts(pos1, &mut seen);
                if !alt_first_chars.is_empty() {
                    // Place single-char alternatives after strong 2-syllable Chinese matches,
                    // never ahead of full-span 2-char Chinese words even if an English word ranks #1.
                    let last_full_zh = candidates
                        .iter()
                        .rposition(|c| {
                            c.consumed_bytes == n
                                && c.lang != TokenLang::English
                                && !c.is_prediction
                        })
                        .map(|i| i + 1);
                    let raw_en_pos = candidates
                        .iter()
                        .position(|c| c.text == raw && c.lang == TokenLang::English);
                    let insert_at = match (last_full_zh, raw_en_pos) {
                        (Some(zh_end), Some(en_pos)) if en_pos >= zh_end => en_pos,
                        (Some(zh_end), _) => zh_end,
                        (None, Some(en_pos)) => en_pos,
                        (None, None) => candidates.len(),
                    };
                    let tail = candidates.split_off(insert_at);
                    candidates.extend(alt_first_chars);
                    candidates.extend(tail);
                }
            }
        }
    }

    // Inject secondary expressive candidates (dynamic date/time/weekday & inline emoji)
    // right after slot #1 so normal Chinese words NEVER lose #1!
    if !is_v_special && !strong_en {
        let mut extras: Vec<DecodedCandidate> = Vec::new();
        if cfg.expressive_helpers {
            for item in lookup_datetime(&lower, now_local()) {
                if !memory.is_banned(&item.text) && seen.insert(item.text.clone()) {
                    extras.push(DecodedCandidate {
                        text: item.text.clone(),
                        hint: item.hint,
                        tokens: vec![item.text],
                        score: 0.0,
                        lang: TokenLang::Chinese,
                        consumed_bytes: n,
                        is_prediction: false,
                    });
                }
            }
        }
        if cfg.emoji_candidates && app != AppContext::Code {
            for item in lookup_emoji(&lower) {
                if !memory.is_banned(&item.text) && seen.insert(item.text.clone()) {
                    extras.push(DecodedCandidate {
                        text: item.text.clone(),
                        hint: item.hint,
                        tokens: vec![item.text],
                        score: 0.0,
                        lang: TokenLang::Chinese,
                        consumed_bytes: n,
                        is_prediction: false,
                    });
                }
            }
        }
        if !extras.is_empty() {
            let insert_at = 1.min(candidates.len());
            for (offset, item) in extras.into_iter().enumerate() {
                candidates.insert(insert_at + offset, item);
            }
        }
    }

    // In Traditional mode, convert Simplified Chinese/Mixed candidates AND tokens to Traditional & deduplicate.
    // (Direct `uXXXX` hex queries bypass conversion so exact codepoints are preserved.)
    let is_hex_query = parse_unicode_hex_query(&lower).is_some();
    if cfg.script_mode == ScriptMode::Traditional && !is_hex_query {
        let mut dedup_seen: HashSet<String> = HashSet::new();
        let mut converted = Vec::with_capacity(candidates.len());
        for mut c in candidates {
            if c.lang != TokenLang::English {
                c.text = to_traditional(&c.text);
                if c.text.chars().any(is_simplified_only) {
                    continue;
                }
                for tok in &mut c.tokens {
                    if classify_text_lang(tok) != TokenLang::English {
                        *tok = to_traditional(tok);
                    }
                }
            }
            if dedup_seen.insert(c.text.clone()) {
                converted.push(c);
            }
        }
        candidates = converted;
    }

    let effective_cap = if has_exact_lex_matches {
        cfg.max_candidates.max(2048)
    } else {
        cfg.max_candidates
    };
    candidates.truncate(effective_cap);
    candidates
}

fn add_chinese_word_edges(
    syl_dag: &[Vec<crate::pinyin::SyllableEdge>],
    n: usize,
    is_single_exact_syllable: bool,
    zh_lex: &PinyinLexicon,
    memory: &PersonalMemory,
    fuzzy: &FuzzyConfig,
    script_mode: ScriptMode,
    edges: &mut [Vec<LatticeEdge>],
) {
    let allow_edge = |text: &str| -> bool {
        match script_mode {
            // In Simplified mode, block Traditional-only chars right at the lattice level!
            ScriptMode::Simplified => !text.chars().any(is_traditional_only),
            // In Traditional mode, decode with Simplified phrases (converted post-decode) plus Traditional chars.
            ScriptMode::Traditional => !is_mixed_script_hybrid(text),
            // In Both mode, allow both S and T edges (mixed hybrids are stripped at beam output).
            ScriptMode::Both => !is_mixed_script_hybrid(text),
        }
    };
    // Explore 1..=4 syllable chains starting at each byte offset.
    // When the entire input is ONE exact valid syllable without an apostrophe (e.g. `ban`, `jin`, `wang`, `fang`),
    // only emit exact/fuzzy single-syllable edges covering `0..n` so it NEVER splits into `ba+n` / `ji+n` / `wan+g`!
    let start_limit = if is_single_exact_syllable { 1 } else { n };
    for start in 0..start_limit {
        if syl_dag[start].is_empty() {
            continue;
        }
        let mut stack: Vec<(usize, usize, Vec<String>, Vec<SyllableKind>, f32)> = Vec::new();
        for e in &syl_dag[start] {
            if is_single_exact_syllable && (e.end != n || e.kind != SyllableKind::Exact) {
                continue;
            }
            stack.push((
                e.end,
                start,
                vec![e.text.clone()],
                vec![e.kind.clone()],
                e.cost,
            ));
        }

        while let Some((end, last_syl_start, syls, kinds, cost)) = stack.pop() {
            let has_abbrev = kinds.iter().any(|k| *k == SyllableKind::InitialAbbrev);
            let has_tail = kinds.last() == Some(&SyllableKind::TailPrefix);
            let trailing_abbrev_start = if kinds.last() == Some(&SyllableKind::InitialAbbrev) {
                Some(last_syl_start)
            } else {
                None
            };

            if !has_abbrev && !has_tail {
                let is_exact_full = !kinds.iter().any(|k| *k == SyllableKind::TypoCorrection);
                // Exact syllable chain (+ fuzzy expansion for 1–3 syllable words).
                // Keep generous per-span recall (12 for 1-syl, 8 for 2-syl) so Stage-2 neural
                // reranking actually sees 6th+ homophones (`鱼`, `雨`, `甜`, `市`, `师`, `仪式`, `共识`)!
                let key = syls.join("'");
                let exact_take = if is_single_exact_syllable || (start == 0 && end == n) {
                    16
                } else {
                    match syls.len() {
                        1 => 12,
                        2 => 8,
                        _ => 5,
                    }
                };
                for entry in zh_lex
                    .lookup_exact(&key)
                    .iter()
                    .filter(|e| allow_edge(&e.text))
                    .take(exact_take)
                {
                    push_lattice_edge(
                        &mut edges[start],
                        end,
                        entry.text.clone(),
                        TokenLang::Chinese,
                        entry.log_prob + cost + multi_syl_bonus(syls.len()),
                        cost,
                        is_exact_full,
                        false,
                        None,
                    );
                }
                if (start == 0 && end == n) || syls.len() >= 2 {
                    for (word, boost) in memory.lookup_pinyin_override(&key) {
                        if allow_edge(&word) {
                            let ac = boost + 3.5 + cost;
                            push_lattice_edge(
                                &mut edges[start],
                                end,
                                word,
                                TokenLang::Chinese,
                                ac + multi_syl_bonus(syls.len()),
                                ac,
                                is_exact_full,
                                false,
                                None,
                            );
                        }
                    }
                }

                // `lue`/`lve` and `nue`/`nve` alternate spelling lookup
                if syls.iter().any(|s| alternate_v_syllable(s).is_some()) {
                    let alt_key = syls
                        .iter()
                        .map(|s| alternate_v_syllable(s).unwrap_or(s.as_str()))
                        .collect::<Vec<_>>()
                        .join("'");
                    for entry in zh_lex
                        .lookup_exact(&alt_key)
                        .iter()
                        .filter(|e| allow_edge(&e.text))
                        .take(exact_take)
                    {
                        push_lattice_edge(
                            &mut edges[start],
                            end,
                            entry.text.clone(),
                            TokenLang::Chinese,
                            entry.log_prob + cost + multi_syl_bonus(syls.len()),
                            cost,
                            is_exact_full,
                            false,
                            None,
                        );
                    }
                }

                // Fuzzy expansion for 1..=3 syllable words (`zidao`->`知道`, `zongguo`->`中国`, `sanghai`->`上海`!)
                if fuzzy.any_enabled() && syls.len() <= 3 {
                    let per_syl: Vec<Vec<(String, f32)>> =
                        syls.iter().map(|s| fuzzy.expand(s)).collect();
                    let has_any_alt = per_syl.iter().any(|v| v.len() > 1);
                    if has_any_alt {
                        let mut combos: Vec<(String, f32)> = vec![(String::new(), 0.0)];
                        for (idx, variants) in per_syl.iter().enumerate() {
                            let mut next_combos = Vec::new();
                            for (prefix, pcost) in &combos {
                                for (v, vcost) in variants {
                                    let combined_cost = pcost + vcost;
                                    // Cap total fuzzy edits per multi-syllable word for speed & precision
                                    if combined_cost < -2.6 {
                                        continue;
                                    }
                                    let k = if idx == 0 {
                                        v.clone()
                                    } else {
                                        format!("{prefix}'{v}")
                                    };
                                    next_combos.push((k, combined_cost));
                                    if next_combos.len() >= 12 {
                                        break;
                                    }
                                }
                                if next_combos.len() >= 12 {
                                    break;
                                }
                            }
                            combos = next_combos;
                        }
                        for (alt_key, fcost) in combos {
                            if fcost == 0.0 {
                                continue; // exact key already queried above
                            }
                            for entry in zh_lex
                                .lookup_exact(&alt_key)
                                .iter()
                                .filter(|e| allow_edge(&e.text))
                                .take(4)
                            {
                                push_lattice_edge(
                                    &mut edges[start],
                                    end,
                                    entry.text.clone(),
                                    TokenLang::Chinese,
                                    entry.log_prob + cost + fcost + multi_syl_bonus(syls.len()),
                                    cost + fcost,
                                    false,
                                    false,
                                    None,
                                );
                            }
                        }
                    }
                }
            } else if has_tail && !has_abbrev {
                let prefix_refs: Vec<&str> = syls[..syls.len() - 1].iter().map(|s| s.as_str()).collect();
                let tail = syls.last().unwrap();
                for entry in zh_lex
                    .lookup_tail_prefix(&prefix_refs, tail, 6)
                    .into_iter()
                    .filter(|e| allow_edge(&e.text))
                {
                    push_lattice_edge(
                        &mut edges[start],
                        end,
                        entry.text,
                        TokenLang::Chinese,
                        entry.log_prob + cost + multi_syl_bonus(syls.len().saturating_sub(1)),
                        cost,
                        false,
                        true,
                        None,
                    );
                }
            } else if has_abbrev && !has_tail {
                // Abbreviated initial lookup (`sh'm` or `sm` -> `什么`, `hsbd` -> `胡说八道`)
                // AND mixed jianpin + full-syllable lookup (`x'l'bao` -> `小笼包`, `z'g'ren` -> `中国人`).
                let single_abbrev_pen = if syls.len() == 1 { -0.95 } else { 0.0 };
                let has_exact_mix = kinds.iter().any(|k| *k == SyllableKind::Exact);
                let abbrev_cohesion_bonus = if start == 0 && end == n {
                    match syls.len() {
                        3 => 3.8,
                        4 => 6.4,
                        _ => 0.0,
                    }
                } else if has_exact_mix && syls.len() >= 3 {
                    // Reward cohesive 3-4 char words matching mixed jianpin + full syllable
                    // (e.g. `x'l'bao` inside `xlbaohaochi` -> `小笼包` + `好吃`).
                    2.6
                } else {
                    0.0
                };
                let abbrev_take = if start == 0 && end == n { 10 } else { 6 };

                if has_exact_mix && syls.len() >= 2 {
                    let is_exact_mask: Vec<bool> =
                        kinds.iter().map(|k| *k == SyllableKind::Exact).collect();
                    let exact_bonus = (is_exact_mask.iter().filter(|&&b| b).count() as f32) * 1.1;
                    let ac = cost + exact_bonus + abbrev_cohesion_bonus;
                    for entry in zh_lex
                        .lookup_mixed_abbrev(&syls, &is_exact_mask, abbrev_take)
                        .into_iter()
                        .filter(|e| allow_edge(&e.text))
                    {
                        push_lattice_edge(
                            &mut edges[start],
                            end,
                            entry.text,
                            TokenLang::Chinese,
                            entry.log_prob + ac + multi_syl_bonus(syls.len()),
                            ac,
                            false,
                            true,
                            trailing_abbrev_start,
                        );
                    }
                } else {
                    let abbrev_key = syls.join("'");
                    let ac = cost + single_abbrev_pen + abbrev_cohesion_bonus;
                    for entry in zh_lex
                        .lookup_abbrev(&abbrev_key)
                        .iter()
                        .filter(|e| allow_edge(&e.text))
                        .take(abbrev_take)
                    {
                        push_lattice_edge(
                            &mut edges[start],
                            end,
                            entry.text.clone(),
                            TokenLang::Chinese,
                            entry.log_prob + ac + multi_syl_bonus(syls.len()),
                            ac,
                            false,
                            true,
                            trailing_abbrev_start,
                        );
                    }
                    if syls.iter().all(|s| s.len() == 1) {
                        let compact: String = syls.iter().map(|s| s.as_str()).collect();
                        for entry in zh_lex
                            .lookup_first_char_abbrev(&compact)
                            .iter()
                            .filter(|e| allow_edge(&e.text))
                            .take(abbrev_take)
                        {
                            push_lattice_edge(
                                &mut edges[start],
                                end,
                                entry.text.clone(),
                                TokenLang::Chinese,
                                entry.log_prob + ac + multi_syl_bonus(syls.len()),
                                ac,
                                false,
                                true,
                                trailing_abbrev_start,
                            );
                        }
                    }
                }
            }

            // Continue extending up to 4 syllables if not at tail prefix (skip for single exact syllable).
            let typo_count = kinds.iter().filter(|k| **k == SyllableKind::TypoCorrection).count();
            if !is_single_exact_syllable && syls.len() < 4 && !has_tail && end < n {
                for next_e in &syl_dag[end] {
                    // At most 1 typo-corrected syllable per multi-syllable word edge to keep DAG fast!
                    if next_e.kind == SyllableKind::TypoCorrection && (typo_count >= 1 || has_abbrev) {
                        continue;
                    }
                    let mut next_syls = syls.clone();
                    next_syls.push(next_e.text.clone());
                    let mut next_kinds = kinds.clone();
                    next_kinds.push(next_e.kind.clone());
                    stack.push((
                        next_e.end,
                        end,
                        next_syls,
                        next_kinds,
                        cost + next_e.cost,
                    ));
                }
            }
        }
        // Prune outgoing Chinese edges PER destination `end` so short 1-2 char edges
        // (which pay fewer per-syllable costs) NEVER evict 3-4 char words & chengyu
        // (e.g. `hsbd` -> `胡说八道` at `0..4`) before beam search runs!
        if edges[start].len() > 16 {
            edges[start].sort_by(|a, b| {
                a.end
                    .cmp(&b.end)
                    .then_with(|| b.base_score.total_cmp(&a.base_score))
            });
            let mut cur_end = usize::MAX;
            let mut count_for_end = 0usize;
            edges[start].retain(|e| {
                if e.end != cur_end {
                    cur_end = e.end;
                    count_for_end = 0;
                }
                let cap = if start == 0 && e.end == n { 16 } else { 10 };
                if count_for_end < cap {
                    count_for_end += 1;
                    true
                } else {
                    false
                }
            });
        }
    }
}

fn add_english_edges(
    raw: &str,
    lower: &str,
    strong_en: bool,
    clean_py: bool,
    app: AppContext,
    en_trie: &EnglishTrie,
    memory: &PersonalMemory,
    edges: &mut [Vec<LatticeEdge>],
) {
    let n = raw.len();
    let app_en_bonus = match app {
        AppContext::Code => 0.85,
        AppContext::Chat => 0.25,
        AppContext::Document | AppContext::General => -0.15,
    };

    let lower_bytes = lower.as_bytes();
    for start in 0..n {
        if raw.as_bytes()[start] == b'\'' {
            continue;
        }
        let max_len = (n - start).min(24);
        // Walk the English trie incrementally from `start` (ZERO heap allocations per span!).
        let mut trie_node = en_trie.step_lower(0, lower_bytes[start]);
        for len in 2..=max_len {
            let end = start + len;
            let b = lower_bytes[end - 1];
            if b == b'\'' {
                break;
            }
            trie_node = trie_node.and_then(|node| en_trie.step_lower(node, b));
            let slice_raw = &raw[start..end];
            let slice_low = &lower[start..end];

            if let Some(entry) = trie_node.and_then(|node| en_trie.node_word(node)) {
                let text = preserve_case_if_needed(slice_raw, &entry.text);
                let is_embedded = !(start == 0 && end == n);
                let has_upper = slice_raw.bytes().any(|b| b.is_ascii_uppercase());
                // Penalize short 2-3 char English words that collide with common Pinyin (e.g. `can`, `hen`, `man`, `ban`, `fan`, `dan`, `shi`...)
                // and 2-char lowercase consonant-only fragments (`mm`, `ll`, `dd`, `bb`, `ls`, `mr`, `dr`, `pm`),
                // unless the whole buffer looks English or it's an uppercase/code acronym (`PR`, `AI`, `UI`).
                let collides_with_pinyin = !strong_en && is_clean_pinyin_sequence(slice_low);
                let is_code_acronym = app == AppContext::Code
                    && entry.text.len() == 2
                    && entry.text.bytes().all(|b| b.is_ascii_uppercase())
                    && !collides_with_pinyin
                    && end == n;
                let is_embedded_short_en = len == 2
                    && n > 2
                    && !strong_en
                    && !is_code_acronym
                    && !has_upper;
                let is_consonant_only_2char = len == 2
                    && !has_upper
                    && !is_code_acronym
                    && !strong_en
                    && !slice_low
                        .bytes()
                        .any(|b| matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'y'));
                let collision_penalty = if is_embedded_short_en {
                    -4.5
                } else if is_consonant_only_2char {
                    -3.5
                } else if is_code_acronym {
                    -0.6
                } else if collides_with_pinyin && len <= 4 {
                    -2.4
                } else if collides_with_pinyin {
                    -1.2
                } else if is_embedded && !has_upper && app != AppContext::Code {
                    0.0
                } else {
                    0.9
                };
                let whole_bonus = if start == 0 && end == n && strong_en {
                    1.6
                } else if start == 0 && end == n && !clean_py && !is_consonant_only_2char {
                    0.8
                } else {
                    0.0
                };
                let is_rare_embedded = is_embedded && !has_upper && entry.log_prob < -4.5;
                // Reward consuming more characters in one clean English word (only for common/tech
                // words, not rare low-frequency embedded dictionary entries like `dell`/`youll`/`ebb`).
                let length_bonus = if is_rare_embedded {
                    0.0
                } else {
                    (len as f32 - 1.5).max(0.0) * 0.45
                };
                let rare_embedded_pen = if is_rare_embedded && app != AppContext::Code && entry.log_prob < -5.5 {
                    -1.8
                } else {
                    0.0
                };
                let en_ac =
                    app_en_bonus + collision_penalty + whole_bonus + length_bonus + rare_embedded_pen;
                // Preserve rarity of low-frequency embedded lowercase English words (e.g. `dell`,
                // `youll`, `ebb`) at full weight in Stage-2 neural reranking, since the neural LM
                // scores all OOV English tokens identically as `<UNK>` and `0.32 * stage1_lm`
                // would otherwise erase 68% of their frequency penalty!
                let rarity_ac = if is_rare_embedded {
                    entry.log_prob + 4.5
                } else {
                    0.0
                };
                push_lattice_edge(
                    &mut edges[start],
                    end,
                    text,
                    TokenLang::English,
                    entry.log_prob + en_ac,
                    en_ac + rarity_ac,
                    true,
                    false,
                    None,
                );
            } else if memory.has_english_word(slice_low) {
                let collides = !strong_en && is_clean_pinyin_sequence(slice_low);
                let col_pen = if collides { -2.4 } else { 0.0 };
                let en_ac = app_en_bonus + col_pen + (len as f32) * 0.4;
                push_lattice_edge(
                    &mut edges[start],
                    end,
                    slice_raw.to_string(),
                    TokenLang::English,
                    -1.2 + en_ac,
                    en_ac,
                    true,
                    false,
                    None,
                );
            }
        }

        // Allow a direct OOV English/code tail edge ONLY for explicit code identifiers
        // (uppercase or code punctuation like `CamelCase`, `foo_bar`, `v1.0`, `std::vec`).
        // Never fabricate OOV lowercase English tokens from arbitrary non-dictionary tails
        // (which turns mixed jianpin/pinyin like `woainbb`, `taishuailebb`, `zhegeapiyoubug`
        // into gibberish Latin blobs like `我 ainbb`, `他 ishuailebb`, `这个 apiyoubug`)!
        let tail_raw = &raw[start..n];
        if tail_raw.len() >= 2 && !tail_raw.contains('\'') {
            let tail_has_code_shape = tail_raw.bytes().any(|b| {
                b.is_ascii_uppercase() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'#')
            });
            if tail_has_code_shape {
                let sc = -2.4 + app_en_bonus;
                push_lattice_edge(
                    &mut edges[start],
                    n,
                    tail_raw.to_string(),
                    TokenLang::English,
                    sc,
                    sc,
                    true,
                    false,
                    None,
                );
            }
        }
    }
}

fn multi_syl_bonus(syl_count: usize) -> f32 {
    match syl_count {
        0 | 1 => 0.0,
        2 => 1.15,
        3 => 2.1,
        _ => 2.8,
    }
}

fn push_lattice_edge(
    list: &mut Vec<LatticeEdge>,
    end: usize,
    text: String,
    lang: TokenLang,
    base_score: f32,
    acoustic_cost: f32,
    is_exact_full: bool,
    is_abbrev_or_tail: bool,
    trailing_abbrev_start: Option<usize>,
) {
    if let Some(existing) = list.iter_mut().find(|e| e.end == end && e.text == text) {
        if base_score > existing.base_score {
            existing.base_score = base_score;
            existing.acoustic_cost = acoustic_cost;
            existing.is_exact_full = is_exact_full;
            existing.is_abbrev_or_tail = is_abbrev_or_tail;
            existing.trailing_abbrev_start = trailing_abbrev_start;
        }
        return;
    }
    list.push(LatticeEdge {
        end,
        text,
        lang,
        base_score,
        acoustic_cost,
        is_exact_full,
        is_abbrev_or_tail,
        trailing_abbrev_start,
    });
}

fn prune_beams(beams: &mut Vec<BeamState>, width: usize) {
    beams.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<BeamState> = Vec::with_capacity(width.min(beams.len()));
    for b in beams.drain(..) {
        if !kept.iter().any(|k| k.tokens == b.tokens) {
            kept.push(b);
            if kept.len() >= width {
                break;
            }
        }
    }
    *beams = kept;
}

fn prev_token<'a>(left: &'a [String], cur: &'a [String], back: usize) -> Option<&'a str> {
    if cur.len() >= back {
        Some(cur[cur.len() - back].as_str())
    } else {
        let rem = back - cur.len();
        if left.len() >= rem {
            Some(left[left.len() - rem].as_str())
        } else {
            None
        }
    }
}

pub fn join_tokens(tokens: &[String], smart_spacing: bool) -> String {
    if tokens.is_empty() {
        return String::new();
    }
    if !smart_spacing {
        return tokens.concat();
    }
    let mut out = String::new();
    for tok in tokens {
        if !out.is_empty() && !tok.is_empty() {
            let prev_c = out.chars().last().unwrap();
            let next_c = tok.chars().next().unwrap();
            let prev_ascii = prev_c.is_ascii_alphanumeric();
            let next_ascii = next_c.is_ascii_alphanumeric();
            let prev_cjk = is_cjk(prev_c);
            let next_cjk = is_cjk(next_c);
            if (prev_ascii && next_ascii) || (prev_cjk && next_ascii) || (prev_ascii && next_cjk) {
                out.push(' ');
            }
        }
        out.push_str(tok);
    }
    out
}

/// Returns `true` for any Unicode CJK Unified Ideograph across BMP and Extensions A–J,
/// CJK Compatibility Ideographs, and `〇` (`U+3007`).
pub fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3007            // 〇 (IDEOGRAPHIC NUMBER ZERO)
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs (BMP)
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x2A6DF // Extension B
        | 0x2A700..=0x2B73F // Extension C
        | 0x2B740..=0x2B81F // Extension D
        | 0x2B820..=0x2CEAF // Extension E
        | 0x2CEB0..=0x2EBEF // Extension F
        | 0x2EBF0..=0x2EE5F // Extension I
        | 0x2F800..=0x2FA1F // CJK Compatibility Ideographs Supplement
        | 0x30000..=0x3134F // Extension G (includes 𰻞 U+30EDE, 𰻝 U+30EDD)
        | 0x31350..=0x323AF // Extension H
        | 0x323B0..=0x3347F // Extension J
    )
}

fn parse_unicode_hex_query(lower: &str) -> Option<char> {
    let hex = lower.strip_prefix('u')?;
    if !(4..=6).contains(&hex.len()) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let cp = u32::from_str_radix(hex, 16).ok()?;
    let ch = char::from_u32(cp)?;
    if ch.is_control() {
        return None;
    }
    Some(ch)
}

fn aggregate_lang(langs: &[TokenLang]) -> TokenLang {
    let has_zh = langs.contains(&TokenLang::Chinese);
    let has_en = langs.contains(&TokenLang::English);
    match (has_zh, has_en) {
        (true, true) => TokenLang::Mixed,
        (true, false) => TokenLang::Chinese,
        (false, true) => TokenLang::English,
        (false, false) => TokenLang::Chinese,
    }
}

pub fn classify_text_lang(text: &str) -> TokenLang {
    let has_zh = text.chars().any(is_cjk);
    let has_en = text.chars().any(|c| c.is_ascii_alphabetic());
    match (has_zh, has_en) {
        (true, true) => TokenLang::Mixed,
        (false, true) => TokenLang::English,
        _ => TokenLang::Chinese,
    }
}

fn preserve_case_if_needed(raw: &str, dict_word: &str) -> String {
    if raw.bytes().any(|b| b.is_ascii_uppercase()) {
        if raw.len() == dict_word.len() {
            raw.to_string()
        } else {
            // Preserve leading capital if user typed capitalized prefix (`Hello`)
            let mut chars = dict_word.chars();
            match chars.next() {
                Some(first) if raw.starts_with(|c: char| c.is_ascii_uppercase()) => {
                    format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
                }
                _ => dict_word.to_string(),
            }
        }
    } else {
        dict_word.to_string()
    }
}

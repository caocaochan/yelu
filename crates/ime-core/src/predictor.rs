//! Proactive Post-Commit Auto-Prediction (Auto-联想).
//!
//! Unlike Microsoft Pinyin (which only converts what you actively type), this module
//! automatically surfaces high-confidence next words and short multi-word continuations
//! right after any commit—with configurable sensitivity, per-app overrides, `Tab` chaining,
//! and first-letter filtering when the user starts typing instead.

use std::collections::HashMap;

use crate::lattice::{classify_text_lang, join_tokens, TokenLang};
use crate::lm::LanguageModel;
use crate::memory::{AppContext, PersonalMemory};
use crate::pinyin::syllable_first_char;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredictionSensitivity {
    Off,
    Conservative,
    Balanced,
    Aggressive,
}

impl PredictionSensitivity {
    /// Minimum calibrated probability in `[0, 1]` required for auto-popup.
    pub fn min_confidence(self) -> f32 {
        match self {
            PredictionSensitivity::Off => 1.1,
            PredictionSensitivity::Conservative => 0.28,
            PredictionSensitivity::Balanced => 0.17,
            PredictionSensitivity::Aggressive => 0.10,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredictionStyle {
    /// Distinct "Next / 联想" candidate strip without inline ghost preview.
    CandidateStrip,
    /// Inline ghost preview for #1 + candidate strip for #1..#5.
    InlineGhostAndStrip,
}

#[derive(Debug, Clone)]
pub struct PredictionConfig {
    pub enabled: bool,
    pub sensitivity: PredictionSensitivity,
    pub style: PredictionStyle,
    pub max_suggestions: usize,
    pub enable_phrase_rollout: bool,
    pub smart_spacing: bool,
    pub per_app_override: HashMap<AppContext, bool>,
}

impl Default for PredictionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sensitivity: PredictionSensitivity::Balanced,
            style: PredictionStyle::InlineGhostAndStrip,
            max_suggestions: 5,
            enable_phrase_rollout: true,
            smart_spacing: true,
            per_app_override: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProactivePrediction {
    pub text: String,
    pub tokens: Vec<String>,
    pub score: f32,
    /// Calibrated confidence in `(0.0, 1.0]`.
    pub confidence: f32,
    pub lang: TokenLang,
}

#[derive(Debug, Clone, Default)]
pub struct ProactivePredictor;

impl ProactivePredictor {
    pub fn is_active_for(&self, cfg: &PredictionConfig, app: AppContext, is_password: bool) -> bool {
        if is_password || cfg.sensitivity == PredictionSensitivity::Off {
            return false;
        }
        if let Some(&override_val) = cfg.per_app_override.get(&app) {
            return override_val;
        }
        cfg.enabled
    }

    /// Generate proactive post-commit next-word and multi-word phrase predictions.
    pub fn predict<M: LanguageModel>(
        &self,
        left_context: &[String],
        app: AppContext,
        is_password: bool,
        lm: &M,
        memory: &PersonalMemory,
        cfg: &PredictionConfig,
    ) -> Vec<ProactivePrediction> {
        self.predict_with_chaining(left_context, app, is_password, lm, memory, cfg, false)
    }

    /// Generate proactive post-commit predictions; when `is_chained` is `true` (the user just
    /// accepted a suggestion and wants the next word based on the updated sentence), keep
    /// surfacing top continuations even on open-ended contexts like `我们的` or `一个`.
    pub fn predict_with_chaining<M: LanguageModel>(
        &self,
        left_context: &[String],
        app: AppContext,
        is_password: bool,
        lm: &M,
        memory: &PersonalMemory,
        cfg: &PredictionConfig,
        is_chained: bool,
    ) -> Vec<ProactivePrediction> {
        if !self.is_active_for(cfg, app, is_password) || left_context.is_empty() {
            return Vec::new();
        }

        let prev1 = left_context.last().map(|s| s.as_str());
        let prev2 = if left_context.len() >= 2 {
            Some(left_context[left_context.len() - 2].as_str())
        } else {
            None
        };

        // Suppress right after terminal punctuation.
        if let Some(p1) = prev1 {
            if matches!(p1, "。" | "！" | "？" | "." | "!" | "?") {
                return Vec::new();
            }
        }

        // English does NOT need proactive prediction: if the recent context has no Chinese
        // characters at all (pure English typing), stay completely quiet!
        // (Mixed Chinese+English like `这个 bug` still has Chinese in recent context, so it
        // smoothly predicts Chinese continuations like `怎么` / `已经`!)
        let recent_has_chinese = left_context
            .iter()
            .rev()
            .take(4)
            .any(|tok| classify_text_lang(tok) != TokenLang::English);
        if !recent_has_chinese {
            return Vec::new();
        }

        let ctx_vec = lm.embed_context(prev2, prev1);
        let static_preds = lm.predict_next_for_app(app, left_context, cfg.max_suggestions * 3);
        let personal_preds = memory.predict_next(prev2, prev1, &ctx_vec, app, cfg.max_suggestions * 3);

        // Strictly Chinese-only proactive predictions (never suggest English next words).
        let is_chinese_pred = |w: &str| classify_text_lang(w) == TokenLang::Chinese;

        let mut merged: HashMap<String, f32> = HashMap::new();
        for (w, lp) in static_preds {
            if is_chinese_pred(&w)
                && !memory.is_banned(&w)
                && !creates_repetition_cycle(left_context, std::slice::from_ref(&w))
            {
                merged.insert(w, lp);
            }
        }
        for (w, score) in personal_preds {
            if is_chinese_pred(&w)
                && !memory.is_banned(&w)
                && !creates_repetition_cycle(left_context, std::slice::from_ref(&w))
            {
                merged
                    .entry(w)
                    .and_modify(|s| *s = (*s + score + 2.6).max(score + 0.5))
                    .or_insert(score + 0.35);
            }
        }

        // Apply personal context scoring, recency repetition penalty, and a mild utility penalty
        // on standalone 1-char function particles so Auto-联想 prioritizes informative multi-char
        // Chinese continuations (`晚上`, `明天`, `可以`, `问题`) over bare `的`/`是`/`在`/`了`.
        for (w, s) in &mut merged {
            *s += memory.score_candidate(prev2, prev1, w, app) * 0.4;
            if appeared_recently(left_context, w, 6) {
                *s -= 1.8;
            }
            if w.chars().count() == 1
                && matches!(
                    w.as_str(),
                    "的" | "了" | "是" | "在" | "有" | "和" | "也" | "都" | "就" | "不"
                        | "我" | "你" | "他" | "她" | "要" | "着" | "过" | "吗" | "呢" | "吧"
                )
            {
                *s -= 0.85;
            }
        }

        if merged.is_empty() {
            return Vec::new();
        }

        // Optional 2-step Chinese phrase rollout: if a top next-word has a strong Chinese
        // continuation, offer the 2-token Chinese phrase alongside single-word options!
        let mut candidates: Vec<(String, Vec<String>, f32)> = merged
            .iter()
            .map(|(w, &s)| (w.clone(), vec![w.clone()], s))
            .collect();
        candidates.sort_by(|a, b| b.2.total_cmp(&a.2));

        if cfg.enable_phrase_rollout {
            let top_seeds: Vec<(String, f32)> = candidates
                .iter()
                .take(2)
                .map(|(w, _, s)| (w.clone(), *s))
                .collect();

            for (first_w, first_score) in top_seeds {
                let mut extended_ctx = left_context.to_vec();
                extended_ctx.push(first_w.clone());
                let next_static = lm.predict_next_for_app(app, &extended_ctx, 3);
                let next_vec = lm.embed_context(prev1, Some(&first_w));
                let next_pers = memory.predict_next(prev1, Some(&first_w), &next_vec, app, 3);

                let best_second = next_pers
                    .into_iter()
                    .chain(next_static)
                    .filter(|(w, _)| {
                        is_chinese_pred(w)
                            && !memory.is_banned(w)
                            && w != &first_w
                            // Never glue bare function words onto rollouts (prevents `的是`, `一个是`, `的在`)
                            && !matches!(
                                w.as_str(),
                                "的" | "了" | "是" | "在" | "有" | "和" | "也" | "都" | "就" | "不"
                            )
                            && !creates_repetition_cycle(left_context, &[first_w.clone(), w.clone()])
                    })
                    .max_by(|a, b| a.1.total_cmp(&b.1));

                if let Some((second_w, second_score)) = best_second {
                    if second_score > -0.75 {
                        let toks = vec![first_w.clone(), second_w];
                        let phrase = join_tokens(&toks, cfg.smart_spacing);
                        if !candidates.iter().any(|(t, _, _)| t == &phrase) {
                            // Keep the clean single word ahead unless the phrase is strongly reinforced.
                            let phrase_score = first_score - 0.15;
                            candidates.push((phrase, toks, phrase_score));
                        }
                    }
                }
            }
        }

        candidates.sort_by(|a, b| b.2.total_cmp(&a.2));
        candidates.truncate(cfg.max_suggestions);

        // Compute calibrated softmax confidences.
        let max_s = candidates[0].2;
        let exps: Vec<f32> = candidates.iter().map(|c| (c.2 - max_s).exp()).collect();
        // Implicit "other / unseen continuation" mass calibrated for 16K-vocab log-probs
        // so open-ended contexts (`我们的` -> 生活/工作/产品/时间) still surface cleanly
        // while genuinely uncertain contexts stay quiet.
        let other_mass = (-3.8 - max_s).exp().clamp(0.15, 2.8);
        let denom: f32 = exps.iter().sum::<f32>() + other_mass;

        let base_min_conf = cfg.sensitivity.min_confidence();
        let top_min_conf = if is_chained {
            base_min_conf * 0.30
        } else {
            base_min_conf
        };
        let mut results = Vec::new();
        for ((text, tokens, score), e) in candidates.into_iter().zip(exps) {
            let conf = e / denom;
            // Gate #1 strictly by `top_min_conf` (gentler when actively chaining after accepting a
            // suggestion), and once triggered keep up to `max_suggestions` plausible #2..#5 options.
            let keep = if results.is_empty() {
                conf >= top_min_conf || (is_chained && score >= -6.5)
            } else {
                conf >= base_min_conf * 0.20 || score >= -4.8 || (is_chained && score >= -6.5)
            };
            if keep {
                let lang = classify_text_lang(&text);
                results.push(ProactivePrediction {
                    text,
                    tokens,
                    score,
                    confidence: conf,
                    lang,
                });
            }
        }

        // Gate the whole popup by top-1 confidence so weak unprompted contexts stay quiet.
        if results
            .first()
            .map_or(true, |top| top.confidence < top_min_conf && !(is_chained && top.score >= -6.5))
        {
            return Vec::new();
        }
        results
    }

    /// Filter active predictions when the user starts typing 1–2 letters instead of pressing Tab.
    /// Matches English prefix directly (e.g., `b` -> `bug`) or matches known Chinese words via
    /// pinyin prefix lookup.
    pub fn filter_for_typed_prefix(
        predictions: &[ProactivePrediction],
        typed_prefix: &str,
        zh_prefix_matches: &[String],
    ) -> Vec<(String, f32)> {
        let lower = typed_prefix.to_ascii_lowercase();
        let mut out = Vec::new();
        for pred in predictions {
            let en_match = pred.text.to_ascii_lowercase().starts_with(&lower);
            let zh_match = zh_prefix_matches.iter().any(|m| pred.text.starts_with(m.as_str()));
            if en_match || zh_match {
                out.push((pred.text.clone(), pred.score));
            }
        }
        out
    }
}

/// Helper to check whether a pinyin string matches an ASCII first-letter query.
pub fn pinyin_matches_first_char(pinyin: &str, ch: char) -> bool {
    syllable_first_char(pinyin) == Some(ch.to_ascii_lowercase())
}

/// Hard anti-loop guard: blocks immediate 1-gram repeats (`觉得 -> 觉得`), any repeated
/// 2-gram cycle in the recent 12-token window (`你 觉得 你 -> 觉得`), or repeating any
/// token that already appeared >= 2 times in the last 10 tokens.
fn creates_repetition_cycle(left_context: &[String], cand_tokens: &[String]) -> bool {
    if cand_tokens.is_empty() {
        return true;
    }
    let Some(prev1) = left_context.last() else {
        return false;
    };
    let c0 = &cand_tokens[0];

    // 1. Never immediately repeat the exact previous token or its trailing character (e.g. 我刚 -> 刚)
    if c0 == prev1 || (c0.chars().count() == 1 && prev1.ends_with(c0.as_str())) {
        return true;
    }

    // Check recent sliding window (last 12 tokens)
    let win_start = left_context.len().saturating_sub(12);
    let recent = &left_context[win_start..];

    // 2. Block if (prev1, c0) already occurred in recent context -> prevents A B A B loops!
    for pair in recent.windows(2) {
        if &pair[0] == prev1 && &pair[1] == c0 {
            return true;
        }
    }

    // 3. Block if c0 already appeared >= 2 times in the last 10 tokens
    let freq_start = left_context.len().saturating_sub(10);
    let count_c0 = left_context[freq_start..].iter().filter(|t| *t == c0).count();
    if count_c0 >= 2 {
        return true;
    }

    // 4. For 2-token phrase rollouts [c0, c1], also check (c0, c1) against recent window,
    //    multi-char repeats, and joined-context substrings (prevents `你 怎么` -> `知道 你怎么`).
    if cand_tokens.len() >= 2 {
        let c1 = &cand_tokens[1];
        if c1 == c0 || c1 == prev1 {
            return true;
        }
        if c1.chars().count() >= 2 {
            let recent_joined: String = recent.iter().map(|s| s.as_str()).collect();
            if recent_joined.contains(c1.as_str()) {
                return true;
            }
        }
        for pair in recent.windows(2) {
            if &pair[0] == c0 && &pair[1] == c1 {
                return true;
            }
        }
        let count_c1 = left_context[freq_start..].iter().filter(|t| *t == c1).count();
        if count_c1 >= 2 {
            return true;
        }
    }

    false
}

fn appeared_recently(left_context: &[String], tok: &str, window: usize) -> bool {
    left_context.iter().rev().take(window).any(|t| t == tok)
}

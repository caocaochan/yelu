//! Language model abstraction for the fast statistical N-gram baseline (Phase 1),
//! the pure-Rust INT8 tiny neural LM (Phase 2), and `HybridLm` combining both.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use crate::memory::AppContext;
use crate::neural::{ForwardScratch, Int8NeuralLm, KvCache};

/// Compact INT8 context embedding dimension used by the continuous kNN neural cache.
pub const CONTEXT_EMBED_DIM: usize = 64;

/// Core language model interface used by the joint bilingual lattice and proactive predictor.
pub trait LanguageModel {
    /// Conditional log-probability `log P(word | prev2, prev1)` for the fast Stage-1 beam search.
    fn score_next(&self, prev2: Option<&str>, prev1: Option<&str>, word: &str) -> f32;

    /// Returns `true` when Stage-2 neural reranking returns calibrated sequence log-probabilities.
    fn has_neural_rerank(&self) -> bool {
        false
    }

    /// Optional Stage-2 neural rerank bonus for a complete candidate token sequence.
    fn rerank_sequence(&self, _left_context: &[String], _tokens: &[String]) -> f32 {
        0.0
    }

    /// Stage-2 batch reranking over multiple candidate token sequences sharing the same
    /// `left_context` (prefills `left_context` ONCE instead of per-candidate!).
    fn rerank_batch(&self, left_context: &[String], candidates: &[&[String]]) -> Vec<f32> {
        candidates
            .iter()
            .map(|toks| self.rerank_sequence(left_context, toks))
            .collect()
    }

    /// App-aware Stage-2 batch reranking (injects `<CHAT>` / `<CODE>` / `<GENERAL>` domain tag).
    fn rerank_batch_for_app(
        &self,
        _app: AppContext,
        left_context: &[String],
        candidates: &[&[String]],
    ) -> Vec<f32> {
        self.rerank_batch(left_context, candidates)
    }

    /// Top-K probable next tokens/phrases given `(prev2, prev1)`, returning `(word, log_prob)`.
    fn predict_next(&self, prev2: Option<&str>, prev1: Option<&str>, limit: usize) -> Vec<(String, f32)>;

    /// Top-K probable next tokens/phrases given the full recent `left_context` (up to 12+ tokens).
    /// Neural LMs use the entire window; statistical N-gram LMs default to `(prev2, prev1)`.
    fn predict_next_with_context(&self, left_context: &[String], limit: usize) -> Vec<(String, f32)> {
        let prev1 = left_context.last().map(|s| s.as_str());
        let prev2 = if left_context.len() >= 2 {
            Some(left_context[left_context.len() - 2].as_str())
        } else {
            None
        };
        self.predict_next(prev2, prev1, limit)
    }

    /// App-aware full-context next-word prediction (injects `<CHAT>` / `<CODE>` / `<GENERAL>` tag).
    fn predict_next_for_app(
        &self,
        _app: AppContext,
        left_context: &[String],
        limit: usize,
    ) -> Vec<(String, f32)> {
        self.predict_next_with_context(left_context, limit)
    }

    /// Produce a compact INT8 hidden/context vector for the kNN neural cache.
    fn embed_context(&self, prev2: Option<&str>, prev1: Option<&str>) -> [i8; CONTEXT_EMBED_DIM];
}

/// Fast in-memory Bigram + Trigram language model with backoff and pre-indexed
/// next-word prediction lists (< 1 microsecond, ZERO heap allocations per `score_next`!).
#[derive(Debug, Default, Clone)]
pub struct StaticNgramLm {
    bigrams: HashMap<String, Vec<(String, f32)>>,
    trigrams: HashMap<String, Vec<(String, f32)>>,
    bigram_score: HashMap<String, HashMap<String, f32>>,
    trigram_score: HashMap<String, HashMap<String, HashMap<String, f32>>>,
}

impl StaticNgramLm {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_bigram(&mut self, prev1: &str, next: &str, log_prob: f32) {
        self.bigram_score
            .entry(prev1.to_string())
            .or_default()
            .insert(next.to_string(), log_prob);
        let list = self.bigrams.entry(prev1.to_string()).or_default();
        upsert_sorted(list, next, log_prob, 24);
    }

    pub fn insert_trigram(&mut self, prev2: &str, prev1: &str, next: &str, log_prob: f32) {
        self.trigram_score
            .entry(prev2.to_string())
            .or_default()
            .entry(prev1.to_string())
            .or_default()
            .insert(next.to_string(), log_prob);
        let key = format!("{prev2}\x1f{prev1}");
        let list = self.trigrams.entry(key).or_default();
        upsert_sorted(list, next, log_prob, 16);
    }

    /// Fast bulk loaders used by `load_binary_dict`: accumulate unsorted, then call
    /// `finalize_bulk()` once to sort & truncate every bucket in a single pass.
    pub fn reserve_bulk(&mut self, bigrams: usize, trigrams: usize) {
        self.bigram_score.reserve((bigrams / 4).max(64));
        self.trigram_score.reserve((trigrams / 8).max(16));
    }

    pub fn insert_bigram_bulk(&mut self, prev1: String, next: String, log_prob: f32) {
        let p1_clone = prev1.clone();
        let next_clone = next.clone();
        self.bigram_score
            .entry(prev1)
            .or_default()
            .insert(next, log_prob);
        self.bigrams
            .entry(p1_clone)
            .or_default()
            .push((next_clone, log_prob));
    }

    pub fn insert_trigram_bulk(&mut self, prev2: String, prev1: String, next: String, log_prob: f32) {
        let key = format!("{prev2}\x1f{prev1}");
        let next_clone = next.clone();
        self.trigram_score
            .entry(prev2)
            .or_default()
            .entry(prev1)
            .or_default()
            .insert(next, log_prob);
        self.trigrams
            .entry(key)
            .or_default()
            .push((next_clone, log_prob));
    }

    pub fn finalize_bulk(&mut self) {
        for list in self.bigrams.values_mut() {
            dedup_sort_truncate_pairs(list, 24);
        }
        for list in self.trigrams.values_mut() {
            dedup_sort_truncate_pairs(list, 16);
        }
    }

    pub fn bigram_count(&self) -> usize {
        self.bigram_score.values().map(|m| m.len()).sum()
    }

    pub fn trigram_count(&self) -> usize {
        self.trigram_score
            .values()
            .flat_map(|m| m.values())
            .map(|m| m.len())
            .sum()
    }

    pub fn iter_bigrams(&self) -> impl Iterator<Item = ((&str, &str), f32)> {
        self.bigram_score
            .iter()
            .flat_map(|(p1, m)| m.iter().map(move |(n, &lp)| ((p1.as_str(), n.as_str()), lp)))
    }

    pub fn iter_trigrams(&self) -> impl Iterator<Item = ((&str, &str, &str), f32)> {
        self.trigram_score.iter().flat_map(|(p2, m1)| {
            m1.iter().flat_map(move |(p1, m2)| {
                m2.iter()
                    .map(move |(n, &lp)| ((p2.as_str(), p1.as_str(), n.as_str()), lp))
            })
        })
    }
}

impl LanguageModel for StaticNgramLm {
    fn score_next(&self, prev2: Option<&str>, prev1: Option<&str>, word: &str) -> f32 {
        // Keep the unseen backoff baseline at -3.2 so token-count and ZH/EN calibration
        // remain exact, while guaranteeing EVERY observed bigram/trigram scores strictly
        // HIGHER than an unseen pair (ZERO heap allocations per lookup!).
        const BACKOFF: f32 = -3.2;
        if let (Some(p2), Some(p1)) = (prev2, prev1) {
            if let Some(&lp) = self
                .trigram_score
                .get(p2)
                .and_then(|m| m.get(p1))
                .and_then(|m| m.get(word))
            {
                let lift = ((lp + 8.6) / 8.6).clamp(0.12, 1.0) * 4.2;
                return BACKOFF + lift;
            }
        }
        if let Some(p1) = prev1 {
            if let Some(&lp) = self.bigram_score.get(p1).and_then(|m| m.get(word)) {
                let lift = ((lp + 8.6) / 8.6).clamp(0.06, 1.0) * 3.4;
                return BACKOFF + lift;
            }
        }
        BACKOFF
    }

    fn predict_next(&self, prev2: Option<&str>, prev1: Option<&str>, limit: usize) -> Vec<(String, f32)> {
        let mut merged: HashMap<String, f32> = HashMap::new();

        if let (Some(p2), Some(p1)) = (prev2, prev1) {
            let key = format!("{p2}\x1f{p1}");
            if let Some(list) = self.trigrams.get(&key) {
                for (w, lp) in list {
                    merged.insert(w.clone(), *lp + 0.85);
                }
            }
        }

        if let Some(p1) = prev1 {
            if let Some(list) = self.bigrams.get(p1) {
                for (w, lp) in list {
                    merged
                        .entry(w.clone())
                        .and_modify(|s| *s = s.max(*lp))
                        .or_insert(*lp);
                }
            }
        }

        let mut out: Vec<(String, f32)> = merged.into_iter().collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out.truncate(limit);
        out
    }

    fn embed_context(&self, prev2: Option<&str>, prev1: Option<&str>) -> [i8; CONTEXT_EMBED_DIM] {
        let mut acc = [0.0f32; CONTEXT_EMBED_DIM];
        if let Some(p1) = prev1 {
            accumulate_hash_features(p1, 1.0, &mut acc);
        }
        if let Some(p2) = prev2 {
            accumulate_hash_features(p2, 0.55, &mut acc);
        }
        let norm = acc.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
        let mut out = [0i8; CONTEXT_EMBED_DIM];
        for (dst, &v) in out.iter_mut().zip(acc.iter()) {
            *dst = ((v / norm) * 120.0).round().clamp(-127.0, 127.0) as i8;
        }
        out
    }
}

/// Hybrid LM combining fast `StaticNgramLm` (Stage-1 beam search) with an optional loaded
/// `.imelm` INT8 neural model (Stage-2 top-K reranking + Chinese-only proactive prediction +
/// real hidden states for Layer 3 kNN personal memory).
#[derive(Debug, Clone)]
pub struct HybridLm {
    pub ngram: StaticNgramLm,
    pub neural: Option<Int8NeuralLm>,
    /// Blend weight in `[0.0, 1.0]` for the neural model when loaded (default `0.72`).
    pub neural_weight: f32,
    /// Small LRU-like cache of `(app, tokens) -> hidden` to eliminate redundant forward passes.
    cached_states: RefCell<Vec<CachedHidden>>,
    /// Reusable KV-cache + forward scratchpad eliminating per-keystroke heap allocations.
    runtime_scratch: RefCell<Option<(KvCache, ForwardScratch)>>,
    /// Cached prefilled `left_context` KV-cache reused across keystrokes AND 2-step proactive
    /// phrase rollouts (cuts per-keystroke Transformer work by ~50–70%!).
    prefill_cache: RefCell<Option<PrefilledContext>>,
}

#[derive(Debug, Clone)]
struct PrefilledContext {
    seq_ids: Vec<usize>,
    cache: KvCache,
    hidden: Vec<f32>,
    root_log_z: Option<f32>,
}

#[derive(Debug, Clone)]
struct CachedHidden {
    app: AppContext,
    key: Vec<String>,
    hidden: Vec<f32>,
}

fn domain_tag_id(model: &Int8NeuralLm, app: AppContext) -> Option<usize> {
    let tag = match app {
        AppContext::Chat => "<APP_CHAT>",
        AppContext::Code => "<APP_CODE>",
        AppContext::Document => {
            if model.app_doc_trained {
                "<APP_DOC>"
            } else {
                "<APP_GEN>"
            }
        }
        AppContext::General => "<APP_GEN>",
    };
    model.lookup_token(tag)
}

/// Merge adjacent pure-CJK lattice tokens into contiguous Chinese spans before greedy
/// longest-match tokenization so `["我", "想", "吃", "鱼"]` -> `["我想", "吃", "鱼"]`,
/// matching `jieba` + `SPOKEN_CORE_PHRASES` used during Transformer training!
fn tokenize_sequence_into_ids(model: &Int8NeuralLm, tokens: &[String], out: &mut Vec<usize>) {
    let mut cjk_run = String::new();
    for tok in tokens {
        if !tok.is_empty() && tok.chars().all(crate::lattice::is_cjk) {
            cjk_run.push_str(tok);
        } else {
            if !cjk_run.is_empty() {
                tokenize_into_ids(model, &cjk_run, out);
                cjk_run.clear();
            }
            tokenize_into_ids(model, tok, out);
        }
    }
    if !cjk_run.is_empty() {
        tokenize_into_ids(model, &cjk_run, out);
    }
}

/// Exact shortest-path Viterbi DP tokenizer matching `jieba` + `SPOKEN_CORE_PHRASES` used
/// during Transformer training (`trainer/prepare_data_v3.py`): minimizes token count, prefers
/// cohesive 3–4 char phrases (`你在哪里` -> `["你", "在哪里"]` instead of greedy `["你在", "哪里"]`),
/// and breaks ties by descending vocabulary frequency.
fn tokenize_into_ids(model: &Int8NeuralLm, text: &str, out: &mut Vec<usize>) {
    if text.is_empty() {
        return;
    }
    if let Some(id) = model.lookup_token(text) {
        out.push(id);
        return;
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.iter().any(|&c| crate::lattice::is_cjk(c)) {
        let n = chars.len();
        // DP over character positions `0..=n`: `(best_score, prev_pos, tok_id)`.
        let mut dp: Vec<(f32, usize, usize)> = vec![(f32::NEG_INFINITY, 0, model.unk_id); n + 1];
        dp[0] = (0.0, 0, 0);
        let mut span = String::with_capacity(16);
        for i in 0..n {
            let base = dp[i].0;
            if !base.is_finite() {
                continue;
            }
            let max_l = (n - i).min(4);
            let mut matched_any = false;
            for l in 1..=max_l {
                span.clear();
                for &ch in &chars[i..i + l] {
                    span.push(ch);
                }
                if let Some(id) = model.lookup_token(&span) {
                    matched_any = true;
                    // Minimize token count (-10 per token), prefer cohesive longer phrases (+0.25 * l^2),
                    // and break ties by higher training frequency (lower vocab index).
                    let step = -10.0 + ((l * l) as f32) * 0.25 - (id as f32) * 1e-5;
                    let cand = base + step;
                    if cand > dp[i + l].0 {
                        dp[i + l] = (cand, i, id);
                    }
                }
            }
            if !matched_any {
                let cand = base - 25.0;
                if cand > dp[i + 1].0 {
                    dp[i + 1] = (cand, i, model.unk_id);
                }
            }
        }
        // Backtrack token IDs in forward order.
        let mut rev_ids = Vec::with_capacity(n);
        let mut cur = n;
        while cur > 0 {
            let (_, prev, id) = dp[cur];
            rev_ids.push(id);
            cur = prev;
        }
        for &id in rev_ids.iter().rev() {
            out.push(id);
        }
        return;
    }
    let lower = text.to_ascii_lowercase();
    out.push(model.lookup_token(&lower).unwrap_or(model.unk_id));
}

impl Default for HybridLm {
    fn default() -> Self {
        Self::new(StaticNgramLm::new())
    }
}

impl HybridLm {
    pub fn new(ngram: StaticNgramLm) -> Self {
        Self {
            ngram,
            neural: None,
            neural_weight: 0.72,
            cached_states: RefCell::new(Vec::with_capacity(16)),
            runtime_scratch: RefCell::new(None),
            prefill_cache: RefCell::new(None),
        }
    }

    pub fn load_neural_model(&mut self, path: &Path) -> std::io::Result<()> {
        let model = Int8NeuralLm::load_from_file(path)?;
        self.set_neural_model(model);
        Ok(())
    }

    pub fn set_neural_model(&mut self, model: Int8NeuralLm) {
        let cache = KvCache::new(&model.config);
        let scratch = ForwardScratch::new(&model.config);
        self.neural = Some(model);
        self.cached_states.borrow_mut().clear();
        *self.prefill_cache.borrow_mut() = None;
        *self.runtime_scratch.borrow_mut() = Some((cache, scratch));
    }

    pub fn has_neural(&self) -> bool {
        self.neural.is_some()
    }

    /// Prefill `seq_ids` into `(cache, scratch)` by reusing the longest matching prefix from
    /// `self.prefill_cache`, avoiding redundant Transformer passes on unchanged `left_context`
    /// and 1-token proactive rollout extensions!
    fn prefill_seq_with_prefix_cache(
        &self,
        model: &Int8NeuralLm,
        seq_ids: &[usize],
        cache: &mut KvCache,
        scratch: &mut ForwardScratch,
        update_cache: bool,
    ) -> Option<f32> {
        let mut lcp = 0usize;
        {
            let pc_guard = self.prefill_cache.borrow();
            if let Some(ref pc) = *pc_guard {
                let max_l = seq_ids.len().min(pc.seq_ids.len()).min(pc.cache.pos);
                while lcp < max_l && seq_ids[lcp] == pc.seq_ids[lcp] {
                    lcp += 1;
                }
                if lcp == seq_ids.len() && lcp == pc.seq_ids.len() && pc.hidden.len() == scratch.xb.len() {
                    cache.copy_prefix_from(&pc.cache, lcp);
                    scratch.xb.copy_from_slice(&pc.hidden);
                    return pc.root_log_z;
                }
                if lcp > 0 {
                    cache.copy_prefix_from(&pc.cache, lcp);
                } else {
                    cache.clear();
                }
            } else {
                cache.clear();
            }
        }
        for &id in &seq_ids[lcp..] {
            let _ = model.forward_step_with_scratch(id, cache, scratch);
        }
        if update_cache {
            let mut pc_guard = self.prefill_cache.borrow_mut();
            let pc = pc_guard.get_or_insert_with(|| PrefilledContext {
                seq_ids: Vec::with_capacity(seq_ids.len()),
                cache: KvCache::new(&model.config),
                hidden: vec![0.0f32; model.config.d_model],
                root_log_z: None,
            });
            pc.seq_ids.clear();
            pc.seq_ids.extend_from_slice(seq_ids);
            pc.cache.copy_prefix_from(cache, cache.pos);
            pc.hidden.copy_from_slice(&scratch.xb);
            pc.root_log_z = None;
        }
        None
    }

    fn get_or_compute_hidden_slice(&self, app: AppContext, tokens: &[String]) -> Option<Vec<f32>> {
        let model = self.neural.as_ref()?;
        let start = tokens.len().saturating_sub(16);
        let window = &tokens[start..];
        {
            let guard = self.cached_states.borrow();
            if let Some(c) = guard
                .iter()
                .find(|c| c.app == app && c.key.as_slice() == window)
            {
                return Some(c.hidden.clone());
            }
        }
        let mut ids = Vec::with_capacity(window.len() * 2);
        tokenize_sequence_into_ids(model, window, &mut ids);
        let id_start = ids.len().saturating_sub(24);
        let mut seq_ids = Vec::with_capacity(2 + ids.len() - id_start);
        seq_ids.push(model.bos_id);
        if let Some(tag_id) = domain_tag_id(model, app) {
            seq_ids.push(tag_id);
        }
        seq_ids.extend_from_slice(&ids[id_start..]);

        let h = {
            let mut rt_guard = self.runtime_scratch.borrow_mut();
            let (cache, scratch) = rt_guard.get_or_insert_with(|| {
                (KvCache::new(&model.config), ForwardScratch::new(&model.config))
            });
            // Keep prefill cache anchored to base context (don't clobber base prefix during 1-step rollouts
            // if the current cache is already a direct prefix of `seq_ids`!).
            let is_rollout_ext = {
                let pc = self.prefill_cache.borrow();
                pc.as_ref().is_some_and(|p| {
                    p.seq_ids.len() < seq_ids.len() && seq_ids.starts_with(&p.seq_ids)
                })
            };
            self.prefill_seq_with_prefix_cache(model, &seq_ids, cache, scratch, !is_rollout_ext);
            scratch.xb.clone()
        };
        let mut guard = self.cached_states.borrow_mut();
        if guard.len() >= 16 {
            guard.remove(0);
        }
        guard.push(CachedHidden {
            app,
            key: window.to_vec(),
            hidden: h.clone(),
        });
        Some(h)
    }

    fn get_or_compute_hidden(&self, prev2: Option<&str>, prev1: Option<&str>) -> Option<Vec<f32>> {
        let mut key = Vec::with_capacity(2);
        if let Some(p2) = prev2 {
            key.push(p2.to_string());
        }
        if let Some(p1) = prev1 {
            key.push(p1.to_string());
        }
        self.get_or_compute_hidden_slice(AppContext::General, &key)
    }

    /// Build a reusable KV-cache seeded with `<BOS>`, the active domain tag, and up-to-12 context tokens.
    fn prefill_context_cache(&self, app: AppContext, left_context: &[String]) -> Option<(KvCache, Vec<f32>)> {
        let model = self.neural.as_ref()?;
        let mut cache = KvCache::new(&model.config);
        let mut h = model.forward_step(model.bos_id, &mut cache);
        if let Some(tag_id) = domain_tag_id(model, app) {
            h = model.forward_step(tag_id, &mut cache);
        }
        let start = left_context.len().saturating_sub(12);
        let mut ids = Vec::with_capacity(20);
        for tok in &left_context[start..] {
            tokenize_into_ids(model, tok, &mut ids);
        }
        let id_start = ids.len().saturating_sub(16);
        for &id in &ids[id_start..] {
            h = model.forward_step(id, &mut cache);
        }
        Some((cache, h))
    }
}

impl LanguageModel for HybridLm {
    /// Stage-1 beam search always uses ultra-fast O(1) N-gram scoring (microseconds!).
    /// Neural scoring is applied cleanly in Stage-2 `rerank_sequence` over the top-K candidates.
    fn score_next(&self, prev2: Option<&str>, prev1: Option<&str>, word: &str) -> f32 {
        self.ngram.score_next(prev2, prev1, word)
    }

    fn has_neural_rerank(&self) -> bool {
        self.neural.is_some()
    }

    fn rerank_sequence(&self, left_context: &[String], tokens: &[String]) -> f32 {
        let Some(model) = &self.neural else {
            return 0.0;
        };
        if tokens.is_empty() {
            return 0.0;
        }
        // Fast single-step scoring when `tokens` is 1 token (reuses cached context hidden state!).
        let prev1 = left_context.last().map(|s| s.as_str());
        let prev2 = if left_context.len() >= 2 {
            Some(left_context[left_context.len() - 2].as_str())
        } else {
            None
        };
        if tokens.len() == 1 {
            let Some(id) = model.lookup_token(&tokens[0]) else {
                return 0.0;
            };
            let Some(h) = self.get_or_compute_hidden(prev2, prev1) else {
                return 0.0;
            };
            let logit = model.score_candidate_ids(&h, &[id])[0];
            return (logit * 0.25).clamp(-2.5, 2.5) * self.neural_weight;
        }

        // Multi-token path: prefill short context once, step through tokens, sum targeted logits.
        let Some((mut cache, mut h)) = self.prefill_context_cache(AppContext::General, left_context) else {
            return 0.0;
        };
        let mut total = 0.0f32;
        let mut scored_steps = 0usize;
        for (idx, tok) in tokens.iter().enumerate() {
            if let Some(id) = model.lookup_token(tok) {
                let logit = model.score_candidate_ids(&h, &[id])[0];
                total += (logit * 0.22).clamp(-2.5, 2.5);
                scored_steps += 1;
                if idx + 1 < tokens.len() {
                    h = model.forward_step(id, &mut cache);
                }
            } else if idx + 1 < tokens.len() {
                h = model.forward_step(model.unk_id, &mut cache);
            }
        }
        if scored_steps == 0 {
            0.0
        } else {
            (total / (scored_steps as f32).sqrt()) * self.neural_weight
        }
    }

    fn rerank_batch(&self, left_context: &[String], candidates: &[&[String]]) -> Vec<f32> {
        self.rerank_batch_for_app(AppContext::General, left_context, candidates)
    }

    fn rerank_batch_for_app(
        &self,
        app: AppContext,
        left_context: &[String],
        candidates: &[&[String]],
    ) -> Vec<f32> {
        let Some(model) = &self.neural else {
            return vec![0.0; candidates.len()];
        };
        if candidates.is_empty() {
            return Vec::new();
        }

        // Tokenize all candidates first (merging adjacent CJK runs so they match `jieba`
        // training boundaries like `我是`, `我想`, `你的`) and build a compact prefix trie so
        // we compute exact normalized sequence log-probabilities `sum_t log P(w_t | ctx, w_<t)`
        // over ONE reusable KvCache + ONE ForwardScratch!
        let max_ctx_ids = model.config.max_seq_len.saturating_sub(16).min(16);
        let mut ctx_ids = Vec::with_capacity(20);
        let start = left_context.len().saturating_sub(12);
        tokenize_sequence_into_ids(model, &left_context[start..], &mut ctx_ids);
        let ctx_slice = if ctx_ids.len() > max_ctx_ids {
            &ctx_ids[ctx_ids.len() - max_ctx_ids..]
        } else {
            &ctx_ids[..]
        };

        let mut seq_ids = Vec::with_capacity(2 + ctx_slice.len());
        seq_ids.push(model.bos_id);
        if let Some(tag_id) = domain_tag_id(model, app) {
            seq_ids.push(tag_id);
        }
        seq_ids.extend_from_slice(ctx_slice);

        let mut rt_guard = self.runtime_scratch.borrow_mut();
        let (cache, scratch) = rt_guard.get_or_insert_with(|| {
            (KvCache::new(&model.config), ForwardScratch::new(&model.config))
        });
        let cached_root_log_z = self.prefill_seq_with_prefix_cache(model, &seq_ids, cache, scratch, true);
        // Keep room in KV cache so DFS never triggers a mid-search left-shift.
        let max_depth = model
            .config
            .max_seq_len
            .saturating_sub(cache.pos + 1)
            .min(16);

        struct TrieNode {
            /// `(token_id, child_node_idx)`
            children: Vec<(usize, usize)>,
            /// Candidate indices that terminate right after reaching this node.
            ends: Vec<usize>,
        }

        let mut nodes: Vec<TrieNode> = Vec::with_capacity(candidates.len() * 4 + 1);
        nodes.push(TrieNode {
            children: Vec::new(),
            ends: Vec::new(),
        });

        let mut out = vec![0.0f32; candidates.len()];
        let mut tok_buf = Vec::with_capacity(16);

        for (cand_idx, &tokens) in candidates.iter().enumerate() {
            if tokens.is_empty() || max_depth == 0 {
                continue;
            }
            tok_buf.clear();
            tokenize_sequence_into_ids(model, tokens, &mut tok_buf);
            if tok_buf.is_empty() {
                continue;
            }
            let len = tok_buf.len().min(max_depth);
            let mut cur = 0usize;
            for &id in &tok_buf[..len] {
                if let Some(&(_, child_idx)) = nodes[cur].children.iter().find(|&&(tid, _)| tid == id) {
                    cur = child_idx;
                } else {
                    let child_idx = nodes.len();
                    nodes.push(TrieNode {
                        children: Vec::new(),
                        ends: Vec::new(),
                    });
                    nodes[cur].children.push((id, child_idx));
                    cur = child_idx;
                }
            }
            nodes[cur].ends.push(cand_idx);
        }

        // Compute root `logZ` once (or reuse from `prefill_cache`) so incremental keystrokes
        // never re-project the full vocabulary for the unchanged left context.
        let root_log_z = if nodes[0].children.is_empty() {
            0.0
        } else if let Some(lz) = cached_root_log_z {
            lz
        } else {
            let h_scale = model.quantize_hidden(&scratch.xb, &mut scratch.h_q);
            let lz = model
                .tok_embeddings
                .log_partition_q8(&scratch.h_q, h_scale, &mut scratch.logits);
            if let Some(ref mut pc) = *self.prefill_cache.borrow_mut() {
                if pc.seq_ids == seq_ids {
                    pc.root_log_z = Some(lz);
                }
            }
            lz
        };

        // Depth-first traversal over the prefix trie using exact normalized log-probabilities
        // `log P(w_t | h_t) = (h_t . e_{w_t}) - logZ(h_t)` and O(1) `cache.pos` rollback!
        fn dfs(
            model: &Int8NeuralLm,
            nodes: &[TrieNode],
            node_idx: usize,
            running_log_p: f32,
            precomputed_log_z: Option<f32>,
            cache: &mut KvCache,
            scratch: &mut ForwardScratch,
            out: &mut [f32],
        ) {
            let children = &nodes[node_idx].children;
            if children.is_empty() {
                return;
            }
            // Quantize the current hidden state ONCE for all outgoing children of this node!
            let h_scale = model.quantize_hidden(&scratch.xb, &mut scratch.h_q);
            let log_z = match precomputed_log_z {
                Some(lz) => lz,
                None => model
                    .tok_embeddings
                    .log_partition_q8(&scratch.h_q, h_scale, &mut scratch.logits),
            };
            // Score every child token BEFORE recursing (recursion will overwrite `scratch.xb`/`h_q`).
            let mut child_scores: Vec<(usize, usize, f32)> = Vec::with_capacity(children.len());
            for &(tok_id, child_idx) in children {
                let step_lp = if tok_id != model.unk_id {
                    let raw = model.tok_embeddings.dot_row_q8(tok_id, &scratch.h_q, h_scale);
                    (raw - log_z).clamp(-16.0, 0.0)
                } else {
                    -12.5
                };
                let next_lp = running_log_p + step_lp;
                for &cand_idx in &nodes[child_idx].ends {
                    out[cand_idx] = next_lp;
                }
                if !nodes[child_idx].children.is_empty() {
                    child_scores.push((tok_id, child_idx, next_lp));
                }
            }

            // Recurse into children that have further tokens using O(1) `cache.pos` rollback!
            let saved_pos = cache.pos;
            for (tok_id, child_idx, next_lp) in child_scores {
                cache.pos = saved_pos;
                let _ = model.forward_step_with_scratch(tok_id, cache, scratch);
                dfs(
                    model,
                    nodes,
                    child_idx,
                    next_lp,
                    None,
                    cache,
                    scratch,
                    out,
                );
            }
            cache.pos = saved_pos;
        }

        dfs(
            model,
            &nodes,
            0,
            0.0,
            Some(root_log_z),
            cache,
            scratch,
            &mut out,
        );
        out
    }

    fn predict_next(&self, prev2: Option<&str>, prev1: Option<&str>, limit: usize) -> Vec<(String, f32)> {
        let mut ctx = Vec::with_capacity(2);
        if let Some(p2) = prev2 {
            ctx.push(p2.to_string());
        }
        if let Some(p1) = prev1 {
            ctx.push(p1.to_string());
        }
        self.predict_next_with_context(&ctx, limit)
    }

    fn predict_next_with_context(&self, left_context: &[String], limit: usize) -> Vec<(String, f32)> {
        self.predict_next_for_app(AppContext::General, left_context, limit)
    }

    fn predict_next_for_app(
        &self,
        app: AppContext,
        left_context: &[String],
        limit: usize,
    ) -> Vec<(String, f32)> {
        let prev1 = left_context.last().map(|s| s.as_str());
        let prev2 = if left_context.len() >= 2 {
            Some(left_context[left_context.len() - 2].as_str())
        } else {
            None
        };
        let ng_preds = self.ngram.predict_next(prev2, prev1, limit * 2);
        let Some(model) = &self.neural else {
            return ng_preds.into_iter().take(limit).collect();
        };
        let Some(hidden) = self.get_or_compute_hidden_slice(app, left_context) else {
            return ng_preds.into_iter().take(limit).collect();
        };

        // Neural predictions strictly focus on Chinese tokens using up to 16 tokens of context!
        let neural_preds = model.predict_top_k_chinese(&hidden, limit * 2);
        let w = self.neural_weight;
        const NG_FLOOR: f32 = -5.5;
        const NN_FLOOR: f32 = -8.5;

        let ng_map: HashMap<String, f32> = ng_preds.into_iter().collect();
        let nn_map: HashMap<String, f32> = neural_preds.into_iter().collect();

        let mut keys: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(ng_map.len() + nn_map.len());
        for k in ng_map.keys() {
            keys.insert(k.as_str());
        }
        for k in nn_map.keys() {
            keys.insert(k.as_str());
        }

        let mut out: Vec<(String, f32)> = keys
            .into_iter()
            .map(|k| {
                let ng = ng_map.get(k).copied().unwrap_or(NG_FLOOR);
                let nn = nn_map.get(k).copied().unwrap_or(NN_FLOOR);
                (k.to_string(), ng * (1.0 - w) + nn * w)
            })
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out.truncate(limit);
        out
    }

    fn embed_context(&self, prev2: Option<&str>, prev1: Option<&str>) -> [i8; CONTEXT_EMBED_DIM] {
        if let (Some(model), Some(hidden)) = (&self.neural, self.get_or_compute_hidden(prev2, prev1)) {
            return model.hidden_to_knn_vec(&hidden);
        }
        self.ngram.embed_context(prev2, prev1)
    }
}

fn upsert_sorted(list: &mut Vec<(String, f32)>, word: &str, lp: f32, max_len: usize) {
    if let Some(slot) = list.iter_mut().find(|(w, _)| w == word) {
        if lp > slot.1 {
            slot.1 = lp;
            list.sort_by(|a, b| b.1.total_cmp(&a.1));
        }
        return;
    }
    list.push((word.to_string(), lp));
    list.sort_by(|a, b| b.1.total_cmp(&a.1));
    if list.len() > max_len {
        list.truncate(max_len);
    }
}

fn dedup_sort_truncate_pairs(list: &mut Vec<(String, f32)>, max_len: usize) {
    list.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut seen = std::collections::HashSet::with_capacity(list.len().min(max_len * 2));
    list.retain(|(w, _)| seen.insert(w.clone()));
    if list.len() > max_len {
        list.truncate(max_len);
    }
}

fn accumulate_hash_features(token: &str, weight: f32, out: &mut [f32; CONTEXT_EMBED_DIM]) {
    let mut project = |bytes: &[u8], w: f32| {
        let mut h: u64 = 0xcbf29ce484222325;
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        for k in 0..4u64 {
            let mix = h.wrapping_add(k.wrapping_mul(0x9e3779b97f4a7c15));
            let idx = (mix as usize) % CONTEXT_EMBED_DIM;
            let sign = if (mix >> 63) == 0 { 1.0 } else { -1.0 };
            out[idx] += sign * w;
        }
    };

    project(token.as_bytes(), weight);
    for ch in token.chars() {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        project(s.as_bytes(), weight * 0.45);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::ModelConfig;

    #[test]
    fn zero_clone_trie_rerank_matches_independent_forward_passes() {
        let cfg = ModelConfig {
            vocab_size: 16,
            d_model: 32,
            n_layers: 2,
            n_heads: 4,
            n_kv_heads: 4,
            ffn_dim: 64,
            max_seq_len: 32,
        };
        let vocab: Vec<String> = (0..16)
            .map(|i| match i {
                0 => "<BOS>".into(),
                1 => "<UNK>".into(),
                2 => "我们".into(),
                3 => "明天".into(),
                4 => "去".into(),
                5 => "公司".into(),
                6 => "吃饭".into(),
                _ => format!("词{i}"),
            })
            .collect();
        let model = Int8NeuralLm::synthetic_for_bench(cfg, vocab);
        let mut lm = HybridLm::new(StaticNgramLm::new());
        lm.set_neural_model(model);

        let ctx = vec!["我们".to_string()];
        let c1 = vec!["明天".to_string(), "去".to_string(), "公司".to_string()];
        let c2 = vec!["明天".to_string(), "去".to_string(), "吃饭".to_string()];
        let c3 = vec!["明天".to_string()];
        let c4 = vec!["未知词".to_string()];
        let batch = lm.rerank_batch_for_app(
            AppContext::General,
            &ctx,
            &[c1.as_slice(), c2.as_slice(), c3.as_slice(), c4.as_slice()],
        );
        // Running each candidate alone MUST produce the exact same score as the shared-prefix batch!
        for (idx, c) in [c1, c2, c3, c4].iter().enumerate() {
            let solo = lm.rerank_batch_for_app(AppContext::General, &ctx, &[c.as_slice()])[0];
            assert!(
                (batch[idx] - solo).abs() < 1e-5,
                "candidate {idx} mismatch: batch={} solo={}",
                batch[idx],
                solo
            );
        }
    }
}

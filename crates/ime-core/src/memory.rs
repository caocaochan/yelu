//! 3-Layer Adaptive Personal Learner:
//! 1. Commit-time dynamic lexicon & unigram/bigram/trigram cache with exponential time decay
//! 2. Active negative feedback (skip/backspace demotion + `Ctrl+Del` ban list)
//! 3. Continuous Neural Cache (kNN-LM ring buffer over INT8 context vectors) + per-app profiles

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

use crate::lm::CONTEXT_EMBED_DIM;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppContext {
    General,
    Chat,
    Code,
    Document,
}

impl AppContext {
    /// Map a Windows executable name (e.g. `Code.exe`, `WeChat.exe`) to an `AppContext`.
    pub fn from_process_name(proc_name: &str) -> Self {
        let lower = proc_name.to_ascii_lowercase();
        let exe = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
        match exe {
            "code.exe" | "windowsterminal.exe" | "wt.exe" | "pwsh.exe" | "powershell.exe"
            | "cmd.exe" | "devenv.exe" | "idea64.exe" | "clion64.exe" | "rustrover64.exe"
            | "cursor.exe" | "zed.exe" | "neovide.exe" => AppContext::Code,
            "wechat.exe" | "weixin.exe" | "qq.exe" | "discord.exe" | "slack.exe"
            | "telegram.exe" | "teams.exe" | "ms-teams.exe" | "feishu.exe" | "lark.exe"
            | "dingtalk.exe" => AppContext::Chat,
            "winword.exe" | "wps.exe" | "notion.exe" | "obsidian.exe" | "onenote.exe"
            | "outlook.exe" | "thunderbird.exe" => AppContext::Document,
            _ => AppContext::General,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            AppContext::General => "general",
            AppContext::Chat => "chat",
            AppContext::Code => "code",
            AppContext::Document => "document",
        }
    }

    pub fn from_str_tag(s: &str) -> Self {
        match s {
            "chat" => AppContext::Chat,
            "code" => AppContext::Code,
            "document" | "doc" => AppContext::Document,
            _ => AppContext::General,
        }
    }
}

#[derive(Debug, Clone)]
struct DecayedStat {
    count: f32,
    last_tick: u64,
}

impl DecayedStat {
    fn decayed(&self, now_tick: u64, half_life_ticks: f32) -> f32 {
        let age = now_tick.saturating_sub(self.last_tick) as f32;
        self.count * (-age * std::f32::consts::LN_2 / half_life_ticks).exp()
    }

    fn bump(&mut self, now_tick: u64, half_life_ticks: f32, delta: f32) {
        self.count = self.decayed(now_tick, half_life_ticks) + delta;
        self.last_tick = now_tick;
    }
}

#[derive(Debug, Clone)]
struct KnnEntry {
    vec: [i8; CONTEXT_EMBED_DIM],
    token: String,
    app: AppContext,
    tick: u64,
}

#[derive(Debug, Clone)]
pub struct PersonalMemory {
    tick: u64,
    half_life_ticks: f32,

    /// Custom user pinyin/shortcut -> word overrides (learned immediately on commit or manual teach).
    pinyin_overrides: HashMap<String, HashMap<String, DecayedStat>>,
    /// Learned English words / identifiers (lowercased key -> display word).
    english_words: HashMap<String, String>,

    /// Personal unigrams, bigrams, trigrams with exponential time decay.
    /// Nested maps allow zero-allocation `&str` lookups on every lattice edge!
    unigrams: HashMap<String, DecayedStat>,
    bigrams: HashMap<String, HashMap<String, DecayedStat>>,
    trigrams: HashMap<String, HashMap<String, HashMap<String, DecayedStat>>>,

    /// Per-app word preference counters: `AppContext -> word -> DecayedStat` (zero-alloc lookup).
    app_prefs: HashMap<AppContext, HashMap<String, DecayedStat>>,

    /// Layer 2: Active negative feedback (context -> word -> penalty, plus permanent ban list).
    demotions: HashMap<String, HashMap<String, f32>>,
    banned: HashSet<String>,

    /// Layer 3: Continuous Neural Cache (kNN-LM ring buffer).
    knn_ring: Vec<KnnEntry>,
    knn_capacity: usize,
    knn_write_idx: usize,
}

impl Default for PersonalMemory {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl PersonalMemory {
    pub fn new(knn_capacity: usize) -> Self {
        Self {
            tick: 1,
            half_life_ticks: 600.0,
            pinyin_overrides: HashMap::new(),
            english_words: HashMap::new(),
            unigrams: HashMap::new(),
            bigrams: HashMap::new(),
            trigrams: HashMap::new(),
            app_prefs: HashMap::new(),
            demotions: HashMap::new(),
            banned: HashSet::new(),
            knn_ring: Vec::with_capacity(knn_capacity.min(4096)),
            knn_capacity: knn_capacity.max(64),
            knn_write_idx: 0,
        }
    }

    /// Explicitly teach a custom pinyin/code -> word mapping (e.g., `zhitype` -> `智打`).
    pub fn teach_word(&mut self, pinyin_key: &str, word: &str) {
        self.tick += 1;
        let key = pinyin_key.to_ascii_lowercase().replace(' ', "'");
        let now = self.tick;
        let hl = self.half_life_ticks;
        self.banned.remove(word);
        self.pinyin_overrides
            .entry(key)
            .or_default()
            .entry(word.to_string())
            .and_modify(|s| s.bump(now, hl, 3.0))
            .or_insert(DecayedStat {
                count: 3.0,
                last_tick: now,
            });
        self.unigrams
            .entry(word.to_string())
            .and_modify(|s| s.bump(now, hl, 2.0))
            .or_insert(DecayedStat {
                count: 2.0,
                last_tick: now,
            });
        if word.bytes().all(|b| b.is_ascii_graphic()) && word.len() >= 2 {
            self.english_words
                .insert(word.to_ascii_lowercase(), word.to_string());
        }
    }

    /// Record a committed sequence of tokens (updates Layer 1 adaptive N-grams, per-app stats,
    /// and Layer 3 continuous kNN neural cache immediately).
    pub fn record_commit(
        &mut self,
        raw_input: Option<&str>,
        committed_text: &str,
        tokens: &[String],
        left_context: &[String],
        app: AppContext,
        context_vec: [i8; CONTEXT_EMBED_DIM],
    ) {
        self.tick += 1;
        let now = self.tick;
        let hl = self.half_life_ticks;

        // If user explicitly committed a word, remove any previous ban or global demotion for it.
        self.banned.remove(committed_text);
        if let Some(global_map) = self.demotions.get_mut("") {
            global_map.remove(committed_text);
        }

        if let Some(raw) = raw_input {
            let key = raw.to_ascii_lowercase().replace(' ', "'");
            if !key.is_empty() && !committed_text.is_empty() {
                self.pinyin_overrides
                    .entry(key)
                    .or_default()
                    .entry(committed_text.to_string())
                    .and_modify(|s| s.bump(now, hl, 1.5))
                    .or_insert(DecayedStat {
                        count: 1.5,
                        last_tick: now,
                    });
            }
        }

        // Update unigrams, bigrams, trigrams, per-app preferences across committed tokens.
        let mut rolling: Vec<String> = left_context.to_vec();
        let effective_tokens: Vec<String> = if tokens.is_empty() {
            vec![committed_text.to_string()]
        } else {
            tokens.to_vec()
        };

        for tok in &effective_tokens {
            if tok.is_empty() {
                continue;
            }
            // Only remember an ASCII token as a learned English word if it's NOT a plain lowercase
            // Mandarin Pinyin sequence (prevents pressing Enter on `women` from turning `"women"`
            // into a high-priority English word that beats `"我们"`!).
            if tok.bytes().all(|b| b.is_ascii_graphic())
                && tok.len() >= 2
                && (tok.bytes().any(|b| b.is_ascii_uppercase() || matches!(b, b'_' | b'-'))
                    || !crate::pinyin::is_clean_pinyin_sequence(&tok.to_ascii_lowercase()))
            {
                self.english_words
                    .insert(tok.to_ascii_lowercase(), tok.clone());
            }

            self.unigrams
                .entry(tok.clone())
                .and_modify(|s| s.bump(now, hl, 1.0))
                .or_insert(DecayedStat {
                    count: 1.0,
                    last_tick: now,
                });

            self.app_prefs
                .entry(app)
                .or_default()
                .entry(tok.clone())
                .and_modify(|s| s.bump(now, hl, 1.0))
                .or_insert(DecayedStat {
                    count: 1.0,
                    last_tick: now,
                });

            if let Some(prev1) = rolling.last() {
                self.bigrams
                    .entry(prev1.clone())
                    .or_default()
                    .entry(tok.clone())
                    .and_modify(|s| s.bump(now, hl, 1.5))
                    .or_insert(DecayedStat {
                        count: 1.5,
                        last_tick: now,
                    });
                // Clear any demotion for `(prev1, tok)` since user intentionally chose it.
                if let Some(dmap) = self.demotions.get_mut(prev1.as_str()) {
                    dmap.remove(tok.as_str());
                }
            }
            if let Some(global_map) = self.demotions.get_mut("") {
                global_map.remove(tok.as_str());
            }

            if rolling.len() >= 2 {
                let prev2 = &rolling[rolling.len() - 2];
                let prev1 = &rolling[rolling.len() - 1];
                self.trigrams
                    .entry(prev2.clone())
                    .or_default()
                    .entry(prev1.clone())
                    .or_default()
                    .entry(tok.clone())
                    .and_modify(|s| s.bump(now, hl, 2.0))
                    .or_insert(DecayedStat {
                        count: 2.0,
                        last_tick: now,
                    });
            }

            rolling.push(tok.clone());
        }

        // Also record the whole committed phrase as a transition from `left_context.last()`
        // when it's a multi-token phrase (so proactive prediction can suggest whole recurring phrases!).
        if effective_tokens.len() > 1 {
            if let Some(prev1) = left_context.last() {
                self.bigrams
                    .entry(prev1.clone())
                    .or_default()
                    .entry(committed_text.to_string())
                    .and_modify(|s| s.bump(now, hl, 1.2))
                    .or_insert(DecayedStat {
                        count: 1.2,
                        last_tick: now,
                    });
            }
        }

        // Push into Layer 3 kNN Neural Cache ring buffer ONLY when there is actual left context
        // (never pollute kNN continuations with start-of-sentence commits after empty context!).
        if !left_context.is_empty() {
            let entry = KnnEntry {
                vec: context_vec,
                token: committed_text.to_string(),
                app,
                tick: now,
            };
            if self.knn_ring.len() < self.knn_capacity {
                self.knn_ring.push(entry);
            } else {
                self.knn_ring[self.knn_write_idx] = entry;
                self.knn_write_idx = (self.knn_write_idx + 1) % self.knn_capacity;
            }
        }
    }

    /// Layer 2: Record that candidate #1 (`skipped`) was rejected in favor of another choice
    /// (or immediately backspaced).
    pub fn record_skip(&mut self, prev1: Option<&str>, skipped: &str) {
        let ctx = prev1.unwrap_or("").to_string();
        let pen = self
            .demotions
            .entry(ctx)
            .or_default()
            .entry(skipped.to_string())
            .or_insert(0.0);
        *pen = (*pen + 1.1).min(6.0);
    }

    /// Return combined contextual + global demotion penalty for `word` (zero heap allocations).
    pub fn demotion_penalty(&self, prev1: Option<&str>, word: &str) -> f32 {
        let mut pen = 0.0f32;
        if let Some(p1) = prev1 {
            if let Some(d) = self.demotions.get(p1).and_then(|m| m.get(word)) {
                pen += *d;
            }
        }
        if let Some(gd) = self.demotions.get("").and_then(|m| m.get(word)) {
            pen += *gd * 0.6;
        }
        pen
    }

    /// Layer 2: Permanently ban/forget a candidate (`Ctrl+Del` hotkey).
    pub fn ban_candidate(&mut self, word: &str) {
        self.banned.insert(word.to_string());
        self.unigrams.remove(word);
        for map in self.pinyin_overrides.values_mut() {
            map.remove(word);
        }
        for map in self.bigrams.values_mut() {
            map.remove(word);
        }
        for p1_map in self.trigrams.values_mut() {
            for map in p1_map.values_mut() {
                map.remove(word);
            }
        }
        self.knn_ring.retain(|e| e.token != word);
        self.knn_write_idx = self.knn_ring.len() % self.knn_capacity;
    }

    pub fn unban_candidate(&mut self, word: &str) {
        self.banned.remove(word);
    }

    pub fn is_banned(&self, word: &str) -> bool {
        self.banned.contains(word)
    }

    /// Return all permanently banned candidates (sorted alphabetically for UI display).
    pub fn list_banned(&self) -> Vec<String> {
        let mut out: Vec<String> = self.banned.iter().cloned().collect();
        out.sort();
        out
    }

    /// Clear every entry in the ban list while keeping all learned words and history intact.
    pub fn clear_all_banned(&mut self) {
        self.banned.clear();
    }

    /// Return taught / learned pinyin -> word mappings sorted by decayed strength descending.
    pub fn list_custom_phrases(&self, limit: usize) -> Vec<(String, String, f32)> {
        let mut out: Vec<(String, String, f32)> = Vec::new();
        for (py, map) in &self.pinyin_overrides {
            for (word, stat) in map {
                if self.banned.contains(word) {
                    continue;
                }
                let eff = stat.decayed(self.tick, self.half_life_ticks);
                if eff > 0.05 {
                    out.push((py.clone(), word.clone(), eff));
                }
            }
        }
        out.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        out.truncate(limit);
        out
    }

    /// Remove a specific pinyin -> word override without banning the word globally.
    pub fn remove_custom_phrase(&mut self, pinyin_key: &str, word: &str) {
        let key = pinyin_key.to_ascii_lowercase().replace(' ', "'");
        if let Some(map) = self.pinyin_overrides.get_mut(&key) {
            map.remove(word);
            if map.is_empty() {
                self.pinyin_overrides.remove(&key);
            }
        }
    }

    /// Return top learned unigrams sorted by decayed strength descending.
    pub fn list_top_learned(&self, limit: usize) -> Vec<(String, f32)> {
        let mut out: Vec<(String, f32)> = self
            .unigrams
            .iter()
            .filter(|(w, _)| !self.banned.contains(w.as_str()))
            .filter_map(|(w, stat)| {
                let eff = stat.decayed(self.tick, self.half_life_ticks);
                (eff > 0.05).then(|| (w.clone(), eff))
            })
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.truncate(limit);
        out
    }

    /// Forget a learned word from personal history without adding it to the permanent ban list.
    pub fn forget_word(&mut self, word: &str) {
        self.unigrams.remove(word);
        self.english_words.remove(&word.to_ascii_lowercase());
        for map in self.pinyin_overrides.values_mut() {
            map.remove(word);
        }
        self.pinyin_overrides.retain(|_, m| !m.is_empty());
        for map in self.bigrams.values_mut() {
            map.remove(word);
        }
        for p1_map in self.trigrams.values_mut() {
            for map in p1_map.values_mut() {
                map.remove(word);
            }
        }
        for map in self.app_prefs.values_mut() {
            map.remove(word);
        }
        self.knn_ring.retain(|e| e.token != word);
        self.knn_write_idx = self.knn_ring.len() % self.knn_capacity;
    }

    pub fn has_english_word(&self, lower: &str) -> bool {
        self.english_words.contains_key(lower)
    }

    pub fn lookup_pinyin_override(&self, key: &str) -> Vec<(String, f32)> {
        let Some(map) = self.pinyin_overrides.get(key) else {
            return Vec::new();
        };
        let mut out: Vec<(String, f32)> = map
            .iter()
            .filter(|(w, _)| !self.banned.contains(w.as_str()))
            .map(|(w, stat)| {
                let eff = stat.decayed(self.tick, self.half_life_ticks);
                // Convert count into a strong log-prob bonus.
                let score = -1.2 + (1.0 + eff).ln() * 1.4;
                (w.clone(), score)
            })
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out
    }

    /// Compute combined personal adaptation bonus/penalty for a candidate token in context
    /// with ZERO heap allocations!
    pub fn score_candidate(
        &self,
        prev2: Option<&str>,
        prev1: Option<&str>,
        word: &str,
        app: AppContext,
    ) -> f32 {
        let mut bonus = 0.0f32;

        if let Some(stat) = self.unigrams.get(word) {
            let eff = stat.decayed(self.tick, self.half_life_ticks);
            bonus += (1.0 + eff).ln() * 0.45;
        }

        if let Some(stat) = self.app_prefs.get(&app).and_then(|m| m.get(word)) {
            let eff = stat.decayed(self.tick, self.half_life_ticks);
            bonus += (1.0 + eff).ln() * 0.55;
        }

        if let Some(p1) = prev1 {
            if let Some(stat) = self.bigrams.get(p1).and_then(|m| m.get(word)) {
                let eff = stat.decayed(self.tick, self.half_life_ticks);
                bonus += (1.0 + eff).ln() * 1.15;
            }
        }
        bonus -= self.demotion_penalty(prev1, word);

        if let (Some(p2), Some(p1)) = (prev2, prev1) {
            if let Some(stat) = self
                .trigrams
                .get(p2)
                .and_then(|m| m.get(p1))
                .and_then(|m| m.get(word))
            {
                let eff = stat.decayed(self.tick, self.half_life_ticks);
                bonus += (1.0 + eff).ln() * 1.5;
            }
        }

        bonus
    }

    /// Predict next tokens from personal Layer 1 N-grams + Layer 3 kNN Neural Cache.
    pub fn predict_next(
        &self,
        prev2: Option<&str>,
        prev1: Option<&str>,
        context_vec: &[i8; CONTEXT_EMBED_DIM],
        app: AppContext,
        limit: usize,
    ) -> Vec<(String, f32)> {
        let mut scores: HashMap<String, f32> = HashMap::new();

        // Layer 1: Personal trigrams & bigrams
        if let (Some(p2), Some(p1)) = (prev2, prev1) {
            if let Some(map) = self.trigrams.get(p2).and_then(|m| m.get(p1)) {
                for (w, stat) in map {
                    if self.banned.contains(w) {
                        continue;
                    }
                    let eff = stat.decayed(self.tick, self.half_life_ticks);
                    if eff > 0.05 {
                        *scores.entry(w.clone()).or_insert(-2.5) += (1.0 + eff).ln() * 1.6 + 1.1;
                    }
                }
            }
        }

        if let Some(p1) = prev1 {
            if let Some(map) = self.bigrams.get(p1) {
                for (w, stat) in map {
                    if self.banned.contains(w) {
                        continue;
                    }
                    let eff = stat.decayed(self.tick, self.half_life_ticks);
                    if eff > 0.05 {
                        *scores.entry(w.clone()).or_insert(-2.5) += (1.0 + eff).ln() * 1.2 + 0.7;
                    }
                }
            }
        }

        // Layer 3: Continuous kNN Neural Cache (fast integer dot-product over ring buffer)
        if !self.knn_ring.is_empty() && (prev1.is_some() || prev2.is_some()) {
            let mut knn_hits: HashMap<&str, f32> = HashMap::new();
            for entry in &self.knn_ring {
                if self.banned.contains(&entry.token) {
                    continue;
                }
                let dot: i32 = entry
                    .vec
                    .iter()
                    .zip(context_vec.iter())
                    .map(|(&a, &b)| (a as i32) * (b as i32))
                    .sum();
                // Normalized cosine similarity in [-1.0, 1.0] (vectors scaled to norm ~120 => max dot ~14400).
                // Use a strict high-similarity gate (> 0.84) so folded Transformer hidden states
                // only boost genuinely matching contexts and never bleed across unrelated sentences.
                let sim = (dot as f32) / 14400.0;
                if sim > 0.84 {
                    let age = self.tick.saturating_sub(entry.tick) as f32;
                    let recency = (-age / self.half_life_ticks).exp();
                    let app_mult = if entry.app == app { 1.25 } else { 0.85 };
                    let contrib = ((sim - 0.84) * 5.0) * recency * app_mult;
                    *knn_hits.entry(entry.token.as_str()).or_insert(0.0) += contrib;
                }
            }
            for (tok, weight) in knn_hits {
                *scores.entry(tok.to_string()).or_insert(-3.2) += weight.min(1.4);
            }
        }

        // Apply Layer 2 demotions
        if let Some(p1) = prev1 {
            if let Some(dmap) = self.demotions.get(p1) {
                for (w, s) in &mut scores {
                    if let Some(&dem) = dmap.get(w.as_str()) {
                        *s -= dem;
                    }
                }
            }
        }

        let mut out: Vec<(String, f32)> = scores.into_iter().collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out.truncate(limit);
        out
    }

    pub fn stats_summary(&self) -> (usize, usize, usize, usize) {
        (
            self.unigrams.len(),
            self.bigrams.values().map(|m| m.len()).sum(),
            self.knn_ring.len(),
            self.banned.len(),
        )
    }

    /// Save personal memory cleanly to a human-readable UTF-8 file (crash-safe atomic write via temp).
    /// Persists Layer 1 (overrides, N-grams, app prefs, learned English words), Layer 2 (demotions,
    /// ban list), AND Layer 3 (Continuous kNN Neural Cache ring buffer).
    pub fn save_to_file(&self, path: &Path) -> io::Result<()> {
        let mut out = String::new();
        out.push_str(&format!("VERSION\t2\t{}\n", self.tick));
        for (py, words) in &self.pinyin_overrides {
            let py_s = sanitize_tsv(py);
            for (w, stat) in words {
                out.push_str(&format!(
                    "PY\t{py_s}\t{}\t{:.4}\t{}\n",
                    sanitize_tsv(w),
                    stat.count,
                    stat.last_tick
                ));
            }
        }
        for (low, word) in &self.english_words {
            out.push_str(&format!("EN\t{}\t{}\n", sanitize_tsv(low), sanitize_tsv(word)));
        }
        for (w, stat) in &self.unigrams {
            out.push_str(&format!("U\t{}\t{:.4}\t{}\n", sanitize_tsv(w), stat.count, stat.last_tick));
        }
        for (p1, nexts) in &self.bigrams {
            let p1_s = sanitize_tsv(p1);
            for (w, stat) in nexts {
                out.push_str(&format!(
                    "B\t{p1_s}\t{}\t{:.4}\t{}\n",
                    sanitize_tsv(w),
                    stat.count,
                    stat.last_tick
                ));
            }
        }
        for (p2, p1_map) in &self.trigrams {
            let p2_s = sanitize_tsv(p2);
            for (p1, nexts) in p1_map {
                let p1_s = sanitize_tsv(p1);
                for (w, stat) in nexts {
                    if stat.decayed(self.tick, self.half_life_ticks) < 0.02 {
                        continue;
                    }
                    out.push_str(&format!(
                        "T\t{p2_s}\x1f{p1_s}\t{}\t{:.4}\t{}\n",
                        sanitize_tsv(w),
                        stat.count,
                        stat.last_tick
                    ));
                }
            }
        }
        for (app, words) in &self.app_prefs {
            let app_s = app.as_str();
            for (w, stat) in words {
                if stat.decayed(self.tick, self.half_life_ticks) < 0.02 {
                    continue;
                }
                out.push_str(&format!(
                    "A\t{app_s}\t{}\t{:.4}\t{}\n",
                    sanitize_tsv(w),
                    stat.count,
                    stat.last_tick
                ));
            }
        }
        for (ctx, words) in &self.demotions {
            let ctx_s = sanitize_tsv(ctx);
            for (w, pen) in words {
                out.push_str(&format!("D\t{ctx_s}\t{}\t{pen:.4}\n", sanitize_tsv(w)));
            }
        }
        for w in &self.banned {
            out.push_str(&format!("BAN\t{}\n", sanitize_tsv(w)));
        }
        for entry in &self.knn_ring {
            out.push_str(&format!(
                "KNN\t{}\t{}\t{}\t{}\n",
                entry.app.as_str(),
                entry.tick,
                sanitize_tsv(&entry.token),
                encode_i8_vec_hex(&entry.vec)
            ));
        }

        let tmp = path.with_extension("ime-mem.tmp");
        fs::write(&tmp, out)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn load_from_file(path: &Path) -> io::Result<Self> {
        let content = fs::read_to_string(path)?;
        let mut mem = Self::default();
        for line in content.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            match parts.as_slice() {
                ["VERSION", "1" | "2", tick] => {
                    mem.tick = tick.parse().unwrap_or(1);
                }
                ["PY", py, w, cnt, lt] => {
                    mem.pinyin_overrides
                        .entry((*py).to_string())
                        .or_default()
                        .insert(
                            (*w).to_string(),
                            DecayedStat {
                                count: cnt.parse().unwrap_or(1.0),
                                last_tick: lt.parse().unwrap_or(1),
                            },
                        );
                }
                ["EN", low, w] => {
                    mem.english_words.insert((*low).to_string(), (*w).to_string());
                }
                ["U", w, cnt, lt] => {
                    mem.unigrams.insert(
                        (*w).to_string(),
                        DecayedStat {
                            count: cnt.parse().unwrap_or(1.0),
                            last_tick: lt.parse().unwrap_or(1),
                        },
                    );
                }
                ["B", p1, w, cnt, lt] => {
                    mem.bigrams
                        .entry((*p1).to_string())
                        .or_default()
                        .insert(
                            (*w).to_string(),
                            DecayedStat {
                                count: cnt.parse().unwrap_or(1.0),
                                last_tick: lt.parse().unwrap_or(1),
                            },
                        );
                }
                ["T", k, w, cnt, lt] => {
                    if let Some((p2, p1)) = k.split_once('\x1f') {
                        mem.trigrams
                            .entry(p2.to_string())
                            .or_default()
                            .entry(p1.to_string())
                            .or_default()
                            .insert(
                                (*w).to_string(),
                                DecayedStat {
                                    count: cnt.parse().unwrap_or(1.0),
                                    last_tick: lt.parse().unwrap_or(1),
                                },
                            );
                    }
                }
                ["A", app, w, cnt, lt] => {
                    mem.app_prefs
                        .entry(AppContext::from_str_tag(app))
                        .or_default()
                        .insert(
                            (*w).to_string(),
                            DecayedStat {
                                count: cnt.parse().unwrap_or(1.0),
                                last_tick: lt.parse().unwrap_or(1),
                            },
                        );
                }
                ["D", ctx, w, pen] => {
                    mem.demotions
                        .entry((*ctx).to_string())
                        .or_default()
                        .insert((*w).to_string(), pen.parse().unwrap_or(1.0));
                }
                ["BAN", w] => {
                    mem.banned.insert((*w).to_string());
                }
                ["KNN", app, tick, tok, hex] => {
                    if let Some(vec) = decode_i8_vec_hex(hex) {
                        if mem.knn_ring.len() < mem.knn_capacity {
                            mem.knn_ring.push(KnnEntry {
                                vec,
                                token: (*tok).to_string(),
                                app: AppContext::from_str_tag(app),
                                tick: tick.parse().unwrap_or(1),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        mem.knn_write_idx = mem.knn_ring.len() % mem.knn_capacity;
        Ok(mem)
    }
}

fn sanitize_tsv(s: &str) -> String {
    if !s.contains(['\t', '\n', '\r']) {
        return s.to_string();
    }
    s.chars()
        .filter(|&c| !matches!(c, '\t' | '\n' | '\r'))
        .collect()
}

fn encode_i8_vec_hex(v: &[i8; CONTEXT_EMBED_DIM]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(CONTEXT_EMBED_DIM * 2);
    for &b in v {
        let u = b as u8;
        out.push(HEX[(u >> 4) as usize] as char);
        out.push(HEX[(u & 0x0F) as usize] as char);
    }
    out
}

fn decode_i8_vec_hex(hex: &str) -> Option<[i8; CONTEXT_EMBED_DIM]> {
    let bytes = hex.as_bytes();
    if bytes.len() != CONTEXT_EMBED_DIM * 2 {
        return None;
    }
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0i8; CONTEXT_EMBED_DIM];
    for i in 0..CONTEXT_EMBED_DIM {
        let hi = hex_val(bytes[i * 2])?;
        let lo = hex_val(bytes[i * 2 + 1])?;
        out[i] = ((hi << 4) | lo) as i8;
    }
    Some(out)
}

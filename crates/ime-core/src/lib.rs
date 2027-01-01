//! Core pure-Rust Simplified Chinese + English Input Method Engine (`ime-core`).
//!
//! Designed for sub-5 ms CPU latency, seamless ZH↔EN switching, proactive post-commit
//! auto-prediction (Auto-联想), and instant 3-layer personal learning.

pub mod dict_bin;
pub mod expressive;
pub mod lattice;
pub mod lexicon;
pub mod lm;
pub mod memory;
pub mod neural;
pub mod pinyin;
pub mod predictor;
pub mod script;
pub mod trie;

use std::path::Path;

use crate::dict_bin::{load_binary_dict, save_binary_dict, BinaryDictStats};
use crate::lattice::{
    classify_text_lang, decode_bilingual_lattice, is_cjk, DecodedCandidate, DecoderConfig, TokenLang,
};
use crate::lexicon::{load_builtin_seed, load_en_freq_file, load_zh_tsv_file};
use crate::lm::{HybridLm, LanguageModel, StaticNgramLm};
use crate::memory::{AppContext, PersonalMemory};
use crate::neural::Int8NeuralLm;
use crate::pinyin::format_preedit;
use crate::predictor::{PredictionConfig, PredictionStyle, ProactivePrediction, ProactivePredictor};
use crate::trie::{EnglishTrie, PinyinLexicon};

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub decoder: DecoderConfig,
    pub prediction: PredictionConfig,
    pub smart_punctuation: bool,
    pub traditional_corner_quotes: bool,
    pub inline_preview: bool,
    pub context_window_tokens: usize,
    pub page_size: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            decoder: DecoderConfig::default(),
            prediction: PredictionConfig::default(),
            smart_punctuation: true,
            traditional_corner_quotes: true,
            inline_preview: false,
            context_window_tokens: 24,
            page_size: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyInput {
    Char(char),
    Space,
    Tab,
    Enter,
    Backspace,
    Escape,
    /// Number selection key `1..=9` (relative to the currently displayed page).
    Digit(u8),
    /// Direct 0-based candidate selection (e.g., mouse click on popup pill); ALWAYS commits
    /// or locks that candidate on the active page even during `uXXXX` hex input.
    SelectCandidate(usize),
    /// Next candidate page (`=`, `PageDown`, or `Down`).
    PageNext,
    /// Previous candidate page (`-`, `PageUp`, or `Up`).
    PagePrev,
    /// Move candidate highlight right (`Right` arrow; flips to next page at page end).
    SelectNext,
    /// Move candidate highlight left (`Left` arrow; flips to previous page at page start).
    SelectPrev,
    /// Mid-preedit cursor editing (`Ctrl+Left`, `Ctrl+Right`, `Home`, `End`, `Delete`).
    CursorLeft,
    CursorRight,
    CursorHome,
    CursorEnd,
    Delete,
    /// Explicitly ban/forget candidate at 0-based index on the current page (`Ctrl+Del`; 0 = highlighted).
    BanCandidate(usize),
    /// Explicitly ban/forget exact 0-based slot on the current page (right-click context menu).
    BanSlot(usize),
    /// Quick-toggle proactive post-commit auto-prediction (`Ctrl+Shift+P`).
    ToggleProactivePrediction,
}

#[derive(Debug, Clone)]
pub struct EngineOutcome {
    /// Whether the IME consumed this keystroke (`false` = pass straight through to host app!).
    pub consumed: bool,
    /// Text to commit into the active application, if any.
    pub commit: Option<String>,
    /// Current formatted preedit string (empty in idle or proactive prediction mode).
    pub preedit: String,
    /// Character offset of the editing caret inside `preedit` (for mid-buffer editing).
    pub preedit_cursor_chars: usize,
    /// Number of leading characters in `preedit` that belong to locked Chinese prefix segments.
    pub locked_prefix_chars: usize,
    /// Optional inline top/highlighted candidate text to display underlined inside the host app
    /// when `EngineConfig::inline_preview` is enabled.
    pub inline_text: Option<String>,
    /// Optional inline ghost continuation preview (used in Proactive Prediction mode).
    pub ghost_preview: Option<String>,
    /// `true` when displaying post-commit proactive predictions (0 new chars typed).
    pub prediction_mode: bool,
    /// Active 0-based candidate page index.
    pub page_index: usize,
    /// Highlighted 0-based candidate index within the currently visible page.
    pub selected_index: usize,
    /// Total candidate pages available (`>= 1` when candidates exist).
    pub total_pages: usize,
    /// Active page's candidate list (conversion candidates OR proactive predictions).
    pub candidates: Vec<DecodedCandidate>,
}

/// Isolated per-window / per-TSF-instance session state so out-of-order focus events
/// between applications never clobber an active composition or leak context across windows.
#[derive(Debug, Clone)]
pub struct SessionState {
    pub app_context: AppContext,
    pub is_password_field: bool,
    raw_buffer: String,
    cursor_byte: usize,
    locked_segments: Vec<(String, String, Vec<String>)>,
    just_partial_committed: bool,
    left_context: Vec<String>,
    candidates: Vec<DecodedCandidate>,
    page_index: usize,
    selected_in_page: usize,
    active_predictions: Vec<ProactivePrediction>,
    last_commit_top1: Option<(Option<String>, String)>,
    consecutive_pred_accepts: usize,
    double_quote_open: bool,
    single_quote_open: bool,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            app_context: AppContext::General,
            is_password_field: false,
            raw_buffer: String::new(),
            cursor_byte: 0,
            locked_segments: Vec::new(),
            just_partial_committed: false,
            left_context: Vec::new(),
            candidates: Vec::new(),
            page_index: 0,
            selected_in_page: 0,
            active_predictions: Vec::new(),
            last_commit_top1: None,
            consecutive_pred_accepts: 0,
            double_quote_open: false,
            single_quote_open: false,
        }
    }
}

/// Complete stateful IME engine instance (one daemon owns the shared lexicon/LM/memory
/// and per-window sessions).
pub struct ImeEngine {
    pub config: EngineConfig,
    pub zh_lexicon: PinyinLexicon,
    pub en_trie: EnglishTrie,
    pub lm: HybridLm,
    pub memory: PersonalMemory,
    pub predictor: ProactivePredictor,

    // Active session state
    app_context: AppContext,
    is_password_field: bool,
    raw_buffer: String,
    cursor_byte: usize,
    locked_segments: Vec<(String, String, Vec<String>)>,
    just_partial_committed: bool,
    left_context: Vec<String>,
    candidates: Vec<DecodedCandidate>,
    page_index: usize,
    selected_in_page: usize,
    active_predictions: Vec<ProactivePrediction>,
    last_commit_top1: Option<(Option<String>, String)>,
    consecutive_pred_accepts: usize,
    double_quote_open: bool,
    single_quote_open: bool,
}

impl ImeEngine {
    /// Create an empty engine (use before loading a compiled `.imedict` binary dictionary).
    pub fn empty(config: EngineConfig) -> Self {
        Self {
            config,
            zh_lexicon: PinyinLexicon::new(),
            en_trie: EnglishTrie::new(),
            lm: HybridLm::new(StaticNgramLm::new()),
            memory: PersonalMemory::default(),
            predictor: ProactivePredictor,
            app_context: AppContext::General,
            is_password_field: false,
            raw_buffer: String::new(),
            cursor_byte: 0,
            locked_segments: Vec::new(),
            just_partial_committed: false,
            left_context: Vec::new(),
            candidates: Vec::new(),
            page_index: 0,
            selected_in_page: 0,
            active_predictions: Vec::new(),
            last_commit_top1: None,
            consecutive_pred_accepts: 0,
            double_quote_open: false,
            single_quote_open: false,
        }
    }

    /// Create a ready-to-use engine preloaded with the built-in Simplified ZH + EN + bilingual seed.
    pub fn with_builtin_seed(config: EngineConfig) -> Self {
        let mut zh_lexicon = PinyinLexicon::new();
        let mut en_trie = EnglishTrie::new();
        let mut ngram = StaticNgramLm::new();
        load_builtin_seed(&mut zh_lexicon, &mut en_trie, &mut ngram);

        Self {
            config,
            zh_lexicon,
            en_trie,
            lm: HybridLm::new(ngram),
            memory: PersonalMemory::default(),
            predictor: ProactivePredictor,
            app_context: AppContext::General,
            is_password_field: false,
            raw_buffer: String::new(),
            cursor_byte: 0,
            locked_segments: Vec::new(),
            just_partial_committed: false,
            left_context: Vec::new(),
            candidates: Vec::new(),
            page_index: 0,
            selected_in_page: 0,
            active_predictions: Vec::new(),
            last_commit_top1: None,
            consecutive_pred_accepts: 0,
            double_quote_open: false,
            single_quote_open: false,
        }
    }

    pub fn load_binary_dict(&mut self, path: &Path) -> std::io::Result<BinaryDictStats> {
        load_binary_dict(path, &mut self.zh_lexicon, &mut self.en_trie, &mut self.lm.ngram)
    }

    pub fn save_binary_dict(&self, path: &Path) -> std::io::Result<BinaryDictStats> {
        save_binary_dict(path, &self.zh_lexicon, &self.en_trie, &self.lm.ngram)
    }

    pub fn load_neural_model(&mut self, path: &Path) -> std::io::Result<()> {
        self.lm.load_neural_model(path)
    }

    pub fn set_neural_model(&mut self, model: Int8NeuralLm) {
        self.lm.set_neural_model(model);
    }

    pub fn load_external_zh_dict(&mut self, path: &Path) -> std::io::Result<usize> {
        load_zh_tsv_file(path, &mut self.zh_lexicon)
    }

    pub fn load_external_en_dict(&mut self, path: &Path) -> std::io::Result<usize> {
        load_en_freq_file(path, &mut self.en_trie)
    }

    pub fn set_app_context(&mut self, app: AppContext, is_password_field: bool) {
        if self.app_context != app || self.is_password_field != is_password_field {
            self.app_context = app;
            self.is_password_field = is_password_field;
            self.clear_ephemeral_state();
        }
    }

    pub fn set_process_name(&mut self, proc_name: &str, is_password_field: bool) {
        self.set_app_context(AppContext::from_process_name(proc_name), is_password_field);
    }

    pub fn app_context(&self) -> AppContext {
        self.app_context
    }

    pub fn raw_buffer(&self) -> &str {
        &self.raw_buffer
    }

    pub fn is_composing(&self) -> bool {
        !self.raw_buffer.is_empty() || !self.locked_segments.is_empty()
    }

    fn locked_prefix_text(&self) -> String {
        let mut out = String::new();
        for (text, _, _) in &self.locked_segments {
            out.push_str(text);
        }
        out
    }

    fn effective_left_context(&self) -> Vec<String> {
        if self.locked_segments.is_empty() {
            return self.left_context.clone();
        }
        let mut ctx = self.left_context.clone();
        for (_, _, toks) in &self.locked_segments {
            ctx.extend(toks.iter().cloned());
        }
        ctx
    }

    pub fn left_context(&self) -> &[String] {
        &self.left_context
    }

    pub fn clear_ephemeral_state(&mut self) {
        self.raw_buffer.clear();
        self.cursor_byte = 0;
        self.locked_segments.clear();
        self.just_partial_committed = false;
        self.candidates.clear();
        self.page_index = 0;
        self.selected_in_page = 0;
        self.active_predictions.clear();
        self.consecutive_pred_accepts = 0;
    }

    pub fn reset_context(&mut self) {
        self.clear_ephemeral_state();
        self.left_context.clear();
        self.last_commit_top1 = None;
        self.double_quote_open = false;
        self.single_quote_open = false;
    }

    /// Seed `left_context` and paired-quote parity from real text immediately left of the
    /// host caret (read via TSF `ITfRange` on focus or caret movement) so neural reranking
    /// and Auto-联想 have live context even when clicking into an existing sentence.
    pub fn set_surrounding_text(&mut self, text_before_caret: &str) {
        if self.is_password_field || self.is_composing() {
            return;
        }
        // Only inspect the active line after the most recent newline/carriage return.
        let line = text_before_caret
            .rsplit(['\n', '\r'])
            .next()
            .unwrap_or("")
            .trim_end_matches([' ', '\t']);
        if line.is_empty() {
            // Blank line / start of document: clear stale context and reset paired quotes!
            self.left_context.clear();
            self.double_quote_open = false;
            self.single_quote_open = false;
            return;
        }

        // Sync opening/closing paired-quote parity with existing text before caret.
        let mut dq_open = false;
        let mut sq_open = false;
        for ch in line.chars() {
            match ch {
                '“' | '「' => dq_open = true,
                '”' | '」' => dq_open = false,
                '‘' | '『' => sq_open = true,
                '’' | '』' => sq_open = false,
                _ => {}
            }
        }
        self.double_quote_open = dq_open;
        self.single_quote_open = sq_open;

        // Tokenize into context tokens matching neural vocab / word units.
        let tokens = self.tokenize_surrounding_line(line);
        if !tokens.is_empty() {
            let cap = self.config.context_window_tokens;
            let start = tokens.len().saturating_sub(cap);
            self.left_context = tokens[start..].to_vec();
        }
    }

    fn tokenize_surrounding_line(&self, line: &str) -> Vec<String> {
        let chars: Vec<char> = line.chars().collect();
        let n = chars.len();
        let mut tokens = Vec::new();
        let mut i = 0;

        while i < n {
            let c = chars[i];
            if c.is_whitespace() {
                i += 1;
                continue;
            }
            if c.is_ascii_alphanumeric() || c == '_' {
                let start = i;
                while i < n && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                tokens.push(chars[start..i].iter().collect());
                continue;
            }
            if is_cjk(c) {
                // Greedy longest-match against loaded neural vocabulary (4 -> 1 chars)
                // so context tokens align directly with the Transformer's token IDs!
                let mut matched = None;
                if let Some(ref model) = self.lm.neural {
                    let max_l = (n - i).min(4);
                    for l in (2..=max_l).rev() {
                        if chars[i..i + l].iter().all(|&ch| is_cjk(ch)) {
                            let s: String = chars[i..i + l].iter().collect();
                            if model.lookup_token(&s).is_some() {
                                matched = Some((s, l));
                                break;
                            }
                        }
                    }
                }
                if let Some((s, l)) = matched {
                    tokens.push(s);
                    i += l;
                } else {
                    tokens.push(c.to_string());
                    i += 1;
                }
                continue;
            }
            tokens.push(c.to_string());
            i += 1;
        }
        tokens
    }

    /// Snapshot and reset the active session state (O(1) pointer swaps, zero deep clones).
    pub fn take_session(&mut self) -> SessionState {
        SessionState {
            app_context: std::mem::replace(&mut self.app_context, AppContext::General),
            is_password_field: std::mem::replace(&mut self.is_password_field, false),
            raw_buffer: std::mem::take(&mut self.raw_buffer),
            cursor_byte: std::mem::replace(&mut self.cursor_byte, 0),
            locked_segments: std::mem::take(&mut self.locked_segments),
            just_partial_committed: std::mem::replace(&mut self.just_partial_committed, false),
            left_context: std::mem::take(&mut self.left_context),
            candidates: std::mem::take(&mut self.candidates),
            page_index: std::mem::replace(&mut self.page_index, 0),
            selected_in_page: std::mem::replace(&mut self.selected_in_page, 0),
            active_predictions: std::mem::take(&mut self.active_predictions),
            last_commit_top1: std::mem::take(&mut self.last_commit_top1),
            consecutive_pred_accepts: std::mem::replace(&mut self.consecutive_pred_accepts, 0),
            double_quote_open: std::mem::replace(&mut self.double_quote_open, false),
            single_quote_open: std::mem::replace(&mut self.single_quote_open, false),
        }
    }

    /// Restore a previously saved `SessionState` into the active engine slot.
    pub fn restore_session(&mut self, state: SessionState) {
        self.app_context = state.app_context;
        self.is_password_field = state.is_password_field;
        self.raw_buffer = state.raw_buffer;
        self.cursor_byte = state.cursor_byte.min(self.raw_buffer.len());
        self.locked_segments = state.locked_segments;
        self.just_partial_committed = state.just_partial_committed;
        self.left_context = state.left_context;
        self.candidates = state.candidates;
        self.page_index = state.page_index;
        self.selected_in_page = state.selected_in_page;
        self.active_predictions = state.active_predictions;
        self.last_commit_top1 = state.last_commit_top1;
        self.consecutive_pred_accepts = state.consecutive_pred_accepts;
        self.double_quote_open = state.double_quote_open;
        self.single_quote_open = state.single_quote_open;
    }

    /// Directly decode a raw ASCII string without mutating session state (handy for benchmarks).
    pub fn decode_stateless(&self, raw: &str, left_context: &[String]) -> Vec<DecodedCandidate> {
        decode_bilingual_lattice(
            raw,
            left_context,
            self.app_context,
            &self.zh_lexicon,
            &self.en_trie,
            &self.lm,
            &self.memory,
            &[],
            &self.config.decoder,
        )
    }

    /// Process a single keystroke and return the resulting IME action & UI state.
    pub fn handle_key(&mut self, key: KeyInput) -> EngineOutcome {
        if self.is_password_field {
            return self.passthrough();
        }

        if matches!(key, KeyInput::ToggleProactivePrediction) {
            self.config.prediction.enabled = !self.config.prediction.enabled;
            if !self.config.prediction.enabled {
                self.active_predictions.clear();
            } else if self.raw_buffer.is_empty() {
                self.refresh_proactive_predictions();
            }
            return self.current_outcome(true, None);
        }

        // Case 1: Active composition buffer (or locked partial prefix) is non-empty.
        if self.is_composing() {
            return self.handle_key_composing(key);
        }

        // Case 2: Composition buffer is empty, but Proactive Prediction Mode is active!
        if !self.active_predictions.is_empty() {
            return self.handle_key_prediction_mode(key);
        }

        // Case 3: Idle state (no composition, no active predictions).
        self.handle_key_idle(key)
    }

    fn handle_key_composing(&mut self, key: KeyInput) -> EngineOutcome {
        match key {
            KeyInput::Char(c)
                if c.is_ascii_alphabetic()
                    || c == '\''
                    || c == '-'
                    || (c == '_'
                        && (self.app_context == AppContext::Code
                            || crate::pinyin::looks_strongly_english_or_code(&self.raw_buffer)))
                    || (c.is_ascii_digit()
                        && (is_unicode_hex_prefix(&self.raw_buffer)
                            || crate::expressive::is_v_mode_prefix(&self.raw_buffer)))
                    || (c == '.'
                        && crate::expressive::is_v_mode_prefix(&self.raw_buffer)
                        && self.raw_buffer.len() >= 2
                        && !self.raw_buffer.contains('.')) =>
            {
                self.just_partial_committed = false;
                let pos = self.cursor_byte.min(self.raw_buffer.len());
                self.raw_buffer.insert(pos, c);
                self.cursor_byte = pos + c.len_utf8();
                self.recompute_candidates();
                self.current_outcome(true, None)
            }
            KeyInput::Digit(d)
                if (0..=9).contains(&d)
                    && (is_unicode_hex_prefix(&self.raw_buffer)
                        || crate::expressive::is_v_mode_prefix(&self.raw_buffer)) =>
            {
                self.just_partial_committed = false;
                let pos = self.cursor_byte.min(self.raw_buffer.len());
                let ch = (b'0' + d) as char;
                self.raw_buffer.insert(pos, ch);
                self.cursor_byte = pos + 1;
                self.recompute_candidates();
                self.current_outcome(true, None)
            }
            KeyInput::Char(c) if is_punctuation(c) => {
                // Commit the currently highlighted candidate (not hardcoded #0!) + smart punctuation.
                let abs = self.page_index * self.config.page_size.max(1) + self.selected_in_page;
                let commit_opt = self.commit_candidate_at(abs);
                if let Some(mut commit) = commit_opt {
                    let punct = self.map_smart_punctuation(c, &commit);
                    commit.push_str(&punct);
                    self.push_context_token(punct);
                    self.active_predictions.clear();
                    self.current_outcome(true, Some(commit))
                } else {
                    // Highlighted item was a partial fragment lock: keep composing without losing punctuation.
                    self.current_outcome(true, None)
                }
            }
            KeyInput::Char(c) => {
                // Non-letter character commits highlighted candidate and passes char cleanly.
                let abs = self.page_index * self.config.page_size.max(1) + self.selected_in_page;
                if let Some(mut commit) = self.commit_candidate_at(abs) {
                    commit.push(c);
                    self.push_context_token(c.to_string());
                    self.active_predictions.clear();
                    self.current_outcome(true, Some(commit))
                } else {
                    self.current_outcome(true, None)
                }
            }
            KeyInput::Space => {
                let abs = self.page_index * self.config.page_size.max(1) + self.selected_in_page;
                let commit = self.commit_candidate_at(abs);
                self.current_outcome(true, commit)
            }
            KeyInput::Tab => {
                let abs = self.page_index * self.config.page_size.max(1) + self.selected_in_page;
                let commit = self.commit_candidate_at(abs);
                self.current_outcome(true, commit)
            }
            KeyInput::CursorLeft => {
                if self.cursor_byte > 0 {
                    self.cursor_byte -= 1;
                }
                self.current_outcome(true, None)
            }
            KeyInput::CursorRight => {
                if self.cursor_byte < self.raw_buffer.len() {
                    self.cursor_byte += 1;
                }
                self.current_outcome(true, None)
            }
            KeyInput::CursorHome => {
                self.cursor_byte = 0;
                self.current_outcome(true, None)
            }
            KeyInput::CursorEnd => {
                self.cursor_byte = self.raw_buffer.len();
                self.current_outcome(true, None)
            }
            KeyInput::Delete => {
                let pos = self.cursor_byte.min(self.raw_buffer.len());
                if pos < self.raw_buffer.len() {
                    self.just_partial_committed = false;
                    self.raw_buffer.remove(pos);
                    if self.raw_buffer.is_empty() && self.locked_segments.is_empty() {
                        self.candidates.clear();
                        self.refresh_proactive_predictions();
                    } else if !self.raw_buffer.is_empty() {
                        self.recompute_candidates();
                    }
                }
                self.current_outcome(true, None)
            }
            KeyInput::PageNext => {
                let ps = self.config.page_size.max(1);
                let total = self.candidates.len().div_ceil(ps);
                if self.page_index + 1 < total {
                    self.page_index += 1;
                    self.selected_in_page = 0;
                }
                self.current_outcome(true, None)
            }
            KeyInput::PagePrev => {
                if self.page_index > 0 {
                    self.page_index -= 1;
                    self.selected_in_page = 0;
                }
                self.current_outcome(true, None)
            }
            KeyInput::SelectNext => {
                let ps = self.config.page_size.max(1);
                let page_start = self.page_index * ps;
                let page_len = self.candidates.len().saturating_sub(page_start).min(ps);
                if self.selected_in_page + 1 < page_len {
                    self.selected_in_page += 1;
                } else {
                    let total = self.candidates.len().div_ceil(ps);
                    if self.page_index + 1 < total {
                        self.page_index += 1;
                        self.selected_in_page = 0;
                    }
                }
                self.current_outcome(true, None)
            }
            KeyInput::SelectPrev => {
                let ps = self.config.page_size.max(1);
                if self.selected_in_page > 0 {
                    self.selected_in_page -= 1;
                } else if self.page_index > 0 {
                    self.page_index -= 1;
                    let page_start = self.page_index * ps;
                    let page_len = self.candidates.len().saturating_sub(page_start).min(ps);
                    self.selected_in_page = page_len.saturating_sub(1);
                }
                self.current_outcome(true, None)
            }
            KeyInput::Digit(d) => {
                let ps = self.config.page_size.max(1);
                if (1..=9).contains(&d) && (d as usize) <= ps {
                    let abs = self.page_index * ps + (d - 1) as usize;
                    if abs < self.candidates.len() {
                        let commit = self.commit_candidate_at(abs);
                        return self.current_outcome(true, commit);
                    }
                }
                self.current_outcome(true, None)
            }
            KeyInput::SelectCandidate(slot) => {
                let ps = self.config.page_size.max(1);
                if slot < ps {
                    let abs = self.page_index * ps + slot;
                    if abs < self.candidates.len() {
                        let commit = self.commit_candidate_at(abs);
                        return self.current_outcome(true, commit);
                    }
                }
                self.current_outcome(true, None)
            }
            KeyInput::Enter => {
                // Enter commits any locked Chinese prefix + raw ASCII buffer literally.
                let prefix = self.locked_prefix_text();
                self.locked_segments.clear();
                self.just_partial_committed = false;
                let raw = std::mem::take(&mut self.raw_buffer);
                self.cursor_byte = 0;
                self.candidates.clear();
                let combined = format!("{prefix}{raw}");
                self.record_raw_commit(&combined);
                self.refresh_proactive_predictions();
                self.current_outcome(true, Some(combined))
            }
            KeyInput::Backspace => {
                if self.just_partial_committed && !self.locked_segments.is_empty() {
                    // 1-key Backspace undo right after a partial selection restores the exact preedit!
                    if let Some((_, seg_raw, _)) = self.locked_segments.pop() {
                        let seg_len = seg_raw.len();
                        self.raw_buffer = format!("{seg_raw}{}", self.raw_buffer);
                        self.cursor_byte = (self.cursor_byte + seg_len).min(self.raw_buffer.len());
                    }
                    self.just_partial_committed = false;
                    self.recompute_candidates();
                } else {
                    self.just_partial_committed = false;
                    let pos = self.cursor_byte.min(self.raw_buffer.len());
                    if pos > 0 {
                        self.raw_buffer.remove(pos - 1);
                        self.cursor_byte = pos - 1;
                    } else if let Some((_, seg_raw, _)) = self.locked_segments.pop() {
                        let seg_len = seg_raw.len();
                        self.raw_buffer = format!("{seg_raw}{}", self.raw_buffer);
                        self.cursor_byte = seg_len;
                    }
                    if self.raw_buffer.is_empty() {
                        if let Some((_, seg_raw, _)) = self.locked_segments.pop() {
                            self.cursor_byte = seg_raw.len();
                            self.raw_buffer = seg_raw;
                            self.recompute_candidates();
                        } else {
                            self.candidates.clear();
                            self.refresh_proactive_predictions();
                        }
                    } else {
                        self.recompute_candidates();
                    }
                }
                self.current_outcome(true, None)
            }
            KeyInput::Escape => {
                self.raw_buffer.clear();
                self.cursor_byte = 0;
                self.locked_segments.clear();
                self.just_partial_committed = false;
                self.candidates.clear();
                self.page_index = 0;
                self.selected_in_page = 0;
                self.active_predictions.clear();
                self.current_outcome(true, None)
            }
            KeyInput::BanCandidate(idx) => {
                let slot = if idx == 0 { self.selected_in_page } else { idx };
                let abs = self.page_index * self.config.page_size.max(1) + slot;
                if let Some(c) = self.candidates.get(abs).cloned() {
                    self.memory.ban_candidate(&c.text);
                    self.recompute_candidates();
                }
                self.current_outcome(true, None)
            }
            KeyInput::BanSlot(slot) => {
                let abs = self.page_index * self.config.page_size.max(1) + slot;
                if let Some(c) = self.candidates.get(abs).cloned() {
                    self.memory.ban_candidate(&c.text);
                    self.recompute_candidates();
                }
                self.current_outcome(true, None)
            }
            KeyInput::ToggleProactivePrediction => unreachable!(),
        }
    }

    fn handle_key_prediction_mode(&mut self, key: KeyInput) -> EngineOutcome {
        match key {
            // Tab accepts the currently highlighted proactive prediction (default #1) AND chains!
            KeyInput::Tab => {
                let idx = self
                    .selected_in_page
                    .min(self.active_predictions.len().saturating_sub(1));
                let commit = self.accept_prediction_at(idx);
                self.current_outcome(true, commit)
            }
            // Arrow keys move highlight across proactive predictions so Tab or Ctrl+Del acts on it!
            KeyInput::SelectNext => {
                if !self.active_predictions.is_empty() {
                    self.selected_in_page = (self.selected_in_page + 1) % self.active_predictions.len();
                }
                self.current_outcome(true, None)
            }
            KeyInput::SelectPrev => {
                if !self.active_predictions.is_empty() {
                    self.selected_in_page = if self.selected_in_page == 0 {
                        self.active_predictions.len() - 1
                    } else {
                        self.selected_in_page - 1
                    };
                }
                self.current_outcome(true, None)
            }
            // Digit 1..=5 accepts prediction #k and chains!
            KeyInput::Digit(d) => {
                if (1..=9).contains(&d) {
                    let idx = (d - 1) as usize;
                    if idx < self.active_predictions.len() {
                        let commit = self.accept_prediction_at(idx);
                        return self.current_outcome(true, commit);
                    }
                }
                // Unmatched digit passes straight through to the app!
                self.active_predictions.clear();
                self.selected_in_page = 0;
                self.passthrough()
            }
            // Mouse click on prediction pill #slot accepts & chains cleanly!
            KeyInput::SelectCandidate(slot) => {
                if slot < self.active_predictions.len() {
                    let commit = self.accept_prediction_at(slot);
                    return self.current_outcome(true, commit);
                }
                self.active_predictions.clear();
                self.selected_in_page = 0;
                self.passthrough()
            }
            // Typing a letter smoothly transitions into normal conversion while filtering predictions!
            KeyInput::Char(c) if c.is_ascii_alphabetic() => {
                self.raw_buffer.push(c);
                self.cursor_byte = self.raw_buffer.len();
                self.recompute_candidates();
                self.active_predictions.clear();
                self.current_outcome(true, None)
            }
            // Ctrl+Del bans the highlighted prediction immediately!
            KeyInput::BanCandidate(idx) => {
                let slot = if idx == 0 { self.selected_in_page } else { idx };
                if let Some(p) = self.active_predictions.get(slot).cloned() {
                    self.memory.ban_candidate(&p.text);
                    self.refresh_proactive_predictions();
                }
                self.current_outcome(true, None)
            }
            KeyInput::BanSlot(slot) => {
                if let Some(p) = self.active_predictions.get(slot).cloned() {
                    self.memory.ban_candidate(&p.text);
                    self.refresh_proactive_predictions();
                }
                self.current_outcome(true, None)
            }
            // Escape dismisses the prediction popup cleanly.
            KeyInput::Escape => {
                self.active_predictions.clear();
                self.selected_in_page = 0;
                self.current_outcome(true, None)
            }
            // Backspace dismisses predictions, records negative signal if user is erasing last commit,
            // and passes Backspace straight through to the host app!
            KeyInput::Backspace => {
                self.active_predictions.clear();
                if let Some((prev1, top)) = self.last_commit_top1.take() {
                    self.memory.record_skip(prev1.as_deref(), &top);
                }
                self.left_context.pop();
                self.passthrough()
            }
            // Punctuation dismisses predictions and applies smart ZH/EN punctuation.
            KeyInput::Char(c) if is_punctuation(c) => {
                self.active_predictions.clear();
                let last = self.left_context.last().cloned().unwrap_or_default();
                let punct = self.map_smart_punctuation(c, &last);
                self.push_context_token(punct.clone());
                self.current_outcome(true, Some(punct))
            }
            // CRITICAL UX RULE: Space, Enter, and other keys NEVER get hijacked in Prediction Mode!
            // Dismiss popup and let the key pass straight through to the host app.
            KeyInput::Space => {
                self.active_predictions.clear();
                // Track user-inserted space so smart_spacing never emits double spaces!
                self.push_context_token(" ".to_string());
                self.passthrough()
            }
            KeyInput::Enter => {
                self.active_predictions.clear();
                self.left_context.clear();
                self.passthrough()
            }
            KeyInput::Char(c) if c.is_ascii_digit() => {
                self.active_predictions.clear();
                self.push_context_token(c.to_string());
                self.passthrough()
            }
            KeyInput::PageNext
            | KeyInput::PagePrev
            | KeyInput::CursorLeft
            | KeyInput::CursorRight
            | KeyInput::CursorHome
            | KeyInput::CursorEnd
            | KeyInput::Delete
            | KeyInput::Char(_) => {
                self.active_predictions.clear();
                self.selected_in_page = 0;
                self.passthrough()
            }
            KeyInput::ToggleProactivePrediction => unreachable!(),
        }
    }

    fn handle_key_idle(&mut self, key: KeyInput) -> EngineOutcome {
        match key {
            KeyInput::Char(c) if c.is_ascii_alphabetic() => {
                self.raw_buffer.push(c);
                self.cursor_byte = self.raw_buffer.len();
                self.recompute_candidates();
                self.current_outcome(true, None)
            }
            KeyInput::Char(c) if c.is_ascii_digit() => {
                // Track idle digits so `价格3.14` / `10:30` keep ASCII `.` and `:`!
                self.push_context_token(c.to_string());
                self.passthrough()
            }
            KeyInput::Digit(d) => {
                self.push_context_token(((b'0' + d) as char).to_string());
                self.passthrough()
            }
            KeyInput::Space => {
                self.push_context_token(" ".to_string());
                self.passthrough()
            }
            KeyInput::Char(c) if is_punctuation(c) => {
                let last = self.left_context.last().cloned().unwrap_or_default();
                let punct = self.map_smart_punctuation(c, &last);
                if punct.len() == 1 && punct.starts_with(c) {
                    self.push_context_token(punct);
                    self.passthrough()
                } else {
                    self.push_context_token(punct.clone());
                    self.current_outcome(true, Some(punct))
                }
            }
            KeyInput::Backspace => {
                if let Some((prev1, top)) = self.last_commit_top1.take() {
                    self.memory.record_skip(prev1.as_deref(), &top);
                }
                self.left_context.pop();
                self.passthrough()
            }
            KeyInput::Enter => {
                self.left_context.clear();
                self.passthrough()
            }
            _ => self.passthrough(),
        }
    }

    fn recompute_candidates(&mut self) {
        // Compute first-letter prediction boost if user just transitioned from Prediction Mode.
        let filtered_preds = if self.raw_buffer.len() <= 2 && !self.active_predictions.is_empty() {
            let lower = self.raw_buffer.to_ascii_lowercase();
            let zh_matches: Vec<String> = self
                .zh_lexicon
                .lookup_first_char_abbrev(&lower)
                .iter()
                .map(|e| e.text.clone())
                .chain(
                    self.zh_lexicon
                        .lookup_tail_prefix(&[], &lower, 8)
                        .into_iter()
                        .map(|e| e.text),
                )
                .collect();
            ProactivePredictor::filter_for_typed_prefix(
                &self.active_predictions,
                &self.raw_buffer,
                &zh_matches,
            )
        } else {
            Vec::new()
        };

        self.page_index = 0;
        self.selected_in_page = 0;
        let eff_ctx = self.effective_left_context();
        self.candidates = decode_bilingual_lattice(
            &self.raw_buffer,
            &eff_ctx,
            self.app_context,
            &self.zh_lexicon,
            &self.en_trie,
            &self.lm,
            &self.memory,
            &filtered_preds,
            &self.config.decoder,
        );
    }

    fn commit_candidate_at(&mut self, idx: usize) -> Option<String> {
        let chosen = self.candidates.get(idx)?.clone();

        // Partial multi-word selection: lock chosen prefix into active composition and keep editing the tail!
        if chosen.consumed_bytes > 0
            && chosen.consumed_bytes < self.raw_buffer.len()
            && self.raw_buffer.is_char_boundary(chosen.consumed_bytes)
        {
            let split = chosen.consumed_bytes;
            let consumed_raw = self.raw_buffer[..split].to_string();
            let rest = self.raw_buffer[split..].trim_start_matches('\'').to_string();
            if !rest.is_empty() {
                self.locked_segments
                    .push((chosen.text, consumed_raw, chosen.tokens));
                self.raw_buffer = rest;
                self.cursor_byte = self.raw_buffer.len();
                self.just_partial_committed = true;
                self.recompute_candidates();
                return None;
            }
        }

        let top1 = self.candidates.first().map(|c| c.text.clone());
        let prev2 = self.prev_context(2).map(str::to_string);
        let prev1 = self.prev_context(1).map(str::to_string);

        // Layer 2: If user skipped candidate #1 in favor of a lower candidate, demote #1!
        if idx > 0 {
            if let Some(ref skipped) = top1 {
                if skipped != &chosen.text {
                    self.memory.record_skip(prev1.as_deref(), skipped);
                }
            }
        }

        let ctx_vec = self.lm.embed_context(prev2.as_deref(), prev1.as_deref());
        let raw_tail = std::mem::take(&mut self.raw_buffer);
        self.cursor_byte = 0;
        let locked = std::mem::take(&mut self.locked_segments);
        self.just_partial_committed = false;
        self.candidates.clear();
        self.page_index = 0;
        self.selected_in_page = 0;

        let mut full_raw = String::new();
        let mut full_tokens: Vec<String> = Vec::new();
        let mut full_text = String::new();
        for (seg_text, seg_raw, seg_toks) in locked {
            full_text.push_str(&seg_text);
            full_raw.push_str(&seg_raw);
            full_tokens.extend(seg_toks);
        }
        full_text.push_str(&chosen.text);
        full_raw.push_str(&raw_tail);
        full_tokens.extend(chosen.tokens);

        let commit_text = self.format_with_boundary_spacing(&full_text);
        self.memory.record_commit(
            Some(&full_raw),
            &full_text,
            &full_tokens,
            &self.left_context,
            self.app_context,
            ctx_vec,
        );

        self.last_commit_top1 = Some((prev1, full_text));
        self.consecutive_pred_accepts = 0;
        for tok in &full_tokens {
            self.push_context_token(tok.clone());
        }

        // Trigger proactive post-commit auto-prediction immediately!
        self.refresh_proactive_predictions();
        Some(commit_text)
    }

    fn accept_prediction_at(&mut self, idx: usize) -> Option<String> {
        let pred = self.active_predictions.get(idx)?.clone();
        let prev2 = self.prev_context(2).map(str::to_string);
        let prev1 = self.prev_context(1).map(str::to_string);
        let ctx_vec = self.lm.embed_context(prev2.as_deref(), prev1.as_deref());

        let commit_text = self.format_with_boundary_spacing(&pred.text);
        // Only reinforce the first user-initiated Tab acceptance into personal memory —
        // never self-reinforce repeated Tab-chain accepts into permanent loops!
        if self.consecutive_pred_accepts == 0 {
            self.memory.record_commit(
                None,
                &pred.text,
                &pred.tokens,
                &self.left_context,
                self.app_context,
                ctx_vec,
            );
        }
        self.consecutive_pred_accepts += 1;

        self.last_commit_top1 = Some((prev1, pred.text.clone()));
        for tok in &pred.tokens {
            self.push_context_token(tok.clone());
        }

        // Chain straight into the next proactive prediction based on everything committed so far!
        // Anti-loop guards in `predictor.rs` prevent repetition cycles; cap at 12 hops as a hard safety net.
        if self.consecutive_pred_accepts < 12 {
            self.refresh_proactive_predictions_chained(true);
        } else {
            self.active_predictions.clear();
        }
        Some(commit_text)
    }

    fn record_raw_commit(&mut self, raw: &str) {
        let prev2 = self.prev_context(2).map(str::to_string);
        let prev1 = self.prev_context(1).map(str::to_string);
        let ctx_vec = self.lm.embed_context(prev2.as_deref(), prev1.as_deref());
        // Pass `raw_input: None` so pressing Enter to commit literal ASCII NEVER hijacks
        // `pinyin_overrides` (e.g. Enter on `women` won't make `"women"` beat `"我们"`!).
        self.memory.record_commit(
            None,
            raw,
            &[raw.to_string()],
            &self.left_context,
            self.app_context,
            ctx_vec,
        );
        self.push_context_token(raw.to_string());
    }

    fn refresh_proactive_predictions(&mut self) {
        self.refresh_proactive_predictions_chained(false);
    }

    fn refresh_proactive_predictions_chained(&mut self, is_chained: bool) {
        let mut preds = self.predictor.predict_with_chaining(
            &self.left_context,
            self.app_context,
            self.is_password_field,
            &self.lm,
            &self.memory,
            &self.config.prediction,
            is_chained,
        );
        match self.config.decoder.script_mode {
            script::ScriptMode::Simplified => {
                preds.retain(|p| script::matches_script_mode(&p.text, script::ScriptMode::Simplified));
            }
            script::ScriptMode::Traditional => {
                let mut seen = std::collections::HashSet::new();
                for p in &mut preds {
                    p.text = script::to_traditional(&p.text);
                }
                preds.retain(|p| seen.insert(p.text.clone()));
            }
            script::ScriptMode::Both => {
                preds.retain(|p| !script::is_mixed_script_hybrid(&p.text));
            }
        }
        self.active_predictions = preds;
        self.selected_in_page = 0;
    }

    fn format_with_boundary_spacing(&self, next_text: &str) -> String {
        if !self.config.decoder.smart_spacing || next_text.is_empty() {
            return next_text.to_string();
        }
        let Some(prev) = self.left_context.last() else {
            return next_text.to_string();
        };
        let Some(prev_c) = prev.chars().last() else {
            return next_text.to_string();
        };
        let Some(next_c) = next_text.chars().next() else {
            return next_text.to_string();
        };
        let prev_ascii = prev_c.is_ascii_alphanumeric();
        let next_ascii = next_c.is_ascii_alphanumeric();
        let prev_cjk = is_cjk(prev_c);
        let next_cjk = is_cjk(next_c);
        if (prev_ascii && next_ascii) || (prev_cjk && next_ascii) || (prev_ascii && next_cjk) {
            format!(" {next_text}")
        } else {
            next_text.to_string()
        }
    }

    fn map_smart_punctuation(&mut self, c: char, prev_text: &str) -> String {
        if !self.config.smart_punctuation {
            return c.to_string();
        }
        let prev_is_zh = prev_text.chars().last().is_some_and(is_cjk_or_zh_punct);
        // Allow opening/Chinese-specific marks (`"`, `'`, `(`, `<`, `[`, `\`, `^`, `$`) at the start of an
        // empty line outside code editors so users can immediately type `“你好”`, `（注）`, or `《三体》`!
        let allow_start_of_line = prev_text.is_empty()
            && self.app_context != AppContext::Code
            && matches!(c, '"' | '\'' | '(' | '<' | '[' | '\\' | '^' | '$');
        if !prev_is_zh && !allow_start_of_line {
            return c.to_string();
        }
        match c {
            '.' => "。".to_string(),
            ',' => "，".to_string(),
            '?' => "？".to_string(),
            '!' => "！".to_string(),
            ':' => "：".to_string(),
            ';' => "；".to_string(),
            '(' => "（".to_string(),
            ')' => "）".to_string(),
            '\\' => "、".to_string(),
            '<' => "《".to_string(),
            '>' => "》".to_string(),
            '[' => "【".to_string(),
            ']' => "】".to_string(),
            '^' => "……".to_string(),
            '_' => "——".to_string(),
            '$' => "￥".to_string(),
            '"' => {
                self.double_quote_open = !self.double_quote_open;
                let corner = self.config.traditional_corner_quotes
                    && self.config.decoder.script_mode == script::ScriptMode::Traditional;
                if self.double_quote_open {
                    if corner { "「" } else { "“" }.to_string()
                } else {
                    if corner { "」" } else { "”" }.to_string()
                }
            }
            '\'' => {
                self.single_quote_open = !self.single_quote_open;
                let corner = self.config.traditional_corner_quotes
                    && self.config.decoder.script_mode == script::ScriptMode::Traditional;
                if self.single_quote_open {
                    if corner { "『" } else { "‘" }.to_string()
                } else {
                    if corner { "』" } else { "’" }.to_string()
                }
            }
            _ => c.to_string(),
        }
    }

    fn push_context_token(&mut self, tok: String) {
        if tok.is_empty() {
            return;
        }
        self.left_context.push(tok);
        if self.left_context.len() > self.config.context_window_tokens {
            let drain = self.left_context.len() - self.config.context_window_tokens;
            self.left_context.drain(0..drain);
        }
    }

    fn prev_context(&self, back: usize) -> Option<&str> {
        if self.left_context.len() >= back {
            Some(self.left_context[self.left_context.len() - back].as_str())
        } else {
            None
        }
    }

    fn passthrough(&self) -> EngineOutcome {
        EngineOutcome {
            consumed: false,
            commit: None,
            preedit: String::new(),
            preedit_cursor_chars: 0,
            locked_prefix_chars: 0,
            inline_text: None,
            ghost_preview: None,
            prediction_mode: false,
            page_index: 0,
            selected_index: 0,
            total_pages: 0,
            candidates: Vec::new(),
        }
    }

    fn current_outcome(&self, consumed: bool, commit: Option<String>) -> EngineOutcome {
        if self.is_composing() {
            let ps = self.config.page_size.clamp(1, 9);
            let total_pages = self.candidates.len().div_ceil(ps);
            let start = (self.page_index * ps).min(self.candidates.len());
            let end = (start + ps).min(self.candidates.len());
            let visible_len = end.saturating_sub(start);
            let selected_index = self.selected_in_page.min(visible_len.saturating_sub(1));
            let locked = self.locked_prefix_text();
            let locked_prefix_chars = locked.chars().count();
            let formatted_raw = format_preedit(&self.raw_buffer);
            let preedit = format!("{locked}{formatted_raw}");
            // Map `self.cursor_byte` in `raw_buffer` to character offset in `preedit`.
            let raw_cursor_chars = map_raw_byte_to_formatted_chars(&self.raw_buffer, &formatted_raw, self.cursor_byte);
            let preedit_cursor_chars = locked_prefix_chars + raw_cursor_chars;
            let page_cands = self.candidates[start..end].to_vec();
            let inline_text = if self.config.inline_preview {
                page_cands
                    .get(selected_index)
                    .map(|c| format!("{locked}{}", c.text))
            } else {
                None
            };
            EngineOutcome {
                consumed,
                commit,
                preedit,
                preedit_cursor_chars,
                locked_prefix_chars,
                inline_text,
                ghost_preview: None,
                prediction_mode: false,
                page_index: self.page_index,
                selected_index,
                total_pages,
                candidates: page_cands,
            }
        } else if !self.active_predictions.is_empty() {
            let sel = self
                .selected_in_page
                .min(self.active_predictions.len().saturating_sub(1));
            let ghost_preview = if self.config.prediction.style == PredictionStyle::InlineGhostAndStrip
            {
                self.active_predictions.get(sel).map(|p| p.text.clone())
            } else {
                None
            };
            let candidates = self
                .active_predictions
                .iter()
                .map(|p| DecodedCandidate {
                    text: p.text.clone(),
                    hint: String::new(),
                    tokens: p.tokens.clone(),
                    score: p.confidence,
                    lang: p.lang,
                    consumed_bytes: 0,
                    is_prediction: true,
                })
                .collect();
            EngineOutcome {
                consumed,
                commit,
                preedit: String::new(),
                preedit_cursor_chars: 0,
                locked_prefix_chars: 0,
                inline_text: None,
                ghost_preview,
                prediction_mode: true,
                page_index: 0,
                selected_index: sel,
                total_pages: 1,
                candidates,
            }
        } else {
            EngineOutcome {
                consumed,
                commit,
                preedit: String::new(),
                preedit_cursor_chars: 0,
                locked_prefix_chars: 0,
                inline_text: None,
                ghost_preview: None,
                prediction_mode: false,
                page_index: 0,
                selected_index: 0,
                total_pages: 0,
                candidates: Vec::new(),
            }
        }
    }
}

/// Map a byte offset inside `raw` to the corresponding character index inside `formatted`
/// (which may contain extra `'` syllable separators inserted by `format_preedit`).
fn map_raw_byte_to_formatted_chars(raw: &str, formatted: &str, raw_byte: usize) -> usize {
    let target = raw_byte.min(raw.len());
    if target == raw.len() {
        return formatted.chars().count();
    }
    let mut raw_idx = 0usize;
    let mut fmt_chars = 0usize;
    let raw_bytes = raw.as_bytes();
    for ch in formatted.chars() {
        if raw_idx >= target {
            break;
        }
        if raw_idx < raw_bytes.len() && ch as u32 == raw_bytes[raw_idx] as u32 {
            raw_idx += 1;
        } else if ch == '\'' && (raw_idx >= raw_bytes.len() || raw_bytes[raw_idx] != b'\'') {
            // Synthetic separator inserted by `format_preedit`; advance formatted char count only.
        } else {
            raw_idx += ch.len_utf8().min(raw_bytes.len() - raw_idx);
        }
        fmt_chars += 1;
    }
    fmt_chars
}

fn is_punctuation(c: char) -> bool {
    matches!(
        c,
        '.' | ',' | '?' | '!' | ':' | ';' | '(' | ')' | '\\' | '<' | '>' | '[' | ']' | '"' | '\'' | '^' | '_' | '$'
    )
}

/// Returns `true` for CJK ideographs OR full-width Chinese punctuation so chained Chinese
/// punctuation (e.g., `《三体》，` or `“你好”！`) stays in full-width Chinese mode.
pub fn is_cjk_or_zh_punct(c: char) -> bool {
    is_cjk(c)
        || matches!(
            c,
            '。' | '，' | '？' | '！' | '：' | '；' | '（' | '）' | '【' | '】' | '《' | '》' | '、' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』' | '…' | '—' | '￥'
        )
}

/// Returns true while the user is typing a `uXXXX` / `uXXXXX` Unicode hex lookup
/// (e.g., `u`, `u3`, `u30`, `u30e`, `u30ed`, `u30ede` -> `𰻞`).
fn is_unicode_hex_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() >= 7 {
        return false;
    }
    (bytes[0] == b'u' || bytes[0] == b'U') && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

pub fn token_lang_label(lang: TokenLang) -> &'static str {
    match lang {
        TokenLang::Chinese => "ZH",
        TokenLang::English => "EN",
        TokenLang::Mixed => "ZH+EN",
    }
}

/// Convenience helper for checking what language a string primarily belongs to.
pub fn detect_lang(text: &str) -> TokenLang {
    classify_text_lang(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_word(engine: &mut ImeEngine, s: &str) -> EngineOutcome {
        let mut last = engine.passthrough();
        for c in s.chars() {
            last = engine.handle_key(KeyInput::Char(c));
        }
        last
    }

    #[test]
    fn converts_full_simplified_chinese_sentence() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        let out = type_word(&mut engine, "jintiantianqizhenhao");
        assert!(!out.candidates.is_empty());
        assert_eq!(out.candidates[0].text, "今天天气真好");
    }

    #[test]
    fn converts_abbreviated_pinyin() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        let out = type_word(&mut engine, "sm");
        assert!(out.candidates.iter().any(|c| c.text == "什么"));

        engine.handle_key(KeyInput::Escape);
        let out2 = type_word(&mut engine, "wm");
        assert!(out2.candidates.iter().any(|c| c.text == "我们"));
    }

    #[test]
    fn handles_seamless_english_and_mixed_code_switching() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.set_app_context(AppContext::Code, false);

        // Pure English without Shift
        let en = type_word(&mut engine, "benchmark");
        assert_eq!(en.candidates[0].text, "benchmark");

        // Mixed Simplified ZH + English in one stream!
        engine.handle_key(KeyInput::Escape);
        let mixed = type_word(&mut engine, "zhegebugzenmefix");
        assert_eq!(mixed.candidates[0].text, "这个 bug 怎么 fix");
    }

    #[test]
    fn proactive_post_commit_prediction_and_chaining_work() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        type_word(&mut engine, "women");
        let committed = engine.handle_key(KeyInput::Space);
        assert_eq!(committed.commit.as_deref(), Some("我们"));
        assert!(committed.prediction_mode, "expected proactive predictions after commit");
        assert!(!committed.candidates.is_empty());
        assert!(committed.ghost_preview.is_some());

        // Accept #1 prediction via Tab and verify chaining continues!
        let chained = engine.handle_key(KeyInput::Tab);
        assert!(chained.consumed);
        assert!(chained.commit.is_some());

        // Space in prediction mode MUST NOT be hijacked!
        if chained.prediction_mode {
            let space = engine.handle_key(KeyInput::Space);
            assert!(!space.consumed, "Space must pass through in prediction mode");
            assert!(!space.prediction_mode);
        }
    }

    #[test]
    fn proactive_prediction_can_be_toggled_off() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.handle_key(KeyInput::ToggleProactivePrediction);
        assert!(!engine.config.prediction.enabled);

        type_word(&mut engine, "women");
        let committed = engine.handle_key(KeyInput::Space);
        assert_eq!(committed.commit.as_deref(), Some("我们"));
        assert!(!committed.prediction_mode);
        assert!(committed.candidates.is_empty());
    }

    #[test]
    fn learns_custom_word_and_personal_transitions_immediately() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.memory.teach_word("yelu", "夜录");

        let out = type_word(&mut engine, "yelu");
        assert_eq!(out.candidates[0].text, "夜录");

        // Commit `夜录` then teach a custom follow-up transition -> verify immediate recall!
        engine.handle_key(KeyInput::Space);
        engine.memory.teach_word("chaojikuai", "超级快");
        type_word(&mut engine, "chaojikuai");
        engine.handle_key(KeyInput::Space);

        // Now reset buffer, type `yelu` + commit again -> `超级快` should be proactively predicted!
        engine.reset_context();
        type_word(&mut engine, "yelu");
        let res = engine.handle_key(KeyInput::Space);
        assert!(res.prediction_mode);
        assert!(
            res.candidates.iter().any(|c| c.text == "超级快"),
            "expected personal transition 夜录 -> 超级快 in {:?}",
            res.candidates
        );
    }

    #[test]
    fn banning_candidate_removes_it_permanently() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        let out = type_word(&mut engine, "women");
        let top = out.candidates[0].text.clone();
        let after_ban = engine.handle_key(KeyInput::BanCandidate(0));
        assert!(!after_ban.candidates.iter().any(|c| c.text == top));
    }

    #[test]
    fn memory_roundtrips_to_disk() {
        let mut mem = PersonalMemory::default();
        mem.teach_word("zhitype", "智打");
        mem.ban_candidate("坏词");
        let tmp = std::env::temp_dir().join("ime_core_test_memory.ime-mem");
        mem.save_to_file(&tmp).unwrap();
        let loaded = PersonalMemory::load_from_file(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert!(loaded.is_banned("坏词"));
        assert!(loaded
            .lookup_pinyin_override("zhitype")
            .iter()
            .any(|(w, _)| w == "智打"));
    }

    #[test]
    fn pure_english_does_not_trigger_proactive_prediction() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.set_app_context(AppContext::Code, false);
        type_word(&mut engine, "hello");
        let committed = engine.handle_key(KeyInput::Space);
        assert_eq!(committed.commit.as_deref(), Some("hello"));
        assert!(
            !committed.prediction_mode,
            "pure English typing must stay quiet and never pop up predictions"
        );
        assert!(committed.candidates.is_empty());

        // Even inside Chinese context, proactive predictions must be Chinese-only (no English next words).
        engine.reset_context();
        type_word(&mut engine, "zhege");
        let zh = engine.handle_key(KeyInput::Space);
        assert!(zh.prediction_mode);
        assert!(
            zh.candidates.iter().all(|c| c.lang == TokenLang::Chinese),
            "proactive predictions must be strictly Chinese-only, got {:?}",
            zh.candidates
        );
    }

    #[test]
    fn binary_dict_roundtrips() {
        let engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        let tmp = std::env::temp_dir().join("ime_test_seed.imedict");
        let saved = engine.save_binary_dict(&tmp).unwrap();
        let mut reloaded = ImeEngine::empty(EngineConfig::default());
        let loaded = reloaded.load_binary_dict(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(saved.zh_entries, loaded.zh_entries);
        assert_eq!(saved.en_words, loaded.en_words);
        assert_eq!(saved.bigrams, loaded.bigrams);
        assert_eq!(saved.trigrams, loaded.trigrams);
        assert_eq!(
            reloaded.decode_stateless("jintiantianqizhenhao", &[])[0].text,
            "今天天气真好"
        );
    }

    #[test]
    fn finds_rare_unicode_ext_g_characters_and_hex_codes() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        // Default ScriptMode::Simplified shows ONLY Simplified 𰻞, never Traditional 𰻝!
        let biang = engine.decode_stateless("biang", &[]);
        assert_eq!(biang[0].text, "𰻞");
        assert!(!biang.iter().any(|c| c.text == "𰻝"));

        let noodles = engine.decode_stateless("biangbiangmian", &[]);
        assert_eq!(noodles[0].text, "𰻞𰻞面");
        // No mixed S+T hybrids and raw ASCII fallback is NOT crowding slot #2!
        assert!(!noodles.iter().any(|c| c.text == "𰻞𰻝面" || c.text == "𰻝𰻞面" || c.text == "𰻝𰻝面"));

        // Direct Unicode hex lookup bypasses script filter so ANY codepoint can be typed!
        let hex = engine.decode_stateless("u30ede", &[]);
        assert_eq!(hex[0].text, "𰻞");
        let hex_trad = engine.decode_stateless("u30edd", &[]);
        assert_eq!(hex_trad[0].text, "𰻝");
        assert!(is_cjk('𰻞'));
        assert!(is_cjk('𱿗'));

        // ScriptMode::Traditional converts phrases and shows Traditional 𰻝
        engine.config.decoder.script_mode = script::ScriptMode::Traditional;
        let biang_t = engine.decode_stateless("biang", &[]);
        assert_eq!(biang_t[0].text, "𰻝");
        assert!(!biang_t.iter().any(|c| c.text == "𰻞"));
        let sent_t = engine.decode_stateless("womenmingtianqugongsi", &[]);
        assert_eq!(sent_t[0].text, "我們明天去公司");

        // ScriptMode::Both shows both 𰻞 and 𰻝 for single syllable, but STILL suppresses mixed hybrids!
        engine.config.decoder.script_mode = script::ScriptMode::Both;
        let biang_b = engine.decode_stateless("biang", &[]);
        assert!(biang_b.iter().any(|c| c.text == "𰻞"));
        assert!(biang_b.iter().any(|c| c.text == "𰻝"));
        let noodles_b = engine.decode_stateless("biangbiangmian", &[]);
        assert!(!noodles_b.iter().any(|c| c.text == "𰻞𰻝面" || c.text == "𰻝𰻞面"));

        // Live keystroke sequence with KeyInput::Digit(3) and KeyInput::Char('0')
        engine.config.decoder.script_mode = script::ScriptMode::Simplified;
        engine.handle_key(KeyInput::Char('u'));
        engine.handle_key(KeyInput::Digit(3));
        engine.handle_key(KeyInput::Char('0'));
        engine.handle_key(KeyInput::Char('e'));
        engine.handle_key(KeyInput::Char('d'));
        let pre = engine.handle_key(KeyInput::Char('e'));
        assert_eq!(pre.candidates[0].text, "𰻞");
        let committed = engine.handle_key(KeyInput::Space);
        assert_eq!(committed.commit.as_deref(), Some("𰻞"));
    }

    #[test]
    fn candidate_paging_navigates_and_commits_active_page() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        let p0 = type_word(&mut engine, "shi");
        assert_eq!(p0.page_index, 0);
        if p0.total_pages > 1 {
            let first_page_top = p0.candidates[0].text.clone();
            let p1 = engine.handle_key(KeyInput::PageNext);
            assert_eq!(p1.page_index, 1);
            assert_ne!(p1.candidates[0].text, first_page_top);

            let back = engine.handle_key(KeyInput::PagePrev);
            assert_eq!(back.page_index, 0);
            assert_eq!(back.candidates[0].text, first_page_top);

            // Arrow navigation: Right moves highlight across page boundary, Space commits highlighted item
            let r1 = engine.handle_key(KeyInput::SelectNext);
            assert_eq!(r1.page_index, 0);
            assert_eq!(r1.selected_index, 1);
            let target = r1.candidates[1].text.clone();
            let committed = engine.handle_key(KeyInput::Space);
            assert_eq!(committed.commit.as_deref(), Some(target.as_str()));
        }
    }

    #[test]
    fn proactive_prediction_never_creates_endless_loops() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        // Intentionally inject a bidirectional 2-word cycle (觉得 <-> 你) into personal memory
        engine.memory.record_commit(None, "你", &["你".into()], &["觉得".into()], AppContext::Chat, [0i8; 64]);
        engine.memory.record_commit(None, "你", &["你".into()], &["觉得".into()], AppContext::Chat, [0i8; 64]);
        engine.memory.record_commit(None, "觉得", &["觉得".into()], &["你".into()], AppContext::Chat, [0i8; 64]);
        engine.memory.record_commit(None, "觉得", &["觉得".into()], &["你".into()], AppContext::Chat, [0i8; 64]);
        engine.set_app_context(AppContext::Chat, false);

        type_word(&mut engine, "wojuede");
        engine.handle_key(KeyInput::Space);
        let mut accepted = Vec::new();
        for _ in 0..8 {
            let out = engine.handle_key(KeyInput::Tab);
            if let Some(c) = out.commit {
                accepted.push(c);
            } else {
                break;
            }
        }
        // Must terminate cleanly without bouncing `你 -> 觉得 -> 你`!
        let joined = accepted.join("");
        assert!(!joined.contains("你觉得你"), "Found repetition loop in `{joined}`");
    }

    #[test]
    fn jianpin_beats_raw_ascii_in_code_context() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        // Seed the spoken 2-char words so built-in seed has paths for `wsndls`
        engine.zh_lexicon.insert("wo'shi", "我是", -1.4);
        engine.zh_lexicon.insert("ni'de", "你的", -1.4);
        engine.zh_lexicon.insert("lao'shi", "老师", -1.5);
        engine.en_trie.insert("ls", -2.0);
        engine.set_app_context(AppContext::Code, false);

        let out = type_word(&mut engine, "wsndls");
        assert!(
            !out.candidates.is_empty(),
            "wsndls should yield candidates"
        );
        assert_eq!(
            out.candidates[0].text, "我是你的老师",
            "6-char jianpin in Code context must put Chinese at #1, not raw ASCII or `ls`: {:?}",
            out.candidates
        );
    }

    #[test]
    fn typo_correction_recovers_transpositions_and_qwerty_neighbors() {
        let engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        assert_eq!(engine.decode_stateless("womne", &[])[0].text, "我们");
        assert_eq!(engine.decode_stateless("shenem", &[])[0].text, "什么");
        assert_eq!(engine.decode_stateless("jinitan", &[])[0].text, "今天");
        assert_eq!(engine.decode_stateless("mingtina", &[])[0].text, "明天");
        assert_eq!(engine.decode_stateless("wimen", &[])[0].text, "我们");
    }

    #[test]
    fn partial_multi_word_selection_and_one_key_backspace_undo() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        let out = type_word(&mut engine, "womenmingtianqugongsi");
        assert_eq!(out.candidates[0].text, "我们明天去公司");
        // Find a partial prefix candidate (e.g., `我们明天` or `我们`)
        let partial_idx = out
            .candidates
            .iter()
            .position(|c| c.consumed_bytes > 0 && c.consumed_bytes < "womenmingtianqugongsi".len())
            .expect("expected a partial multi-word prefix candidate");
        let chosen_partial = out.candidates[partial_idx].text.clone();

        // Pick partial candidate -> stays composing with locked Chinese prefix + remaining preedit!
        let mid = engine.handle_key(KeyInput::Digit((partial_idx + 1) as u8));
        assert!(mid.commit.is_none());
        assert!(mid.preedit.starts_with(&chosen_partial));

        // 1-key Backspace undo restores the full editable Pinyin buffer!
        let undone = engine.handle_key(KeyInput::Backspace);
        assert_eq!(undone.preedit, "wo'men'ming'tian'qu'gong'si");

        // Re-pick partial and finish with Space -> commits complete sentence cleanly!
        let _ = engine.handle_key(KeyInput::Digit((partial_idx + 1) as u8));
        let done = engine.handle_key(KeyInput::Space);
        assert_eq!(done.commit.as_deref(), Some("我们明天去公司"));
    }

    #[test]
    fn single_valid_syllable_never_splits_into_abbrev_or_tail_pairs() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        // Seed both exact single-syllable Hanzi and high-frequency 2-syllable phrases
        // whose prefix + 1-letter tail matches the single syllable (`ba'ni` vs `ban`, etc.).
        engine.zh_lexicon.insert("ban", "办", -3.2);
        engine.zh_lexicon.insert("ban", "半", -3.5);
        engine.zh_lexicon.insert("ban", "版", -3.8);
        // Simulate 15+ lower-frequency Unihan tail entries (like `湴`) that skip the top-12 beam:
        for (i, ch) in ['班', '搬', '板', '伴', '扮', '颁', '斑', '瓣', '绊', '拌', '坂', '湴'].iter().enumerate() {
            engine.zh_lexicon.insert("ban", ch.to_string(), -4.0 - (i as f32) * 0.25);
        }
        engine.zh_lexicon.insert("ba'ni", "把你", -2.0);
        engine.zh_lexicon.insert("ba'na", "把那", -2.2);

        engine.zh_lexicon.insert("jin", "进", -3.1);
        engine.zh_lexicon.insert("ji'neng", "技能", -2.1);

        engine.zh_lexicon.insert("wang", "网", -3.0);
        engine.zh_lexicon.insert("wan'guo", "玩过", -2.0);

        engine.zh_lexicon.insert("fang", "放", -3.1);
        engine.zh_lexicon.insert("fan'gui", "犯规", -2.1);

        for (py, expected_char, forbidden_split) in [
            ("ban", "办", "把你"),
            ("jin", "进", "技能"),
            ("wang", "网", "玩过"),
            ("fang", "放", "犯规"),
        ] {
            let cands = engine.decode_stateless(py, &[]);
            assert_eq!(
                cands[0].text, expected_char,
                "single valid syllable `{py}` must put exact single char `{expected_char}` at #1, got {:?}",
                cands.iter().take(5).map(|c| &c.text).collect::<Vec<_>>()
            );
            assert!(
                !cands.iter().any(|c| c.text == forbidden_split),
                "single valid syllable `{py}` must not split into `{forbidden_split}`"
            );
        }

        // Explicit apostrophe `ba'n` MUST still decode to `把你`!
        let explicit = engine.decode_stateless("ba'n", &[]);
        assert_eq!(explicit[0].text, "把你");
    }

    #[test]
    fn fragment_by_fragment_selection_works_on_jianpin_and_full_pinyin() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        // Seed `wbzdwznl` components
        engine.zh_lexicon.insert("wo'bu'zhi'dao", "我不知道", -1.6);
        engine.zh_lexicon.insert("wo'bu", "我不", -2.3);
        engine.zh_lexicon.insert("wo'zai", "我在", -1.8);
        engine.zh_lexicon.insert("na'li", "哪里", -1.2);
        engine.zh_lexicon.insert("na'li", "那里", -2.5);
        engine.zh_lexicon.insert("wei'bo", "微博", -2.2);

        // 1) Jianpin `wbzdwznl`: Page 1 exposes full sentence + clean descending fragments (`我不知道我在`, `我不知道`, `我不`, `我`)
        let p1 = type_word(&mut engine, "wbzdwznl");
        assert_eq!(p1.candidates[0].text, "我不知道我在哪里");
        assert!(
            p1.candidates.iter().any(|c| c.text == "我不知道" && c.consumed_bytes == 4),
            "expected `我不知道` (4 bytes) on Page 1 of `wbzdwznl`, got {:?}",
            p1.candidates.iter().map(|c| (&c.text, c.consumed_bytes)).collect::<Vec<_>>()
        );
        assert!(
            p1.candidates.iter().any(|c| c.text == "我" && c.consumed_bytes == 1),
            "expected single-char `我` (1 byte) on Page 1 of `wbzdwznl`, got {:?}",
            p1.candidates.iter().map(|c| (&c.text, c.consumed_bytes)).collect::<Vec<_>>()
        );

        // Select `我不知道` -> locks `我不知道` and leaves `w'z'n'l` live!
        let idx1 = p1.candidates.iter().position(|c| c.text == "我不知道").unwrap();
        let step1 = engine.handle_key(KeyInput::Digit((idx1 + 1) as u8));
        assert!(step1.commit.is_none());
        assert_eq!(step1.preedit, "我不知道w'z'n'l");
        assert!(
            step1.candidates.iter().any(|c| c.text == "我在" && c.consumed_bytes == 2),
            "expected `我在` fragment for remaining `wznl`, got {:?}",
            step1.candidates.iter().map(|c| (&c.text, c.consumed_bytes)).collect::<Vec<_>>()
        );

        // Select `我在` -> locks `我不知道我在` and leaves `n'l` live!
        let idx2 = step1.candidates.iter().position(|c| c.text == "我在").unwrap();
        let step2 = engine.handle_key(KeyInput::Digit((idx2 + 1) as u8));
        assert!(step2.commit.is_none());
        assert_eq!(step2.preedit, "我不知道我在n'l");

        // Finish remaining `nl` -> commits complete sentence `我不知道我在哪里`!
        let done = engine.handle_key(KeyInput::Space);
        assert_eq!(done.commit.as_deref(), Some("我不知道我在哪里"));

        // 2) Full Pinyin `womenmingtianqugongsi`: Page 1 has clean word-boundary fragments (never mid-word `我们明天去共`!)
        let fp = engine.decode_stateless("womenmingtianqugongsi", &[]);
        let page1_texts: Vec<&str> = fp.iter().take(5).map(|c| c.text.as_str()).collect();
        assert_eq!(page1_texts[0], "我们明天去公司");
        assert!(
            page1_texts.contains(&"我们明天")
                && page1_texts.contains(&"我们")
                && page1_texts.contains(&"我"),
            "expected clean word-boundary fragments on Page 1, got {page1_texts:?}"
        );
        assert!(
            !page1_texts.iter().any(|t| t.ends_with('共') || t.contains("没嗯")),
            "must never split `公司` mid-word or surface abbrev gibberish on Page 1: {page1_texts:?}"
        );
    }

    #[test]
    fn strong_personal_prediction_never_starves_secondary_suggestions() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        // Strongly reinforce `我们 -> 不知道` in personal memory so #1 takes >85% softmax mass.
        for _ in 0..4 {
            engine.memory.record_commit(
                None,
                "不知道",
                &["不知道".into()],
                &["我们".into()],
                AppContext::General,
                [0i8; 64],
            );
        }
        type_word(&mut engine, "women");
        let committed = engine.handle_key(KeyInput::Space);
        assert_eq!(committed.commit.as_deref(), Some("我们"));
        assert!(committed.prediction_mode);
        assert_eq!(committed.candidates[0].text, "不知道");
        assert!(
            committed.candidates.len() >= 3,
            "strong #1 personal prediction must not starve #2..#5 continuations, got {:?}",
            committed.candidates.iter().map(|c| &c.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn four_char_chengyu_jianpin_never_evicted_by_short_edges() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        // Flood start=0 with >25 high-frequency 1-char & 2-char words starting with `h` / `hs`
        // so flat truncation would evict 4-char chengyu `hsbd` -> `胡说八道`.
        for (i, ch) in ['很', '和', '会', '好', '还', '后', '话', '回', '活', '化', '号', '行'].iter().enumerate() {
            engine.zh_lexicon.insert("hen", ch.to_string(), -2.0 - (i as f32) * 0.1);
        }
        for (i, w) in [
            "还是", "好像", "合适", "黑色", "红色", "喝水", "忽视", "回收", "欢送", "海事",
            "函数", "好事",
        ]
        .iter()
        .enumerate()
        {
            engine.zh_lexicon.insert("hai'shi", *w, -2.5 - (i as f32) * 0.1);
        }
        engine.zh_lexicon.insert("shen'bian", "身边", -3.0);
        engine.zh_lexicon.insert("de", "的", -1.2);
        engine.zh_lexicon.insert("hu'shuo'ba'dao", "胡说八道", -6.2);

        let cands = engine.decode_stateless("hsbd", &[]);
        assert_eq!(
            cands[0].text, "胡说八道",
            "expected `hsbd` -> `胡说八道` at #1, got {:?}",
            cands.iter().take(5).map(|c| &c.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn full_dict_chengyu_jianpin_ranks_first() {
        let dict_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/ime_full.imedict");
        let model_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/models/ime_8m_int8.imelm");
        if !dict_path.exists() {
            return;
        }
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.load_binary_dict(&dict_path).expect("load ime_full.imedict");
        if model_path.exists() {
            engine.load_neural_model(&model_path).expect("load ime_8m_int8.imelm");
        }
        let mut failures = Vec::new();
        for (jianpin, expected) in [
            ("hsbd", "胡说八道"),
            ("yjld", "一举两得"),
            ("mmqm", "莫名其妙"),
            ("bksy", "不可思议"),
            ("ssqs", "实事求是"),
            ("zyws", "自以为是"),
            ("byqf", "不厌其烦"),
            ("btef", "半途而废"),
            ("hstz", "画蛇添足"),
            ("wsndls", "我是你的老师"),
        ] {
            let abbrev = engine.zh_lexicon.lookup_first_char_abbrev(jianpin);
            let cands = engine.decode_stateless(jianpin, &[]);
            if cands.first().map(|c| c.text.as_str()) != Some(expected) {
                failures.push(format!(
                    "{jianpin} (want {expected}): abbrev={:?} top5={:?}",
                    abbrev.iter().take(6).map(|e| (&e.text, e.log_prob)).collect::<Vec<_>>(),
                    cands.iter().take(5).map(|c| (&c.text, c.score)).collect::<Vec<_>>()
                ));
            }
        }
        let wbzd = engine.decode_stateless("wbzdwznl", &[]);
        if !matches!(
            wbzd.first().map(|c| c.text.as_str()),
            Some("我不知道我在哪里" | "我不知道我在那里")
        ) {
            failures.push(format!(
                "wbzdwznl: top5={:?}",
                wbzd.iter().take(5).map(|c| (&c.text, c.score)).collect::<Vec<_>>()
            ));
        }

        // Mixed jianpin + full-syllable phrases (`xlbao` -> `小笼包`, `xlbaohaochi` -> `小笼包好吃`)
        for (mixed_py, expected) in [
            ("xlbao", "小笼包"),
            ("xlbaohaochi", "小笼包好吃"),
            ("zgren", "中国人"),
            ("tshuguan", "图书馆"),
            ("jsji", "计算机"),
            ("mltang", "麻辣烫"),
        ] {
            let cands = engine.decode_stateless(mixed_py, &[]);
            if cands.first().map(|c| c.text.as_str()) != Some(expected) {
                failures.push(format!(
                    "mixed `{mixed_py}` (want {expected}): top5={:?}",
                    cands.iter().take(5).map(|c| (&c.text, c.score)).collect::<Vec<_>>()
                ));
            }
        }
        assert!(failures.is_empty(), "chengyu/mixed jianpin misses:\n{}", failures.join("\n"));
    }

    #[test]
    fn smart_chinese_punctuation_and_paired_quotes() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.set_app_context(AppContext::Chat, false);

        // Start-of-line opening quote & book title outside Code editors
        let q1 = engine.handle_key(KeyInput::Char('"'));
        assert_eq!(q1.commit.as_deref(), Some("“"));
        type_word(&mut engine, "nihao");
        let q2 = engine.handle_key(KeyInput::Char('"'));
        assert_eq!(q2.commit.as_deref(), Some("你好”"));

        // Chained punctuation right after Chinese closing quote (`”` -> `，`)
        let comma = engine.handle_key(KeyInput::Char(','));
        assert_eq!(comma.commit.as_deref(), Some("，"));

        // Book quotes, enumeration comma (`\` -> `、`), ellipsis (`^`), em-dash (`_`), yen (`$`), brackets
        assert_eq!(engine.handle_key(KeyInput::Char('<')).commit.as_deref(), Some("《"));
        type_word(&mut engine, "women");
        assert_eq!(engine.handle_key(KeyInput::Char('>')).commit.as_deref(), Some("我们》"));
        assert_eq!(engine.handle_key(KeyInput::Char('\\')).commit.as_deref(), Some("、"));
        assert_eq!(engine.handle_key(KeyInput::Char('[')).commit.as_deref(), Some("【"));
        assert_eq!(engine.handle_key(KeyInput::Char(']')).commit.as_deref(), Some("】"));
        assert_eq!(engine.handle_key(KeyInput::Char('^')).commit.as_deref(), Some("……"));
        assert_eq!(engine.handle_key(KeyInput::Char('_')).commit.as_deref(), Some("——"));
        assert_eq!(engine.handle_key(KeyInput::Char('$')).commit.as_deref(), Some("￥"));
        assert_eq!(engine.handle_key(KeyInput::Char('\'')).commit.as_deref(), Some("‘"));
        assert_eq!(engine.handle_key(KeyInput::Char('\'')).commit.as_deref(), Some("’"));

        // Inside Code editors at start of line, `"`, `<`, `[`, `\` MUST pass through as ASCII!
        engine.reset_context();
        engine.set_app_context(AppContext::Code, false);
        for c in ['"', '<', '[', '\\', '.'] {
            let out = engine.handle_key(KeyInput::Char(c));
            assert!(!out.consumed, "Code editor start-of-line `{c}` must not be hijacked");
        }
    }

    #[test]
    fn surrounding_text_seeds_left_context_and_quote_parity() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.set_app_context(AppContext::Chat, false);
        engine.set_surrounding_text("上一行内容\n她说：“今天");
        assert!(!engine.left_context().is_empty());
        assert_eq!(engine.left_context().last().map(|s| s.as_str()), Some("天"));
        // Unclosed `“` in surrounding text -> next `"` closes cleanly with `”`!
        let closing = engine.handle_key(KeyInput::Char('"'));
        assert_eq!(closing.commit.as_deref(), Some("”"));
    }

    #[test]
    fn personal_memory_persists_knn_cache_and_english_words() {
        let mut mem = PersonalMemory::default();
        let mut vec = [0i8; 64];
        vec[0] = 120;
        vec[1] = -42;
        vec[63] = 77;
        mem.record_commit(
            Some("myident"),
            "MyCustomIdent",
            &["MyCustomIdent".into()],
            &["使用".into()],
            AppContext::Code,
            vec,
        );
        let tmp = std::env::temp_dir().join("ime_core_test_memory_v2.ime-mem");
        mem.save_to_file(&tmp).unwrap();
        let loaded = PersonalMemory::load_from_file(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert!(loaded.has_english_word("mycustomident"));
        let (_, _, knn_count, _) = loaded.stats_summary();
        assert_eq!(knn_count, 1, "Layer 3 kNN cache entry must survive save/load");
        let preds = loaded.predict_next(None, Some("使用"), &vec, AppContext::Code, 5);
        assert!(preds.iter().any(|(w, _)| w == "MyCustomIdent"));
    }

    #[test]
    fn direct_select_candidate_commits_during_unicode_hex_input() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        for c in "u4e2d".chars() {
            engine.handle_key(KeyInput::Char(c));
        }
        assert_eq!(engine.raw_buffer(), "u4e2d");

        // Mouse click via `SelectCandidate(0)` MUST commit `中` instead of appending `'1'` to hex!
        let clicked = engine.handle_key(KeyInput::SelectCandidate(0));
        assert_eq!(clicked.commit.as_deref(), Some("中"));
        assert!(!engine.is_composing());

        // Keyboard `Digit(1)` during a 5-char hex prefix still appends `'1'` as expected.
        for c in "u4e2d".chars() {
            engine.handle_key(KeyInput::Char(c));
        }
        let digit = engine.handle_key(KeyInput::Digit(1));
        assert!(digit.commit.is_none());
        assert_eq!(engine.raw_buffer(), "u4e2d1");
    }

    #[test]
    fn enter_raw_commit_never_hijacks_pinyin_override() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        for c in "women".chars() {
            engine.handle_key(KeyInput::Char(c));
        }
        let raw = engine.handle_key(KeyInput::Enter);
        assert_eq!(raw.commit.as_deref(), Some("women"));

        // Typing `women` again MUST still rank `我们` #1, NOT literal `"women"`!
        let mut out = engine.handle_key(KeyInput::Char('w'));
        for c in "omen".chars() {
            out = engine.handle_key(KeyInput::Char(c));
        }
        assert_eq!(
            out.candidates.first().map(|c| c.text.as_str()),
            Some("我们"),
            "Enter raw commit must never hijack pinyin overrides: {:?}",
            out.candidates.iter().take(5).map(|c| &c.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn multi_syllable_and_composed_fuzzy_pinyin_work() {
        let mut cfg = EngineConfig::default();
        cfg.decoder.fuzzy.z_zh = true;
        cfg.decoder.fuzzy.an_ang = true;
        let expanded = cfg.decoder.fuzzy.expand("zang");
        assert!(expanded.iter().any(|(s, _)| s == "zhang"));
        assert!(expanded.iter().any(|(s, _)| s == "zan"));
        assert!(
            expanded.iter().any(|(s, _)| s == "zhan"),
            "initial + final fuzzy rules must compose: {expanded:?}"
        );

        let mut engine = ImeEngine::with_builtin_seed(cfg);
        engine.zh_lexicon.insert("zhi'dao", "知道", -1.5);
        let cands = engine.decode_stateless("zidao", &[]);
        assert!(
            cands.iter().any(|c| c.text == "知道"),
            "multi-syllable fuzzy `zidao` -> `知道` must match: {:?}",
            cands.iter().take(5).map(|c| &c.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn decimal_and_time_after_chinese_stay_ascii_and_blank_line_resets_context() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.set_app_context(AppContext::Chat, false);
        engine.set_surrounding_text("价格");
        // Typing `3` then `.` -> must NOT turn into `。`!
        let _ = engine.handle_key(KeyInput::Char('3'));
        let dot = engine.handle_key(KeyInput::Char('.'));
        assert!(!dot.consumed, "decimal dot after Chinese + digit must stay ASCII");

        // Blank line resets surrounding text & quote parity cleanly.
        engine.set_surrounding_text("她说：“你好");
        engine.set_surrounding_text("");
        assert!(engine.left_context().is_empty());
        let open_q = engine.handle_key(KeyInput::Char('"'));
        assert_eq!(open_q.commit.as_deref(), Some("“"));
    }

    #[test]
    fn mid_preedit_cursor_editing_and_traditional_phrases_work() {
        // Phrase-level S2T disambiguation
        assert_eq!(script::to_traditional("头发和发现"), "頭髮和發現");
        assert_eq!(script::to_traditional("里面有面条"), "裡面有麵條");
        assert_eq!(script::to_traditional("手表表现很好"), "手錶表現很好");

        // Mid-preedit cursor editing: type `womne` -> move left -> fix `ne` to `en` via Delete/Backspace
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        for c in "wmen".chars() {
            engine.handle_key(KeyInput::Char(c));
        }
        let _ = engine.handle_key(KeyInput::CursorHome);
        let _ = engine.handle_key(KeyInput::CursorRight);
        let out = engine.handle_key(KeyInput::Char('o'));
        assert_eq!(engine.raw_buffer(), "women");
        assert_eq!(out.candidates.first().map(|c| c.text.as_str()), Some("我们"));
        assert!(out.preedit_cursor_chars <= out.preedit.chars().count());
    }

    #[test]
    fn expressive_v_mode_emoji_corner_quotes_inline_preview_and_prediction_nav() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.config.inline_preview = true;
        engine.config.page_size = 7;

        // Inline preview shows top candidate text while preedit stays segmented pinyin.
        let mut out = type_word(&mut engine, "women");
        assert_eq!(out.preedit, "wo'men");
        assert_eq!(out.inline_text.as_deref(), Some("我们"));

        // Commit `我们` -> enter proactive prediction mode -> arrow navigation moves highlight!
        let committed = engine.handle_key(KeyInput::Space);
        assert_eq!(committed.commit.as_deref(), Some("我们"));
        if committed.prediction_mode && committed.candidates.len() >= 2 {
            let moved = engine.handle_key(KeyInput::SelectNext);
            assert!(moved.prediction_mode);
            assert_eq!(moved.selected_index, 1);
            let second_text = moved.candidates[1].text.clone();
            let accepted = engine.handle_key(KeyInput::Tab);
            assert_eq!(accepted.commit.as_deref(), Some(second_text.as_str()));
        }

        // `v123` numeral mode
        engine.reset_context();
        let _ = engine.handle_key(KeyInput::Char('v'));
        let _ = engine.handle_key(KeyInput::Digit(1));
        let _ = engine.handle_key(KeyInput::Digit(2));
        out = engine.handle_key(KeyInput::Digit(3));
        assert_eq!(out.candidates.first().map(|c| c.text.as_str()), Some("一百二十三"));
        assert_eq!(out.candidates.first().map(|c| c.hint.as_str()), Some("数字"));
        assert!(out.candidates.iter().any(|c| c.text == "壹佰贰拾叁"));

        // Emoji secondary candidate never steals #1 from real Chinese words
        engine.reset_context();
        engine.zh_lexicon.insert("kai'xin", "开心", -1.2);
        out = type_word(&mut engine, "kaixin");
        assert_eq!(out.candidates.first().map(|c| c.text.as_str()), Some("开心"));
        assert!(out.candidates.iter().any(|c| c.text == "😊" && c.hint == "表情"));

        // Traditional Chinese corner quotes (`「` / `」`)
        engine.reset_context();
        engine.config.decoder.script_mode = script::ScriptMode::Traditional;
        engine.config.traditional_corner_quotes = true;
        engine.set_app_context(AppContext::Chat, false);
        let q1 = engine.handle_key(KeyInput::Char('"'));
        let q2 = engine.handle_key(KeyInput::Char('"'));
        assert_eq!(q1.commit.as_deref(), Some("「"));
        assert_eq!(q2.commit.as_deref(), Some("」"));

        // Personal memory management: teach, ban, list, unban, forget
        engine.memory.teach_word("yl", "夜录");
        assert!(engine
            .memory
            .list_custom_phrases(20)
            .iter()
            .any(|(py, w, _)| py == "yl" && w == "夜录"));
        engine.memory.ban_candidate("测试词");
        assert_eq!(engine.memory.list_banned(), vec!["测试词".to_string()]);
        engine.memory.unban_candidate("测试词");
        assert!(engine.memory.list_banned().is_empty());
    }

    #[test]
    fn weird_oov_latin_and_mid_syllable_english_never_beat_chinese() {
        let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
        engine.zh_lexicon.insert("wo'ai'ni", "我爱你", -1.4);
        engine.zh_lexicon.insert("bao'bei", "宝贝", -1.6);
        engine.zh_lexicon.insert("ba'ba", "爸爸", -1.6);
        engine.zh_lexicon.insert("xie'xie'ni", "谢谢你", -1.4);
        engine.zh_lexicon.insert("lai'le", "来了", -1.5);
        engine.zh_lexicon.insert("ta'shi", "他是", -1.4);
        engine.zh_lexicon.insert("wo'de", "我的", -1.2);
        engine.zh_lexicon.insert("li'liang", "力量", -1.6);
        engine.zh_lexicon.insert("ma'ma", "妈妈", -1.5);
        engine.zh_lexicon.insert("dang'ran", "当然", -1.4);
        engine.en_trie.insert("ill", -5.31);
        engine.en_trie.insert("hill", -5.50);
        engine.en_trie.insert("dell", -8.12);
        engine.en_trie.insert("ll", -5.61);
        engine.en_trie.insert("mm", -4.46);
        engine.en_trie.insert("dr", -4.80);
        engine.set_app_context(AppContext::Chat, false);

        // Even after repeatedly committing `wo` -> `我`, `woainbb` must NOT fabricate `我 ainbb`.
        for _ in 0..4 {
            let _ = type_word(&mut engine, "wo");
            let _ = engine.handle_key(KeyInput::Space);
        }
        engine.reset_context();
        let cands = engine.decode_stateless("woainbb", &[]);
        assert_eq!(
            cands.first().map(|c| c.text.as_str()),
            Some("我爱你宝贝"),
            "woainbb should rank 我爱你宝贝 #1, not OOV Latin: {:?}",
            cands.iter().take(5).map(|c| &c.text).collect::<Vec<_>>()
        );
        assert!(
            !cands
                .iter()
                .any(|c| c.text != "woainbb" && c.text.contains("ainbb")),
            "OOV lowercase blob `ainbb` must never be fabricated as an English token: {:?}",
            cands.iter().map(|c| &c.text).collect::<Vec<_>>()
        );

        // Mid-syllable InitialAbbrev must not rip `ni` or `shi` to attach `ill` / `hill` / `ll`.
        let xiexienill = engine.decode_stateless("xiexienill", &[]);
        assert!(
            matches!(
                xiexienill.first().map(|c| c.text.as_str()),
                Some("谢谢你来了" | "谢谢你力量")
            ),
            "xiexienill must not rip `ni` into `谢谢你 ill`: {:?}",
            xiexienill.iter().take(5).map(|c| &c.text).collect::<Vec<_>>()
        );
        let tashill = engine.decode_stateless("tashill", &[]);
        assert!(
            matches!(
                tashill.first().map(|c| c.text.as_str()),
                Some("他是来了" | "他是力量")
            ),
            "tashill must not rank `他是 ll` / `他是 ill` / `他是 hill` #1: {:?}",
            tashill.iter().take(5).map(|c| &c.text).collect::<Vec<_>>()
        );

        // Rare embedded English word `dell` must not beat `我的力量` in Chat.
        let wodell = engine.decode_stateless("wodell", &[]);
        assert!(
            matches!(
                wodell.first().map(|c| c.text.as_str()),
                Some("我的力量" | "我的来了")
            ),
            "wodell must rank Chinese #1 over `我 dell`: {:?}",
            wodell.iter().take(5).map(|c| &c.text).collect::<Vec<_>>()
        );

        // Standalone 2-letter consonant-only jianpin must beat subtitle-noise English entries (`mm`, `ll`, `dr`).
        assert_eq!(engine.decode_stateless("mm", &[])[0].text, "妈妈");
        assert!(matches!(
            engine.decode_stateless("ll", &[])[0].text.as_str(),
            "来了" | "力量"
        ));
        assert_eq!(engine.decode_stateless("dr", &[])[0].text, "当然");

        // Genuine mixed ZH+EN code-switching and code identifiers must remain intact.
        engine.set_app_context(AppContext::Code, false);
        assert_eq!(
            engine.decode_stateless("zhegeapiyoubug", &[])[0].text,
            "这个 API 有 bug"
        );
        assert_eq!(
            engine.decode_stateless("zhegebugzenmefix", &[])[0].text,
            "这个 bug 怎么 fix"
        );
        assert_eq!(
            engine.decode_stateless("wogangpushleyigecommit", &[])[0].text,
            "我刚 push 了一个 commit"
        );
        assert_eq!(engine.decode_stateless("CamelCase", &[])[0].text, "CamelCase");
    }
}

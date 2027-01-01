//! Fast in-memory prefix tries for:
//! 1) Simplified Chinese Pinyin -> Word/Phrase lookup (exact, tail-prefix, and initial-abbrev)
//! 2) English Word/Identifier prefix lookup in O(prefix_len) time (scales to 100K+ words)

use std::collections::HashMap;

use crate::pinyin::{syllable_first_char, syllable_initial};

const EN_NODE_TOP_K: usize = 8;

#[derive(Debug, Clone)]
pub struct WordEntry {
    pub text: String,
    /// Natural log prior probability (negative float; higher = more frequent).
    pub log_prob: f32,
}

/// Abbreviated-index entry carrying its full apostrophe-joined pinyin so mixed
/// jianpin + full-syllable queries (e.g. `x'l'bao` -> `小笼包`, `z'g'ren` -> `中国人`)
/// can be verified in O(1) bucket scan time.
#[derive(Debug, Clone)]
pub struct AbbrevEntry {
    pub text: String,
    pub log_prob: f32,
    pub pinyin: Box<str>,
}

/// Indexed Chinese Pinyin lexicon supporting exact syllable chains,
/// tail-prefix queries (mid-syllable typing), abbreviated initials (`w'm` -> `我们`),
/// and mixed initial + full-syllable queries (`x'l'bao` -> `小笼包`).
#[derive(Debug, Default, Clone)]
pub struct PinyinLexicon {
    /// Key: apostrophe-joined exact pinyin (`"wo'men"`).
    exact: HashMap<String, Vec<WordEntry>>,
    /// Key: apostrophe-joined initial key (`"w'm"` or `"sh'm"`).
    abbrev: HashMap<String, Vec<AbbrevEntry>>,
    /// Key: single-letter initials (`"wm"`, `"sm"`).
    first_char_abbrev: HashMap<String, Vec<AbbrevEntry>>,
    /// Single-syllable prefix index: maps `"min"` -> `["ming", ...]`.
    syllable_prefixes: HashMap<String, Vec<String>>,
}

impl PinyinLexicon {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserve_bulk(&mut self, zh_entries: usize) {
        self.exact.reserve(zh_entries / 2);
        self.abbrev.reserve(zh_entries / 4);
        self.first_char_abbrev.reserve(zh_entries / 5);
    }

    /// Fast bulk insert used by `load_binary_dict`: skips per-entry sorting; caller MUST call
    /// `finalize_bulk()` once after all entries are pushed.
    pub fn insert_bulk(&mut self, pinyin_spaced: &str, word: String, log_prob: f32) {
        let syls: Vec<&str> = pinyin_spaced
            .split(|c: char| c == ' ' || c == '\'')
            .filter(|s| !s.is_empty())
            .collect();
        if syls.is_empty() {
            return;
        }
        let key = if !pinyin_spaced.contains(' ') {
            pinyin_spaced.to_string()
        } else {
            syls.join("'")
        };
        self.exact.entry(key.clone()).or_default().push(WordEntry {
            text: word.clone(),
            log_prob,
        });

        if syls.len() >= 2 && syls.len() <= 4 {
            let py_box: Box<str> = key.into_boxed_str();
            let init_key: String = syls
                .iter()
                .map(|s| syllable_initial(s))
                .collect::<Vec<_>>()
                .join("'");
            self.abbrev.entry(init_key).or_default().push(AbbrevEntry {
                text: word.clone(),
                log_prob,
                pinyin: py_box.clone(),
            });
            let first_key: String = syls
                .iter()
                .filter_map(|s| syllable_first_char(s))
                .collect();
            if first_key.len() == syls.len() {
                self.first_char_abbrev
                    .entry(first_key)
                    .or_default()
                    .push(AbbrevEntry {
                        text: word,
                        log_prob,
                        pinyin: py_box,
                    });
            }
        } else if syls.len() == 1 && log_prob > -6.5 {
            let py_box: Box<str> = key.into_boxed_str();
            let init = syllable_initial(syls[0]).to_string();
            self.abbrev.entry(init).or_default().push(AbbrevEntry {
                text: word.clone(),
                log_prob,
                pinyin: py_box.clone(),
            });
            if let Some(ch) = syllable_first_char(syls[0]) {
                self.first_char_abbrev
                    .entry(ch.to_string())
                    .or_default()
                    .push(AbbrevEntry {
                        text: word,
                        log_prob,
                        pinyin: py_box,
                    });
            }
        }
    }

    /// Sort, deduplicate, and truncate every bucket once + rebuild `syllable_prefixes`
    /// from the 400 unique Mandarin syllables (O(unique_syls) instead of O(396K)!).
    pub fn finalize_bulk(&mut self) {
        for (key, vec) in &mut self.exact {
            let cap = if key.contains('\'') { 128 } else { 2048 };
            vec.sort_by(|a, b| b.log_prob.total_cmp(&a.log_prob));
            let mut seen = std::collections::HashSet::with_capacity(vec.len().min(cap * 2));
            vec.retain(|e| seen.insert(e.text.clone()));
            if vec.len() > cap {
                vec.truncate(cap);
            }
        }
        for (key, vec) in &mut self.abbrev {
            let cap = if key.contains('\'') { 24 } else { 10 };
            dedup_sort_truncate_abbrev(vec, cap);
        }
        for (key, vec) in &mut self.first_char_abbrev {
            let cap = if key.len() >= 2 { 24 } else { 10 };
            dedup_sort_truncate_abbrev(vec, cap);
        }

        // Rebuild syllable_prefixes cleanly from all unique syllables present in `exact`
        let mut uniq_syls: std::collections::HashSet<&str> = std::collections::HashSet::with_capacity(512);
        for key in self.exact.keys() {
            for syl in key.split('\'') {
                if !syl.is_empty() {
                    uniq_syls.insert(syl);
                }
            }
        }
        self.syllable_prefixes.clear();
        for syl in uniq_syls {
            for end in 1..syl.len() {
                self.syllable_prefixes
                    .entry(syl[..end].to_string())
                    .or_default()
                    .push(syl.to_string());
            }
        }
    }

    pub fn insert(&mut self, pinyin_spaced: &str, word: impl Into<String>, log_prob: f32) {
        let word = word.into();
        let syls: Vec<&str> = pinyin_spaced
            .split(|c: char| c == ' ' || c == '\'')
            .filter(|s| !s.is_empty())
            .collect();
        if syls.is_empty() {
            return;
        }

        let key = syls.join("'");
        // Allow deep buckets for single syllables so every rare Unicode Ext A–J character
        // remains searchable (via paging), and generous multi-syllable buckets (128) so dense
        // homophones like `yi'shi` (35) and `shi'shi` (31) are never truncated.
        let bucket_cap = if syls.len() == 1 { 2048 } else { 128 };
        push_sorted(
            self.exact.entry(key.clone()).or_default(),
            WordEntry {
                text: word.clone(),
                log_prob,
            },
            bucket_cap,
        );

        // Register syllable prefixes for single-syllable tail completion.
        for &syl in &syls {
            for end in 1..syl.len() {
                let pref = &syl[..end];
                if let Some(list) = self.syllable_prefixes.get_mut(pref) {
                    if !list.iter().any(|s| s == syl) {
                        list.push(syl.to_string());
                    }
                } else {
                    self.syllable_prefixes
                        .insert(pref.to_string(), vec![syl.to_string()]);
                }
            }
        }

        // Index initial abbreviations (for multi-syllable words and high-freq single chars).
        // Bucket cap of 24 keeps lookup O(1) while giving high recall for mixed jianpin+full queries (`x'l'bao`).
        if syls.len() >= 2 && syls.len() <= 4 {
            let py_box: Box<str> = key.into_boxed_str();
            let init_key: String = syls
                .iter()
                .map(|s| syllable_initial(s))
                .collect::<Vec<_>>()
                .join("'");
            push_sorted_abbrev(
                self.abbrev.entry(init_key).or_default(),
                AbbrevEntry {
                    text: word.clone(),
                    log_prob,
                    pinyin: py_box.clone(),
                },
                24,
            );

            let first_key: String = syls
                .iter()
                .filter_map(|s| syllable_first_char(s))
                .collect();
            if first_key.len() == syls.len() {
                push_sorted_abbrev(
                    self.first_char_abbrev.entry(first_key).or_default(),
                    AbbrevEntry {
                        text: word,
                        log_prob,
                        pinyin: py_box,
                    },
                    24,
                );
            }
        } else if syls.len() == 1 && log_prob > -6.5 {
            let py_box: Box<str> = key.into_boxed_str();
            let init = syllable_initial(syls[0]).to_string();
            push_sorted_abbrev(
                self.abbrev.entry(init).or_default(),
                AbbrevEntry {
                    text: word.clone(),
                    log_prob,
                    pinyin: py_box.clone(),
                },
                10,
            );
            if let Some(ch) = syllable_first_char(syls[0]) {
                push_sorted_abbrev(
                    self.first_char_abbrev.entry(ch.to_string()).or_default(),
                    AbbrevEntry {
                        text: word,
                        log_prob,
                        pinyin: py_box,
                    },
                    10,
                );
            }
        }
    }

    pub fn lookup_exact(&self, key: &str) -> &[WordEntry] {
        self.exact.get(key).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn lookup_abbrev(&self, key: &str) -> &[AbbrevEntry] {
        self.abbrev.get(key).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn lookup_first_char_abbrev(&self, compact_key: &str) -> &[AbbrevEntry] {
        self.first_char_abbrev
            .get(compact_key)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Look up multi-syllable words matching a mix of abbreviated initials and full syllables
    /// (e.g. `["x", "l", "bao"]` with `[false, false, true]` -> `"小笼包"` (`xiao'long'bao`)).
    pub fn lookup_mixed_abbrev(
        &self,
        syls: &[String],
        is_exact: &[bool],
        limit: usize,
    ) -> Vec<WordEntry> {
        if syls.len() < 2 || syls.len() > 4 || syls.len() != is_exact.len() || limit == 0 {
            return Vec::new();
        }
        let init_key: String = syls
            .iter()
            .map(|s| syllable_initial(s))
            .collect::<Vec<_>>()
            .join("'");
        let first_key: String = syls
            .iter()
            .filter_map(|s| syllable_first_char(s))
            .collect();

        let mut out: Vec<WordEntry> = Vec::new();
        let iter = self
            .lookup_abbrev(&init_key)
            .iter()
            .chain(self.lookup_first_char_abbrev(&first_key).iter());
        for entry in iter {
            let mut count = 0usize;
            let mut matched = true;
            for (k, esyl) in entry.pinyin.split('\'').enumerate() {
                if k >= syls.len() {
                    matched = false;
                    break;
                }
                if is_exact[k] {
                    if esyl != syls[k] {
                        matched = false;
                        break;
                    }
                } else if !esyl.starts_with(syls[k].as_str()) {
                    matched = false;
                    break;
                }
                count += 1;
            }
            if matched && count == syls.len() {
                push_sorted(
                    &mut out,
                    WordEntry {
                        text: entry.text.clone(),
                        log_prob: entry.log_prob,
                    },
                    limit,
                );
            }
        }
        out
    }

    /// Look up candidates when the final syllable is still a prefix (e.g., `"wo'mi"` -> `"wo'ming"`).
    pub fn lookup_tail_prefix(&self, prefix_syls: &[&str], tail_prefix: &str, limit: usize) -> Vec<WordEntry> {
        let Some(completions) = self.syllable_prefixes.get(tail_prefix) else {
            return Vec::new();
        };
        let mut results: Vec<WordEntry> = Vec::new();
        for comp in completions {
            let key = if prefix_syls.is_empty() {
                comp.clone()
            } else {
                format!("{}'{}", prefix_syls.join("'"), comp)
            };
            for entry in self.lookup_exact(&key).iter().take(limit) {
                push_sorted(&mut results, entry.clone(), limit);
            }
        }
        results
    }

    pub fn entry_count(&self) -> usize {
        self.exact.values().map(|v| v.len()).sum()
    }

    pub fn iter_exact(&self) -> impl Iterator<Item = (&str, &[WordEntry])> {
        self.exact.iter().map(|(k, v)| (k.as_str(), v.as_slice()))
    }
}

/// Fast ASCII prefix trie for English words, technical terms, and user-learned identifiers.
/// Each node caches its top-K most frequent descendant words, making `lookup_prefix`
/// strictly O(prefix.len()) even with 100,000+ English words!
#[derive(Debug, Default, Clone)]
pub struct EnglishTrie {
    nodes: Vec<TrieNode>,
}

#[derive(Debug, Default, Clone)]
struct TrieNode {
    children: HashMap<u8, usize>,
    word: Option<WordEntry>,
    top_k: Vec<WordEntry>,
}

impl EnglishTrie {
    pub fn new() -> Self {
        Self {
            nodes: vec![TrieNode::default()],
        }
    }

    pub fn insert(&mut self, word: impl Into<String>, log_prob: f32) {
        let word = word.into();
        let lower = word.to_ascii_lowercase();
        let entry = WordEntry {
            text: word.clone(),
            log_prob,
        };

        let mut cur = 0usize;
        let mut path = Vec::with_capacity(lower.len() + 1);
        path.push(0usize);

        for b in lower.bytes() {
            let next = if let Some(&idx) = self.nodes[cur].children.get(&b) {
                idx
            } else {
                let idx = self.nodes.len();
                self.nodes.push(TrieNode::default());
                self.nodes[cur].children.insert(b, idx);
                idx
            };
            cur = next;
            path.push(cur);
        }

        match &mut self.nodes[cur].word {
            Some(existing) => {
                if log_prob > existing.log_prob {
                    existing.log_prob = log_prob;
                    existing.text = word;
                }
            }
            slot => {
                *slot = Some(entry.clone());
            }
        }

        // Propagate into precomputed top-K prefix lists along the path (skip root).
        for &node_idx in path.iter().skip(1) {
            push_sorted(&mut self.nodes[node_idx].top_k, entry.clone(), EN_NODE_TOP_K);
        }
    }

    pub fn lookup_exact(&self, query: &str) -> Option<&WordEntry> {
        let mut cur = 0usize;
        for b in query.bytes() {
            cur = *self.nodes[cur].children.get(&b.to_ascii_lowercase())?;
        }
        self.nodes[cur].word.as_ref()
    }

    /// Zero-allocation single-byte cursor step over the English trie (caller supplies lowercase ASCII byte).
    #[inline]
    pub fn step_lower(&self, node: usize, lower_byte: u8) -> Option<usize> {
        self.nodes[node].children.get(&lower_byte).copied()
    }

    /// Return the exact word entry at trie `node`, if any.
    #[inline]
    pub fn node_word(&self, node: usize) -> Option<&WordEntry> {
        self.nodes[node].word.as_ref()
    }

    /// Return up to `limit` English words starting with `prefix` in O(prefix.len()) time.
    pub fn lookup_prefix(&self, prefix: &str, limit: usize) -> Vec<WordEntry> {
        if prefix.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut cur = 0usize;
        for b in prefix.bytes() {
            let Some(&next) = self.nodes[cur].children.get(&b.to_ascii_lowercase()) else {
                return Vec::new();
            };
            cur = next;
        }
        self.nodes[cur]
            .top_k
            .iter()
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn word_count(&self) -> usize {
        self.nodes.iter().filter(|n| n.word.is_some()).count()
    }

    pub fn iter_words(&self) -> impl Iterator<Item = &WordEntry> {
        self.nodes.iter().filter_map(|n| n.word.as_ref())
    }
}

pub(crate) fn push_sorted(vec: &mut Vec<WordEntry>, item: WordEntry, max_len: usize) {
    if let Some(existing) = vec.iter_mut().find(|e| e.text == item.text) {
        if item.log_prob > existing.log_prob {
            existing.log_prob = item.log_prob;
            vec.sort_by(|a, b| b.log_prob.total_cmp(&a.log_prob));
        }
        return;
    }
    if vec.len() >= max_len && vec.last().is_some_and(|last| item.log_prob <= last.log_prob) {
        return;
    }
    vec.push(item);
    vec.sort_by(|a, b| b.log_prob.total_cmp(&a.log_prob));
    if vec.len() > max_len {
        vec.truncate(max_len);
    }
}

fn dedup_sort_truncate_abbrev(vec: &mut Vec<AbbrevEntry>, max_len: usize) {
    vec.sort_by(|a, b| b.log_prob.total_cmp(&a.log_prob));
    let mut seen: std::collections::HashSet<(String, Box<str>)> =
        std::collections::HashSet::with_capacity(vec.len().min(max_len * 2));
    vec.retain(|e| seen.insert((e.text.clone(), e.pinyin.clone())));
    if vec.len() > max_len {
        vec.truncate(max_len);
    }
}

fn push_sorted_abbrev(vec: &mut Vec<AbbrevEntry>, item: AbbrevEntry, max_len: usize) {
    if let Some(existing) = vec
        .iter_mut()
        .find(|e| e.text == item.text && e.pinyin == item.pinyin)
    {
        if item.log_prob > existing.log_prob {
            existing.log_prob = item.log_prob;
            vec.sort_by(|a, b| b.log_prob.total_cmp(&a.log_prob));
        }
        return;
    }
    if vec.len() >= max_len && vec.last().is_some_and(|last| item.log_prob <= last.log_prob) {
        return;
    }
    vec.push(item);
    vec.sort_by(|a, b| b.log_prob.total_cmp(&a.log_prob));
    if vec.len() > max_len {
        vec.truncate(max_len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinyin_lexicon_exact_and_abbrev() {
        let mut lex = PinyinLexicon::new();
        lex.insert("wo men", "我们", -1.5);
        lex.insert("shen me", "什么", -1.4);

        assert_eq!(lex.lookup_exact("wo'men")[0].text, "我们");
        assert_eq!(lex.lookup_first_char_abbrev("wm")[0].text, "我们");
        assert_eq!(lex.lookup_abbrev("sh'm")[0].text, "什么");
        assert_eq!(lex.lookup_first_char_abbrev("sm")[0].text, "什么");
    }

    #[test]
    fn english_trie_exact_and_prefix() {
        let mut trie = EnglishTrie::new();
        trie.insert("compile", -2.5);
        trie.insert("commit", -1.8);
        trie.insert("computer", -3.0);

        assert_eq!(trie.lookup_exact("COMMIT").unwrap().text, "commit");
        let prefs = trie.lookup_prefix("com", 2);
        assert_eq!(prefs.len(), 2);
        assert_eq!(prefs[0].text, "commit");
        assert_eq!(prefs[1].text, "compile");
    }
}

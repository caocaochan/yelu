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

/// Indexed Chinese Pinyin lexicon supporting exact syllable chains,
/// tail-prefix queries (mid-syllable typing), and abbreviated initials (`w'm` -> `我们`).
#[derive(Debug, Default, Clone)]
pub struct PinyinLexicon {
    /// Key: apostrophe-joined exact pinyin (`"wo'men"`).
    exact: HashMap<String, Vec<WordEntry>>,
    /// Key: apostrophe-joined initial key (`"w'm"` or `"sh'm"`).
    abbrev: HashMap<String, Vec<WordEntry>>,
    /// Key: single-letter initials (`"wm"`, `"sm"`).
    first_char_abbrev: HashMap<String, Vec<WordEntry>>,
    /// Single-syllable prefix index: maps `"min"` -> `["ming", ...]`.
    syllable_prefixes: HashMap<String, Vec<String>>,
}

impl PinyinLexicon {
    pub fn new() -> Self {
        Self::default()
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
            self.exact.entry(key).or_default(),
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
        // Keep per-key bucket capped tightly so abbreviated lookup stays O(1) at 200K+ words.
        if syls.len() >= 2 && syls.len() <= 4 {
            let init_key: String = syls
                .iter()
                .map(|s| syllable_initial(s))
                .collect::<Vec<_>>()
                .join("'");
            push_sorted(
                self.abbrev.entry(init_key).or_default(),
                WordEntry {
                    text: word.clone(),
                    log_prob,
                },
                12,
            );

            let first_key: String = syls
                .iter()
                .filter_map(|s| syllable_first_char(s))
                .collect();
            if first_key.len() == syls.len() {
                push_sorted(
                    self.first_char_abbrev.entry(first_key).or_default(),
                    WordEntry { text: word, log_prob },
                    12,
                );
            }
        } else if syls.len() == 1 && log_prob > -6.5 {
            let init = syllable_initial(syls[0]).to_string();
            push_sorted(
                self.abbrev.entry(init).or_default(),
                WordEntry {
                    text: word.clone(),
                    log_prob,
                },
                10,
            );
            if let Some(ch) = syllable_first_char(syls[0]) {
                push_sorted(
                    self.first_char_abbrev.entry(ch.to_string()).or_default(),
                    WordEntry { text: word, log_prob },
                    10,
                );
            }
        }
    }

    pub fn lookup_exact(&self, key: &str) -> &[WordEntry] {
        self.exact.get(key).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn lookup_abbrev(&self, key: &str) -> &[WordEntry] {
        self.abbrev.get(key).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn lookup_first_char_abbrev(&self, compact_key: &str) -> &[WordEntry] {
        self.first_char_abbrev
            .get(compact_key)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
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
        for b in query.to_ascii_lowercase().bytes() {
            cur = *self.nodes[cur].children.get(&b)?;
        }
        self.nodes[cur].word.as_ref()
    }

    /// Return up to `limit` English words starting with `prefix` in O(prefix.len()) time.
    pub fn lookup_prefix(&self, prefix: &str, limit: usize) -> Vec<WordEntry> {
        if prefix.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut cur = 0usize;
        for b in prefix.to_ascii_lowercase().bytes() {
            let Some(&next) = self.nodes[cur].children.get(&b) else {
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

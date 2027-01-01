# LingType Future Roadmap (Post-0.4.0 Reference)

Ideas deferred beyond `0.4.0` for future iterations — all preserving LingType's core design goals: **100% local, zero cloud telemetry, sub-15 ms CPU latency, and native Win11 UI**.

---

## A. Richer Everyday Vocabulary & Zero-Cloud Freshness

1. **Optional Local Domain Packs (One-Click Toggles in Settings)**
   - Compact local `.imedict` add-ons (200 KB–1 MB each), toggleable without restarting:
     - **Tech / AI / Dev** (frameworks, APIs, Chinese dev slang)
     - **ACG / Gaming**
     - **Idioms & Classical Poetry (成语诗词)**
     - **Places & Proper Names**
     - **Emoji & Kaomoji** (`kaixin → 开心 / 😊`, `wunai → 无奈 / ¯\_(ツ)_/¯`)

2. **One-Click Dictionary Import (`.scel` / `.dict.yaml`)**
   - Import existing Sogou (`.scel` binary format) or Rime (`.dict.yaml` / `.txt`) user wordlists directly into LingType's `PersonalMemory` (`%APPDATA%\LingType\personal_memory.bin`) for zero cold-start migration.

3. **100% Local Personal Corpus Indexing**
   - Optional Settings action: point LingType at a local folder of personal Markdown notes / Obsidian vault / plain-text logs to extract personal names, domain jargon, and common bigrams/trigrams straight into `personal_memory.bin` in seconds — completely offline.

---

## B. Power Typing Features

1. **Double Pinyin (双拼)**
   - Built-in keymap support for **Xiaohe (小鹤双拼)**, **Microsoft Double Pinyin (微软双拼)**, and **Ziranma (自然码)** mapped cleanly before the Pinyin DAG in `crates/ime-core/src/pinyin.rs`.

2. **Split-Character / Component Lookup (`u`-mode via IDS)**
   - Extend the existing `u30ede` hex lookup with open Unicode IDS (Ideographic Description Sequences) so users can look up characters whose reading they don't know by typing their component parts (e.g., `uhuohuohuo → 焱`, `umumumu → 森`, `uyueyue → 朋`).

3. **Smart Inline Helpers & Calculators**
   - Instant date/time expansions (`rq → 2027年1月1日`, `sj → 14:40`).
   - Inline arithmetic calculator (`=24*365 → 8760`) and Chinese numeral conversion (`v1234 → 一千二百三十四` / `壹仟贰佰叁拾肆`).

4. **Smart Paired Punctuation & Shift Quick-Toggle**
   - Automatic alternating curly quotes (`“` / `”`, `‘` / `’`) and smart bracket auto-pairing.
   - Single `Shift` tap to toggle temporary pure-English passthrough mode (`中` ↔ `EN` pill) for typing full English paragraphs without switching layouts via `Win+Space`.

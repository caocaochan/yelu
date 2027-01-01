<p align="center">
  <img src="assets/icon.png" width="128" alt="夜录 (Yelu) icon" />
</p>

# 夜录 (Yelu)

**夜录** (*Yelu*, "night input / night record") is a fast, from-scratch, 100% offline Simplified/Traditional Chinese + English Input Method Engine (IME) for Windows 11, built in Rust.

Sibling project to [**夜读 (Yedu)**](https://github.com/caocaochan/hanstat).

## Features

- **100% Offline Pure-Rust AVX2 INT8 Neural Language Model:** Self-trained 19.3M-parameter (`8L × 384d` GQA) Transformer running locally on CPU with AVX2 SIMD (`~1 ms` next-word Auto-联想, prefix-shared top-12 full-sentence neural reranking).
- **Seamless Chinese ↔ English Typing:** Joint bilingual lattice lets you type mixed sentences like `zhegebugzenmefix` → `这个 bug 怎么 fix` without switching modes, and **`Ctrl+Space`** toggles pure English passthrough (`中` ↔ `英`) anytime while staying selected.
- **Proactive Post-Commit Prediction (Auto-联想):** Automatically suggests logical Chinese next words right after you commit, with continuous `Tab` / `1`–`5` / click chaining across up to 24 tokens of context — while staying completely silent during pure English typing.
- **Fragment-by-Fragment Selection & Keystroke Forgiveness:** Pick either the full sentence (`#1`) or clean left-to-right word/character fragments with 1-key `Backspace` undo, full `jianpin` support (`wsndls` → `我是你的老师`, `wbzdwznl` → `我不知道我在哪里`), and transposition/QWERTY typo recovery (`womne` → `我们`, `shenem` → `什么`, `wimen` → `我们`).
- **Full Unicode CJK Ext A–J & Expressive Input:** Includes rare characters like `biangbiangmian` → `𰻞𰻞面`, direct `uXXXX` hex code lookup (`u30ede` → `𰻞` with `U+30EDE` badge), `v`-mode Chinese & financial numerals/symbols (`v123` → `一百二十三`/`壹佰贰拾叁`, `v`/`vs`/`va`/`vg`/`vu`/`ve`), dynamic date/time/weekday (`rq`/`sj`/`xq`), opt-in inline emoji (`kaixin` → `😊`), Simplified / Traditional (with optional `「」` corner quotes) / Both script modes, and bundled Plangothic fallback fonts.
- **Fast 3-Layer Personal Learning:** Adapts immediately on commit with skip/backspace demotion, `Ctrl+Del` / right-click candidate banning, per-app profiles (including customizable English-default apps), and local persistence in `%APPDATA%\Yelu`.
- **Native Windows 11 UI — Zero Bloat:** Thin x64 + 32-bit WoW64 TSF COM DLL (`ime_tsf.dll`), Direct2D + DirectWrite + Windows 11 Acrylic candidate popup (5–9 candidates/page, mouse-clickable pills, wheel paging, right-click Copy/Ban menu, optional inline candidate preview, color-coded fading Mode HUD), native right-click taskbar menu, and a lightweight native Direct2D **Settings, Live Appearance Preview & Personal Dictionary Manager** window (no Electron, no WebView2).

## Download

Download the latest Windows installer (`Yelu-Setup-*.exe`) from [**Releases**](https://github.com/caocaochan/yelu/releases/latest).

### Shortcuts

| Shortcut | Action |
| --- | --- |
| `Space` / `1`–`9` / Click | Commit highlighted / numbered candidate or fragment |
| `Arrow Keys` / Mouse Wheel | Navigate candidates & flip pages (adapts to Horizontal/Vertical layout) |
| `-` / `=` / `PageUp` / `PageDown` | Flip candidate pages |
| `Tab` | Accept highlighted proactive prediction (chains continuously) |
| `Shift` (tap) / `Ctrl+Space` | Toggle Chinese IME ↔ English passthrough (`中` ↔ `英`) |
| `Ctrl+.` | Toggle Smart Chinese Punctuation (`。` ↔ `.`) |
| `Ctrl+Left` / `Ctrl+Right` / `Home` / `End` / `Delete` | Move cursor & edit inside active preedit buffer |
| `Ctrl+Shift+P` | Quick-toggle proactive Auto-联想 |
| `Ctrl+Del` / Right-Click | Permanently ban the highlighted/clicked candidate (unban in Settings → Dictionary) |
| `uXXXX` / `v` / `v123` / `rq` / `sj` / `xq` | Unicode hex lookup, symbols & Chinese numerals, dynamic date/time/weekday |
| `Enter` | Commit raw ASCII text literally |
| `Backspace` | Delete last key (or undo last locked fragment in 1 keystroke) |

## Workspace Layout

- `crates/ime-core` — Zero-dependency pure-Rust IME engine (Pinyin DAG + typo correction, ZH/EN tries, joint bilingual lattice, AVX2 INT8 neural LM, 3-layer personal memory, proactive predictor).
- `crates/ime-ipc` — Compact binary Named Pipe protocol (`ime_tsf.dll` ↔ `ime-daemon.exe`).
- `crates/ime-tsf` — Thin in-process Windows TSF COM DLL (x64 & i686 WoW64).
- `crates/ime-daemon` — Out-of-process daemon hosting the shared engine, Direct2D Acrylic popup, and native system tray menu.
- `crates/ime-reg` — TSF COM + Windows 11 Language Bar registration helper.
- `crates/ime-cli` — Interactive typing playground, dictionary builder, and accuracy/latency benchmark harness.
- `trainer/` — Offline corpus preparation, bigram enrichment, sequence distillation, PyTorch training, and INT8 `.imelm` export scripts.
- `installer/` & `scripts/` — Inno Setup 6 installer script and build automation.

## Building from Source

```powershell
# Run workspace tests
cargo test --release --workspace

# Run interactive playground or benchmark
cargo run --release -p ime-cli -- --dict data\ime_full.imedict --model data\models\ime_8m_int8.imelm --bench

# Build x64 + x86 WoW64 binaries and Windows installer (requires Inno Setup 6)
.\scripts\build_installer.ps1
```

## Licence

MIT — see [LICENSE](LICENSE).

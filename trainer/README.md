# Phase 2 Offline Model Trainer & Lexicon Pipeline

End-to-end pipeline to scale the dictionary to 100K+ Simplified Chinese + English entries and train/export the compact **~7.4M INT8 Causal Transformer** (`.imelm`) on a local RTX 5070 (12 GB VRAM).

## 1. Download & Compile 100K+ Dictionaries (No PyTorch Needed)
```powershell
python trainer/download_lexicons.py --out-dir data/lexicons --max-zh 120000 --max-en 40000
cargo run --release -p ime-cli -- --build-dict data/lexicons/zh_simplified.tsv data/lexicons/en_freq.txt data/ime_full.imedict
cargo run --release -p ime-cli -- --dict data/ime_full.imedict --bench
```

## 2. Set Up PyTorch CUDA Environment (RTX 5070)
```powershell
python -m venv .venv
.\.venv\Scripts\Activate.ps1
pip install torch --index-url https://download.pytorch.org/whl/cu128
pip install -r trainer/requirements.txt
```

## 3. Prepare Bilingual Shards, Train 8M Model, and Export `.imelm`
```powershell
# Stream Simplified ZH + ZH/EN code-switching data from Hugging Face & build 16K vocab
python trainer/prepare_data.py --max-docs 120000 --out-dir data/shards

# Train ~7.4M Causal Transformer (bf16 on RTX 5070, extra weight on Chinese predictions)
python trainer/train_lm.py --data-dir data/shards --out-dir checkpoints/ime_8m --steps 12000

# Quantize to per-row INT8 `.imelm` (~7.5 MB) for pure-Rust CPU inference
python trainer/export_imelm.py --ckpt checkpoints/ime_8m/best.pt --out data/models/ime_8m_int8.imelm

# Test & benchmark live inside Rust!
cargo run --release -p ime-cli -- --dict data/ime_full.imedict --model data/models/ime_8m_int8.imelm --bench
```

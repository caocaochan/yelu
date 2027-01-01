use std::env;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::time::Instant;

use ime_core::memory::AppContext;
use ime_core::neural::{Int8NeuralLm, KvCache, ModelConfig};
use ime_core::predictor::PredictionSensitivity;
use ime_core::{token_lang_label, EngineConfig, EngineOutcome, ImeEngine, KeyInput};

fn main() {
    let args: Vec<String> = env::args().collect();

    // Command: ime-cli --build-dict <zh_tsv> <en_freq> <out.imedict>
    if let Some(pos) = args.iter().position(|a| a == "--build-dict") {
        if pos + 3 >= args.len() {
            eprintln!("Usage: ime-cli --build-dict <zh_tsv_or_yaml> <en_freq_txt> <out.imedict>");
            std::process::exit(2);
        }
        let zh_path = PathBuf::from(&args[pos + 1]);
        let en_path = PathBuf::from(&args[pos + 2]);
        let out_path = PathBuf::from(&args[pos + 3]);
        build_binary_dictionary(&zh_path, &en_path, &out_path);
        return;
    }

    let dict_path = flag_value(&args, "--dict").map(PathBuf::from);
    let model_path = flag_value(&args, "--model").map(PathBuf::from);
    let eval_path = flag_value(&args, "--eval").map(PathBuf::from);
    let show_errors = flag_value(&args, "--show-errors")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let strict = args.iter().any(|a| a == "--strict");
    let json_out = args.iter().any(|a| a == "--json");
    let min_top1 = flag_value(&args, "--min-top1")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(80.0);

    if let Some(eval_p) = eval_path.as_deref() {
        let ok = run_tsv_eval(
            dict_path.as_deref(),
            model_path.as_deref(),
            eval_p,
            json_out,
            min_top1,
            show_errors,
        );
        if strict && !ok {
            std::process::exit(1);
        }
        return;
    }

    if args.iter().any(|a| a == "--bench" || a == "-b") {
        let ok = run_benchmarks(dict_path.as_deref(), model_path.as_deref(), json_out, min_top1);
        if strict && !ok {
            std::process::exit(1);
        }
        return;
    }
    run_interactive_playground(dict_path.as_deref(), model_path.as_deref());
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(|s| s.as_str())
}

fn load_engine(dict_path: Option<&std::path::Path>, model_path: Option<&std::path::Path>) -> ImeEngine {
    let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
    if let Some(p) = dict_path {
        let t0 = Instant::now();
        match engine.load_binary_dict(p) {
            Ok(stats) => println!(
                "Loaded binary dict `{}` in {:.1} ms ({} ZH, {} EN, {} bigrams, {} trigrams)",
                p.display(),
                t0.elapsed().as_secs_f64() * 1000.0,
                stats.zh_entries,
                stats.en_words,
                stats.bigrams,
                stats.trigrams
            ),
            Err(e) => {
                eprintln!("FATAL: failed to load --dict `{}`: {e}", p.display());
                std::process::exit(2);
            }
        }
    }
    if let Some(p) = model_path {
        let t0 = Instant::now();
        match engine.load_neural_model(p) {
            Ok(()) => println!(
                "Loaded INT8 neural model `{}` in {:.1} ms",
                p.display(),
                t0.elapsed().as_secs_f64() * 1000.0
            ),
            Err(e) => {
                eprintln!("FATAL: failed to load --model `{}`: {e}", p.display());
                std::process::exit(2);
            }
        }
    }
    engine
}

fn build_binary_dictionary(
    zh_path: &std::path::Path,
    en_path: &std::path::Path,
    out_path: &std::path::Path,
) {
    let t0 = Instant::now();
    let mut engine = ImeEngine::with_builtin_seed(EngineConfig::default());
    let zh_n = engine
        .load_external_zh_dict(zh_path)
        .expect("failed to load Chinese dictionary file");
    let en_n = engine
        .load_external_en_dict(en_path)
        .expect("failed to load English frequency file");
    let stats = engine
        .save_binary_dict(out_path)
        .expect("failed to write .imedict");
    println!(
        "Built `{}` in {:.1} ms (imported {} ZH + {} EN -> total {} ZH, {} EN, {} bigrams, {} trigrams)",
        out_path.display(),
        t0.elapsed().as_secs_f64() * 1000.0,
        zh_n,
        en_n,
        stats.zh_entries,
        stats.en_words,
        stats.bigrams,
        stats.trigrams
    );
}

fn run_benchmarks(
    dict_path: Option<&std::path::Path>,
    model_path: Option<&std::path::Path>,
    json_out: bool,
    min_top1_pct: f64,
) -> bool {
    println!("=== 夜录 (Yelu) Core Accuracy & Latency Benchmark Suite ===\n");

    let mut engine = load_engine(dict_path, model_path);
    let has_full_dict = engine.zh_lexicon.entry_count() > 50_000;
    println!(
        "Active lexicon: {} ZH entries | {} EN words | {} bigrams | {} trigrams | Neural LM: {}\n",
        engine.zh_lexicon.entry_count(),
        engine.en_trie.word_count(),
        engine.lm.ngram.bigram_count(),
        engine.lm.ngram.trigram_count(),
        if let Some(ref m) = engine.lm.neural {
            format!(
                "LOADED ({:.2}M params, {}L x {}d, seq={})",
                m.config.estimated_params() as f64 / 1e6,
                m.config.n_layers,
                m.config.d_model,
                m.config.max_seq_len
            )
        } else {
            "OFF (N-gram only)".to_string()
        },
    );

    // 1. Conversion Accuracy (Full ZH, Jianpin/Chengyu, Context-Aware, Typos, EN, Mixed, Ext-G)
    let mut cases: Vec<(&str, &str, AppContext, &[&str], &str)> = vec![
        ("ZH-Full", "jintiantianqizhenhao", AppContext::Chat, &[], "今天天气真好"),
        ("ZH-Full", "womenmingtianqugongsi", AppContext::Chat, &[], "我们明天去公司"),
        ("ZH-Full", "nihaoshijie", AppContext::General, &[], "你好世界"),
        ("ZH-Full", "zhegewentizenmejiejue", AppContext::Document, &[], "这个问题怎么解决"),
        ("ZH-Full", "keyibangwokankan", AppContext::Chat, &[], "可以帮我看看"),
        ("ZH-Full", "xiewanzhegegongneng", AppContext::Code, &[], "写完这个功能"),
        ("ZH-Abbrev", "sm", AppContext::Chat, &[], "什么"),
        ("ZH-Abbrev", "wm", AppContext::Chat, &[], "我们"),
        ("ZH-Abbrev", "nh", AppContext::Chat, &[], "你好"),
        ("ZH-Typo", "womne", AppContext::Chat, &[], "我们"),
        ("ZH-Typo", "shenem", AppContext::Chat, &[], "什么"),
        ("ZH-Typo", "wimen", AppContext::Chat, &[], "我们"),
        ("EN-Auto", "benchmark", AppContext::Code, &[], "benchmark"),
        ("EN-Auto", "commit", AppContext::Code, &[], "commit"),
        ("EN-Auto", "installer", AppContext::Code, &[], "installer"),
        ("EN-Auto", "latency", AppContext::Code, &[], "latency"),
        ("EN-Auto", "CamelCase", AppContext::Code, &[], "CamelCase"),
        ("Mixed", "zhegebugzenmefix", AppContext::Code, &[], "这个 bug 怎么 fix"),
        ("Mixed", "wogangpushleyigecommit", AppContext::Code, &[], "我刚 push 了一个 commit"),
        ("Mixed", "keyibangworeview", AppContext::Code, &[], "可以帮我 review"),
        ("Mixed", "xiewanpr", AppContext::Code, &[], "写完 PR"),
        ("Ext-G", "biangbiangmian", AppContext::Chat, &[], "𰻞𰻞面"),
        ("Ext-G", "u30ede", AppContext::General, &[], "𰻞"),
    ];
    if has_full_dict {
        let extra: &[(&str, &str, AppContext, &[&str], &str)] = &[
            ("ZH-Full", "wobuzhidaowozainali", AppContext::Chat, &[], "我不知道我在哪里"),
            ("ZH-Full", "xianzaishishenmeshihou", AppContext::Chat, &[], "现在是什么时候"),
            ("ZH-Full", "zhongguorenminyinhang", AppContext::Document, &[], "中国人民银行"),
            ("ZH-Full", "rengongzhinengjishu", AppContext::Document, &[], "人工智能技术"),
            ("ZH-Abbrev", "wsndls", AppContext::Chat, &[], "我是你的老师"),
            ("ZH-Abbrev", "wbzdwznl", AppContext::Chat, &[], "我不知道我在哪里"),
            ("ZH-Abbrev", "hsbd", AppContext::Chat, &[], "胡说八道"),
            ("ZH-Ctx", "gongsi", AppContext::Chat, &["我们", "明天", "去"], "公司"),
            ("ZH-Ctx", "jiejue", AppContext::Document, &["这个", "问题", "怎么"], "解决"),
        ];
        cases.extend_from_slice(extra);
    }

    let mut top1_hits = 0usize;
    let mut top5_hits = 0usize;

    for &(cat, input, app, ctx, expected) in &cases {
        engine.set_app_context(app, false);
        let ctx_vec: Vec<String> = ctx.iter().map(|s| (*s).to_string()).collect();
        let cands = engine.decode_stateless(input, &ctx_vec);
        let got_top1 = cands.first().map(|c| c.text.as_str()).unwrap_or("<none>");
        let is_top1 = got_top1 == expected;
        let is_top5 = cands.iter().take(5).any(|c| c.text == expected);
        if is_top1 {
            top1_hits += 1;
        }
        if is_top5 {
            top5_hits += 1;
        }
        let status = if is_top1 {
            "PASS (Top-1)"
        } else if is_top5 {
            "OK   (Top-5)"
        } else {
            "MISS"
        };
        println!("  [{cat:9}] {input:24} -> {got_top1:24} (expected: {expected})  [{status}]");
    }

    let top1_pct = (top1_hits as f64 / cases.len() as f64) * 100.0;
    let top5_pct = (top5_hits as f64 / cases.len() as f64) * 100.0;
    println!(
        "\nConversion Summary: Top-1 = {top1_hits}/{} ({top1_pct:.1}%), Top-5 = {top5_hits}/{} ({top5_pct:.1}%)",
        cases.len(),
        cases.len(),
    );

    // 2. Proactive Post-Commit Auto-Prediction Check (Strictly Chinese-Only!)
    println!("\n--- Proactive Post-Commit Auto-Prediction (Chinese-Only Auto-联想) ---");
    let pred_cases: &[(&str, AppContext, &[&str])] = &[
        ("women", AppContext::Chat, &["明天", "一起", "明天去公司"]),
        ("jintian", AppContext::Chat, &["天气", "天气真好"]),
        ("zhege", AppContext::Code, &["问题", "功能", "方案"]),
        ("wogang", AppContext::Code, &["写完", "写完这个", "发给"]),
    ];
    let mut pred_hits = 0usize;
    for &(input, app, any_expected) in pred_cases {
        engine.reset_context();
        engine.set_app_context(app, false);
        for c in input.chars() {
            engine.handle_key(KeyInput::Char(c));
        }
        let res = engine.handle_key(KeyInput::Space);
        let preds: Vec<String> = res
            .candidates
            .iter()
            .map(|c| format!("{}({:.0}%)", c.text, c.score * 100.0))
            .collect();
        let all_zh = res
            .candidates
            .iter()
            .all(|c| c.lang == ime_core::lattice::TokenLang::Chinese);
        let hit = all_zh
            && res
                .candidates
                .iter()
                .any(|c| any_expected.iter().any(|e| c.text == *e));
        if hit {
            pred_hits += 1;
        }
        println!(
            "  After committing {:10} [{:4}] -> {}  [{}]",
            res.commit.as_deref().unwrap_or(""),
            app.as_str(),
            preds.join(", "),
            if hit { "PASS" } else { "MISS" }
        );
    }

    // Verify pure English stays silent
    engine.reset_context();
    engine.set_app_context(AppContext::Code, false);
    for c in "hello".chars() {
        engine.handle_key(KeyInput::Char(c));
    }
    let en_res = engine.handle_key(KeyInput::Space);
    println!(
        "  After committing {:10} [code] -> silent={}  [{}]",
        en_res.commit.as_deref().unwrap_or(""),
        !en_res.prediction_mode,
        if !en_res.prediction_mode { "PASS" } else { "MISS" }
    );
    println!("Proactive Prediction Summary: {pred_hits}/{} + EN-silent verified", pred_cases.len());

    // 2b. Live Unseen-Context Neural Predictions (proving the self-trained .imelm works on brand-new contexts!)
    if let Some(ref model) = engine.lm.neural {
        println!("\n--- Live Trained INT8 Neural Model: Unseen-Context Chinese Predictions ---");
        let probes: &[&[&str]] = &[
            &["我", "觉得"],
            &["今天", "晚上"],
            &["因为", "这个"],
            &["这个", "项目"],
            &["数据", "库"],
            &["人工", "智能"],
            &["解决", "bug"],
            &["使用", "python"],
            &["如果", "可以"],
            &["希望", "大家"],
        ];
        for &ctx_toks in probes {
            let mut cache = KvCache::new(&model.config);
            let mut h = model.forward_step(model.bos_id, &mut cache);
            for &tok in ctx_toks {
                let id = model.lookup_token(tok).unwrap_or(model.unk_id);
                h = model.forward_step(id, &mut cache);
            }
            let preds = model.predict_top_k_chinese(&h, 6);
            let formatted: Vec<String> = preds
                .iter()
                .map(|(w, lp)| format!("{}({:.0}%)", w, lp.exp() * 100.0))
                .collect();
            println!(
                "  Context {:18} -> {}",
                ctx_toks.join(" "),
                formatted.join(", ")
            );
        }
    }

    // 3. Online 1-Shot User Learning Check
    println!("\n--- Online 1-Shot Personal Learning ---");
    engine.reset_context();
    engine.set_app_context(AppContext::Code, false);
    engine.memory.teach_word("yelu", "夜录");
    engine.memory.teach_word("wudikuai", "无敌快");
    for c in "yelu".chars() {
        engine.handle_key(KeyInput::Char(c));
    }
    engine.handle_key(KeyInput::Space);
    for c in "wudikuai".chars() {
        engine.handle_key(KeyInput::Char(c));
    }
    engine.handle_key(KeyInput::Space);

    engine.reset_context();
    for c in "yelu".chars() {
        engine.handle_key(KeyInput::Char(c));
    }
    let after = engine.handle_key(KeyInput::Space);
    let learned_ok = after.candidates.iter().any(|c| c.text == "无敌快");
    println!(
        "  Auto-predicted next after `夜录`: {:?}  [{}]",
        after.candidates.iter().map(|c| &c.text).collect::<Vec<_>>(),
        if learned_ok { "PASS" } else { "MISS" }
    );

    // 4. Latency Microbenchmark (Lattice + Proactive + Real 8M INT8 Transformer CPU Step!)
    println!("\n--- CPU Latency Benchmark ---");
    let bench_inputs = [
        "jintiantianqizhenhao",
        "womenmingtianqugongsi",
        "zhegebugzenmefix",
        "wogangpushleyigecommit",
        "benchmark",
    ];
    let mut decode_us = Vec::with_capacity(500);
    for i in 0..500 {
        let s = bench_inputs[i % bench_inputs.len()];
        let t0 = Instant::now();
        let _ = engine.decode_stateless(s, &[]);
        decode_us.push(t0.elapsed().as_micros() as f64);
    }
    decode_us.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  Joint Bilingual Decode (500x)     : P50 = {:.3} ms | P95 = {:.3} ms | P99 = {:.3} ms",
        decode_us[250] / 1000.0,
        decode_us[475] / 1000.0,
        decode_us[495] / 1000.0
    );

    let ctx = vec!["我们".to_string(), "明天".to_string()];
    let mut pred_us = Vec::with_capacity(500);
    for _ in 0..500 {
        let t0 = Instant::now();
        let _ = engine.predictor.predict(
            &ctx,
            AppContext::Chat,
            false,
            &engine.lm,
            &engine.memory,
            &engine.config.prediction,
        );
        pred_us.push(t0.elapsed().as_micros() as f64);
    }
    pred_us.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  Proactive Auto-Predict (500x)     : P50 = {:.3} ms | P95 = {:.3} ms | P99 = {:.3} ms",
        pred_us[250] / 1000.0,
        pred_us[475] / 1000.0,
        pred_us[495] / 1000.0
    );

    // Incremental keystroke-by-keystroke typing latency WITH realistic non-empty left context
    // (measures real prefix-cached KV neural reranking!).
    let realistic_ctx = vec![
        "今天".to_string(),
        "天气".to_string(),
        "真好".to_string(),
        "，".to_string(),
        "我们".to_string(),
        "准备".to_string(),
    ];
    let mut inc_us = Vec::with_capacity(200);
    for _ in 0..10 {
        let mut buf = String::new();
        for ch in "mingtianqugongsikaihui".chars() {
            buf.push(ch);
            let t0 = Instant::now();
            let _ = engine.decode_stateless(&buf, &realistic_ctx);
            inc_us.push(t0.elapsed().as_micros() as f64);
        }
    }
    inc_us.sort_by(|a, b| a.total_cmp(b));
    let inc_p50_ms = inc_us[inc_us.len() / 2] / 1000.0;
    let inc_p95_ms = inc_us[(inc_us.len() * 95) / 100] / 1000.0;
    println!(
        "  Incremental Keystroke w/ 6-tok Ctx: P50 = {inc_p50_ms:.3} ms | P95 = {inc_p95_ms:.3} ms"
    );

    // Benchmark the ACTUAL loaded `.imelm` neural model if provided; only synthesize 8M fallback
    // when no `--model` was passed so reported latencies reflect the real shipped model!
    let synthetic_fallback;
    let (neural_ref, label): (&Int8NeuralLm, String) = if let Some(ref loaded) = engine.lm.neural {
        (
            loaded,
            format!(
                "Loaded INT8 Transformer ({:.2}M params, {}L x {}d, seq={})",
                loaded.config.estimated_params() as f64 / 1e6,
                loaded.config.n_layers,
                loaded.config.d_model,
                loaded.config.max_seq_len,
            ),
        )
    } else {
        let cfg = ModelConfig::target_8m();
        let vocab: Vec<String> = (0..cfg.vocab_size)
            .map(|i| {
                if i == 0 {
                    "<BOS>".to_string()
                } else if i < 12000 {
                    format!("词{i}")
                } else {
                    format!("en{i}")
                }
            })
            .collect();
        synthetic_fallback = Int8NeuralLm::synthetic_for_bench(cfg, vocab);
        (
            &synthetic_fallback,
            format!(
                "Synthetic 8M INT8 Transformer ({:.2}M params, {}L x {}d — pass --model for real)",
                cfg.estimated_params() as f64 / 1e6,
                cfg.n_layers,
                cfg.d_model,
            ),
        )
    };
    let mut cache = KvCache::new(&neural_ref.config);
    let _ = neural_ref.forward_step(0, &mut cache);

    let mut step_us = Vec::with_capacity(60);
    let mut rerank_us = Vec::with_capacity(60);
    let mut zh_pred_us = Vec::with_capacity(20);
    let cand_ids: Vec<usize> = (10..34).collect();

    for step in 0..60 {
        if cache.pos >= neural_ref.config.max_seq_len.saturating_sub(16).max(16) {
            cache.clear();
        }
        let t0 = Instant::now();
        let h = neural_ref.forward_step((step % 500) + 1, &mut cache);
        step_us.push(t0.elapsed().as_micros() as f64);

        let t1 = Instant::now();
        let _ = neural_ref.score_candidate_ids(&h, &cand_ids);
        rerank_us.push(t1.elapsed().as_micros() as f64);

        if step < 20 {
            let t2 = Instant::now();
            let _ = neural_ref.predict_top_k_chinese(&h, 5);
            zh_pred_us.push(t2.elapsed().as_micros() as f64);
        }
    }
    step_us.sort_by(|a, b| a.total_cmp(b));
    rerank_us.sort_by(|a, b| a.total_cmp(b));
    zh_pred_us.sort_by(|a, b| a.total_cmp(b));
    println!("\n  {label}:");
    println!(
        "    1-Token KV-Cache Step           : P50 = {:.3} ms | P95 = {:.3} ms",
        step_us[30] / 1000.0,
        step_us[57] / 1000.0
    );
    println!(
        "    24-Candidate Targeted Rerank    : P50 = {:.3} ms | P95 = {:.3} ms",
        rerank_us[30] / 1000.0,
        rerank_us[57] / 1000.0
    );
    println!(
        "    Chinese-Only Top-5 Next Predict : P50 = {:.3} ms | P95 = {:.3} ms",
        zh_pred_us[10] / 1000.0,
        zh_pred_us[18] / 1000.0
    );

    if json_out {
        println!(
            "\n{{\"top1_hits\":{top1_hits},\"top5_hits\":{top5_hits},\"total_cases\":{},\"top1_pct\":{top1_pct:.2},\"top5_pct\":{top5_pct:.2},\"decode_p50_ms\":{:.3},\"decode_p95_ms\":{:.3},\"inc_keystroke_p50_ms\":{inc_p50_ms:.3},\"inc_keystroke_p95_ms\":{inc_p95_ms:.3},\"pred_p50_ms\":{:.3},\"nn_step_p50_ms\":{:.3},\"nn_zh_pred_p50_ms\":{:.3}}}",
            cases.len(),
            decode_us[250] / 1000.0,
            decode_us[475] / 1000.0,
            pred_us[250] / 1000.0,
            step_us[30] / 1000.0,
            zh_pred_us[10] / 1000.0,
        );
    }

    top1_pct >= min_top1_pct
}

fn char_accuracy(expected: &str, got: &str) -> (usize, usize) {
    let e: Vec<char> = expected.chars().collect();
    let g: Vec<char> = got.chars().collect();
    if e.is_empty() {
        return (0, 0);
    }
    // Simple LCS-based character accuracy so insertions/deletions don't shift every remaining char.
    let m = e.len();
    let n = g.len();
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in 1..=m {
        for j in 1..=n {
            dp[i][j] = if e[i - 1].to_ascii_lowercase() == g[j - 1].to_ascii_lowercase() {
                dp[i - 1][j - 1] + 1
            } else {
                dp[i - 1][j].max(dp[i][j - 1])
            };
        }
    }
    (dp[m][n], m)
}

fn run_tsv_eval(
    dict_path: Option<&std::path::Path>,
    model_path: Option<&std::path::Path>,
    eval_path: &std::path::Path,
    json_out: bool,
    min_top1_pct: f64,
    show_errors: usize,
) -> bool {
    use std::collections::BTreeMap;

    let mut engine = load_engine(dict_path, model_path);
    let content = std::fs::read_to_string(eval_path).expect("failed to read --eval TSV");

    #[derive(Default)]
    struct CatStat {
        total: usize,
        top1: usize,
        top5: usize,
        char_ok: usize,
        char_tot: usize,
    }

    let mut cats: BTreeMap<String, CatStat> = BTreeMap::new();
    let mut latencies_us: Vec<f64> = Vec::new();
    let mut errors: Vec<(String, String, String, String)> = Vec::new();

    for (line_no, line) in content.lines().enumerate() {
        if line_no == 0 && line.starts_with("category\t") {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 5 {
            continue;
        }
        let cat = parts[0];
        let app = AppContext::from_str_tag(parts[1]);
        let ctx: Vec<String> = if parts[2].is_empty() {
            Vec::new()
        } else {
            parts[2].split('|').map(|s| s.to_string()).collect()
        };
        let pinyin = parts[3];
        let expected = parts[4];

        engine.set_app_context(app, false);
        let t0 = Instant::now();
        let cands = engine.decode_stateless(pinyin, &ctx);
        latencies_us.push(t0.elapsed().as_micros() as f64);

        let got1 = cands.first().map(|c| c.text.as_str()).unwrap_or("");
        let hit1 = got1.eq_ignore_ascii_case(expected);
        let hit5 = cands
            .iter()
            .take(5)
            .any(|c| c.text.eq_ignore_ascii_case(expected));
        let (c_ok, c_tot) = char_accuracy(expected, got1);

        let st = cats.entry(cat.to_string()).or_default();
        st.total += 1;
        if hit1 {
            st.top1 += 1;
        } else if errors.len() < show_errors {
            let top3: Vec<&str> = cands.iter().take(3).map(|c| c.text.as_str()).collect();
            errors.push((
                cat.to_string(),
                pinyin.to_string(),
                expected.to_string(),
                top3.join(" | "),
            ));
        }
        if hit5 {
            st.top5 += 1;
        }
        st.char_ok += c_ok;
        st.char_tot += c_tot;
    }

    let mut tot = 0usize;
    let mut tot_top1 = 0usize;
    let mut tot_top5 = 0usize;
    let mut tot_cok = 0usize;
    let mut tot_ctot = 0usize;
    let mut val_tot = 0usize;
    let mut val_top1 = 0usize;
    let mut val_top5 = 0usize;
    let mut val_cok = 0usize;
    let mut val_ctot = 0usize;
    let mut diag_tot = 0usize;
    let mut diag_top1 = 0usize;
    let mut diag_top5 = 0usize;

    println!("\n=== Held-Out Pinyin-to-Hanzi Evaluation (`{}`) ===", eval_path.display());
    for (cat, st) in &cats {
        let p1 = (st.top1 as f64 / st.total.max(1) as f64) * 100.0;
        let p5 = (st.top5 as f64 / st.total.max(1) as f64) * 100.0;
        let ca = (st.char_ok as f64 / st.char_tot.max(1) as f64) * 100.0;
        println!(
            "  [{cat:10}] Top-1 = {:4}/{:4} ({:5.1}%) | Top-5 = {:4}/{:4} ({:5.1}%) | CharAcc = {:5.1}%",
            st.top1, st.total, p1, st.top5, st.total, p5, ca
        );
        tot += st.total;
        tot_top1 += st.top1;
        tot_top5 += st.top5;
        tot_cok += st.char_ok;
        tot_ctot += st.char_tot;
        if cat.starts_with("Val-") {
            val_tot += st.total;
            val_top1 += st.top1;
            val_top5 += st.top5;
            val_cok += st.char_ok;
            val_ctot += st.char_tot;
        } else {
            diag_tot += st.total;
            diag_top1 += st.top1;
            diag_top5 += st.top5;
        }
    }

    latencies_us.sort_by(|a, b| a.total_cmp(b));
    let p50_ms = latencies_us.get(latencies_us.len() / 2).copied().unwrap_or(0.0) / 1000.0;
    let p95_ms = latencies_us
        .get((latencies_us.len() * 95) / 100)
        .copied()
        .unwrap_or(0.0)
        / 1000.0;
    let all_p1 = (tot_top1 as f64 / tot.max(1) as f64) * 100.0;
    let all_p5 = (tot_top5 as f64 / tot.max(1) as f64) * 100.0;
    let all_ca = (tot_cok as f64 / tot_ctot.max(1) as f64) * 100.0;
    let val_p1 = (val_top1 as f64 / val_tot.max(1) as f64) * 100.0;
    let val_p5 = (val_top5 as f64 / val_tot.max(1) as f64) * 100.0;
    let val_ca = (val_cok as f64 / val_ctot.max(1) as f64) * 100.0;
    let diag_p1 = (diag_top1 as f64 / diag_tot.max(1) as f64) * 100.0;
    let diag_p5 = (diag_top5 as f64 / diag_tot.max(1) as f64) * 100.0;

    println!(
        "\n  Held-Out Val ({val_tot}): Top-1 = {val_top1}/{val_tot} ({val_p1:.1}%) | Top-5 = {val_top5}/{val_tot} ({val_p5:.1}%) | CharAcc = {val_ca:.1}%"
    );
    println!(
        "  Diagnostics  ({diag_tot}): Top-1 = {diag_top1}/{diag_tot} ({diag_p1:.1}%) | Top-5 = {diag_top5}/{diag_tot} ({diag_p5:.1}%)"
    );
    println!(
        "  OVERALL      ({tot}): Top-1 = {tot_top1}/{tot} ({all_p1:.1}%) | Top-5 = {tot_top5}/{tot} ({all_p5:.1}%) | CharAcc = {all_ca:.1}% | Latency P50={p50_ms:.2}ms P95={p95_ms:.2}ms"
    );

    if !errors.is_empty() {
        println!("\n--- Sample Errors (first {}) ---", errors.len());
        for (cat, py, exp, got) in &errors {
            println!("  [{cat:10}] {py:26} exp={exp:16} got=[{got}]");
        }
    }

    if json_out {
        println!(
            "\n{{\"total\":{tot},\"top1_pct\":{all_p1:.2},\"top5_pct\":{all_p5:.2},\"char_acc_pct\":{all_ca:.2},\"val_top1_pct\":{val_p1:.2},\"val_top5_pct\":{val_p5:.2},\"val_char_acc_pct\":{val_ca:.2},\"diag_top1_pct\":{diag_p1:.2},\"p50_ms\":{p50_ms:.3},\"p95_ms\":{p95_ms:.3}}}"
        );
    }

    all_p1 >= min_top1_pct
}

fn run_interactive_playground(
    dict_path: Option<&std::path::Path>,
    model_path: Option<&std::path::Path>,
) {
    let mut engine = load_engine(dict_path, model_path);
    let mut doc = String::new();
    let mut last_outcome = EngineOutcome {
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
    };

    println!("==========================================================");
    println!("  Custom ZH+EN IME Interactive Playground");
    println!("==========================================================");
    println!("Type pinyin/English/mixed text and press Enter to preview & commit.");
    println!("(Proactive post-commit predictions are Chinese-only!)");
    println!("Commands:");
    println!("  <text>              Type text -> shows candidates; add ` 1..5` to pick candidate");
    println!("  t / tab             Accept #1 proactive Chinese prediction (chains!)");
    println!("  1..5                Accept proactive Chinese prediction #1..#5");
    println!("  :app code|chat|doc|general   Switch active app profile");
    println!("  :pred on|off|conservative|balanced|aggressive   Toggle/tune auto-prediction");
    println!("  :teach <py> <word>  Teach a custom word immediately");
    println!("  :ban <word>         Permanently ban a candidate");
    println!("  :stats              Show engine & personal memory stats");
    println!("  :reset              Clear document & context");
    println!("  :quit               Exit\n");

    let stdin = io::stdin();
    let mut stdout = io::stdout();

    loop {
        print!(
            "\n[App:{} | AutoPred:{}] Doc: \"{}\"\n> ",
            engine.app_context().as_str(),
            if engine.config.prediction.enabled { "ON" } else { "OFF" },
            doc
        );
        let _ = stdout.flush();

        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed == ":quit" || trimmed == ":q" {
            break;
        }
        if trimmed == ":reset" {
            doc.clear();
            engine.reset_context();
            println!("  [reset]");
            continue;
        }
        if trimmed == ":stats" {
            let (u, b, k, ban) = engine.memory.stats_summary();
            println!(
                "  Lexicon: {} ZH, {} EN | Neural: {} | Personal: {} unigrams, {} bigrams, {} kNN entries, {} banned",
                engine.zh_lexicon.entry_count(),
                engine.en_trie.word_count(),
                if engine.lm.has_neural() { "ON" } else { "OFF" },
                u,
                b,
                k,
                ban
            );
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(":app ") {
            let app = AppContext::from_str_tag(rest.trim());
            engine.set_app_context(app, false);
            println!("  Switched active app context -> {}", app.as_str());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(":pred ") {
            match rest.trim() {
                "on" => engine.config.prediction.enabled = true,
                "off" => {
                    engine.config.prediction.enabled = false;
                    engine.clear_ephemeral_state();
                }
                "conservative" => {
                    engine.config.prediction.enabled = true;
                    engine.config.prediction.sensitivity = PredictionSensitivity::Conservative;
                }
                "balanced" => {
                    engine.config.prediction.enabled = true;
                    engine.config.prediction.sensitivity = PredictionSensitivity::Balanced;
                }
                "aggressive" => {
                    engine.config.prediction.enabled = true;
                    engine.config.prediction.sensitivity = PredictionSensitivity::Aggressive;
                }
                other => println!("  Unknown option `{other}`"),
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(":teach ") {
            let mut parts = rest.split_whitespace();
            if let (Some(py), Some(word)) = (parts.next(), parts.next()) {
                engine.memory.teach_word(py, word);
                println!("  Learned `{py}` -> `{word}` immediately.");
            } else {
                println!("  Usage: :teach <pinyin> <word>");
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(":ban ") {
            let w = rest.trim();
            engine.memory.ban_candidate(w);
            println!("  Banned `{w}` permanently.");
            continue;
        }

        if (trimmed == "t" || trimmed == "tab") && last_outcome.prediction_mode {
            last_outcome = engine.handle_key(KeyInput::Tab);
            if let Some(ref c) = last_outcome.commit {
                doc.push_str(c);
                println!("  Accepted prediction -> `{c}`");
            }
            print_outcome(&last_outcome);
            continue;
        }
        if trimmed.len() == 1 && last_outcome.prediction_mode {
            if let Some(d) = trimmed.chars().next().and_then(|c| c.to_digit(10)) {
                if (1..=9).contains(&d) {
                    last_outcome = engine.handle_key(KeyInput::Digit(d as u8));
                    if let Some(ref c) = last_outcome.commit {
                        doc.push_str(c);
                        println!("  Accepted prediction #{d} -> `{c}`");
                    }
                    print_outcome(&last_outcome);
                    continue;
                }
            }
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let (typed, choice) = if parts.len() == 2 {
            if let Ok(d) = parts[1].parse::<u8>() {
                (parts[0], d)
            } else {
                (trimmed, 1)
            }
        } else {
            (parts[0], 1)
        };

        let mut preview = None;
        for c in typed.chars() {
            preview = Some(engine.handle_key(KeyInput::Char(c)));
        }
        if let Some(ref p) = preview {
            println!("  Preedit: {}", p.preedit);
            for (i, cand) in p.candidates.iter().take(5).enumerate() {
                println!(
                    "    {}. {} [{}] (score {:.2})",
                    i + 1,
                    cand.text,
                    token_lang_label(cand.lang),
                    cand.score
                );
            }
        }

        last_outcome = if choice == 1 {
            engine.handle_key(KeyInput::Space)
        } else {
            engine.handle_key(KeyInput::Digit(choice))
        };
        if let Some(ref c) = last_outcome.commit {
            doc.push_str(c);
            println!("  Committed -> `{c}`");
        }
        print_outcome(&last_outcome);
    }
}

fn print_outcome(out: &EngineOutcome) {
    if out.prediction_mode && !out.candidates.is_empty() {
        let items: Vec<String> = out
            .candidates
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{}.{}({:.0}%)", i + 1, c.text, c.score * 100.0))
            .collect();
        let ghost = out
            .ghost_preview
            .as_deref()
            .map(|g| format!(" | Ghost(Tab): `{g}`"))
            .unwrap_or_default();
        println!("  [Auto-联想 Next] {}{}", items.join("  "), ghost);
    }
}

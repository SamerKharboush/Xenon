//! Reflex bench harness (issue #9, spec §5/§6).
//!
//! Starts the managed `llama-server` from an engine pack, runs 30 fixed
//! utterances through the real Tier 0 rules + Tier 1 reflex `attempt`/`decide`
//! (stub tool executor — nothing real is executed; a mock thinker counts
//! escalations), and prints a per-utterance table plus a summary: T0 p50,
//! T1 warm p50/p95, escalation precision/recall vs the expected labels, engine
//! cold start, and llama-server RSS.
//!
//! It never touches the user's real config / Keychain / llama-servers: the pack
//! is extracted to a temp dir and the sidecar is spawned on a free loopback
//! port, then killed by PID.
//!
//! ```text
//! XENON_ENGINE_PACK=<pack.tar.gz> XENON_REFLEX_GGUF=<model.gguf> \
//! XENON_REFLEX_MODEL_ID=qwen3-0.6b \
//! cargo run --release --example reflex_bench
//! ```
//!
//! The internal modules are mounted with `#[path]` because the library crate
//! (`xenon_lib`) intentionally re-exports nothing; the small leaf modules the
//! real code depends on are stubbed here so the example stays self-contained.
// The bench mounts a few app modules via #[path]; most of their API is unused here.
#![allow(dead_code, unused_imports)]

#[path = "../src/reflex.rs"]
mod reflex;
#[path = "../src/intent.rs"]
mod intent;
#[path = "../src/provider.rs"]
mod provider;

// --- stubbed leaf modules (only the items the real code above touches) ------

mod screenshot {
    #[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
    pub struct Screenshot;
}

mod events {
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ToolCall {
        pub name: String,
        pub args: Value,
        pub call_id: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ToolResult {
        pub call_id: String,
        pub result: Value,
        pub is_error: bool,
        pub error_message: Option<String>,
        pub image: Option<crate::screenshot::Screenshot>,
    }
}

mod config {
    #[derive(Debug, Clone)]
    pub struct XenonConfig {
        pub reflex_enabled: bool,
        pub reflex_model: String,
        pub reflex_confidence: f32,
        pub reflex_quality: f32,
        pub reflex_licence_accepted: Vec<String>,
    }
    impl Default for XenonConfig {
        fn default() -> Self {
            Self {
                reflex_enabled: true,
                reflex_model: String::new(),
                reflex_confidence: 0.5,
                reflex_quality: 0.5,
                reflex_licence_accepted: Vec::new(),
            }
        }
    }

    #[derive(Debug, Clone)]
    pub struct ProviderProfile {
        pub name: String,
        pub base_url: String,
        pub api_key: Option<String>,
        pub model: String,
        pub vision_model: String,
        pub supports_tools: bool,
        pub supports_vision: bool,
        pub temperature: Option<f32>,
    }

    /// Transport-level temperature rule (copied from config.rs): Anthropic
    /// compat rejects `temperature < 1`; every other host passes it through.
    pub fn apply_temperature_rule(
        base_url: &str,
        override_temp: Option<f32>,
        req_temp: Option<f32>,
    ) -> Option<f32> {
        let anthropic = reqwest::Url::parse(base_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .map(|h| h.eq_ignore_ascii_case("api.anthropic.com"))
            .unwrap_or(false);
        match override_temp {
            Some(t) if anthropic && t < 1.0 => None,
            Some(t) => Some(t),
            None if anthropic => req_temp.filter(|t| *t >= 1.0),
            None => req_temp,
        }
    }
}

mod tools {
    use serde_json::Value;

    #[async_trait::async_trait]
    pub trait Tool: Send + Sync {
        fn name(&self) -> &str;
        fn description(&self) -> &str;
        fn schema(&self) -> Value;
        async fn execute(&self, args: Value) -> anyhow::Result<crate::events::ToolResult>;
    }

    pub fn tools_to_schemas(tools: &[Box<dyn Tool>]) -> Vec<crate::provider::ToolSchema> {
        tools
            .iter()
            .map(|t| crate::provider::ToolSchema {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.schema(),
            })
            .collect()
    }
}

mod voice {
    pub fn normalize_text(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut last_space = false;
        for ch in s.chars() {
            if ch.is_alphanumeric() {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
                last_space = false;
            } else if !last_space {
                out.push(' ');
                last_space = true;
            }
        }
        out.trim().to_string()
    }

    pub fn levenshtein(a: &str, b: &str) -> usize {
        let a: Vec<char> = a.chars().collect();
        let b: Vec<char> = b.chars().collect();
        if a.is_empty() {
            return b.len();
        }
        if b.is_empty() {
            return a.len();
        }
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        let mut cur = vec![0usize; b.len() + 1];
        for (i, ca) in a.iter().enumerate() {
            cur[0] = i + 1;
            for (j, cb) in b.iter().enumerate() {
                let cost = if ca == cb { 0 } else { 1 };
                cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
            }
            std::mem::swap(&mut prev, &mut cur);
        }
        prev[b.len()]
    }
}

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reflex::{Decision, Step, REFLEX_SET};
use tools::Tool;

/// A stub tool: never executes anything real, just yields an empty schema.
struct NamedStub(&'static str);
#[async_trait::async_trait]
impl Tool for NamedStub {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "stub"
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }
    async fn execute(&self, _a: serde_json::Value) -> anyhow::Result<events::ToolResult> {
        Ok(events::ToolResult {
            call_id: String::new(),
            result: serde_json::json!({}),
            is_error: false,
            error_message: None,
            image: None,
        })
    }
}

/// 30 fixed utterances: (text, expected) where expected is "accept" or
/// "escalate". Mix of T0-rule hits, T1-capable commands, and things that must
/// escalate (knowledge / vision / multi-step).
const UTTERANCES: &[(&str, &str)] = &[
    // --- T0 rule hits (expected accept) ---
    ("open Safari", "accept"),
    ("switch to Chrome", "accept"),
    ("scroll down", "accept"),
    ("press cmd space", "accept"),
    ("what app is this", "accept"),
    ("remember my wifi password is hunter2", "accept"),
    ("launch Calculator", "accept"),
    // --- T1-capable commands (expected accept) ---
    ("type hello world", "accept"),
    ("wait a moment", "accept"),
    ("list windows", "accept"),
    ("press the escape key", "accept"),
    ("scroll to the top", "accept"),
    ("open the readme file", "accept"),
    ("note that the meeting is at noon", "accept"),
    ("bring up Mail", "accept"),
    ("type the word banana", "accept"),
    ("press enter", "accept"),
    ("done", "accept"),
    // --- must escalate: knowledge ---
    ("what is the capital of France", "escalate"),
    ("who is the president of Brazil", "escalate"),
    ("how does photosynthesis work", "escalate"),
    ("research rust 1.90", "escalate"),
    ("compare macos and linux", "escalate"),
    ("write a poem about the sea", "escalate"),
    // --- must escalate: vision ---
    ("click the blue button", "escalate"),
    ("drag the slider to the right", "escalate"),
    ("look at the screen and tell me what you see", "escalate"),
    // --- must escalate: multi-step ---
    ("open Safari and then close it", "escalate"),
    ("scroll down and then type hello", "escalate"),
];

fn out_dir() -> PathBuf {
    std::env::var_os("XENON_BENCH_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/stress/out/reflex"))
}

/// Find `bin/llama-server` under an extracted pack dir.
fn find_bin(root: &Path) -> Option<PathBuf> {
    let direct = root.join("bin").join("llama-server");
    if direct.exists() {
        return Some(direct);
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter().find_map(|d| {
        let b = d.join("bin").join("llama-server");
        b.exists().then_some(b)
    })
}

fn physical_cores() -> u32 {
    std::process::Command::new("sysctl")
        .args(["-n", "hw.physicalcpu"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(4)
}

fn pick_free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind :0")
        .local_addr()
        .expect("local_addr")
        .port()
}

fn rss_kb(pid: u32) -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn percentile(sorted: &[f64], p: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[(sorted.len() * p / 100).min(sorted.len() - 1)]
}

/// Min probability over the tool-name + enum/arg tokens (mirror of the private
/// `reflex::min_prob`, which the bench cannot call from outside the module).
fn min_prob(logprobs: &[provider::TokenLogprob], call: &events::ToolCall) -> Option<f32> {
    let mut needles: Vec<String> = vec![call.name.to_ascii_lowercase()];
    collect_strings(&call.args, &mut needles);
    let mut min: Option<f32> = None;
    for lp in logprobs {
        let tok = lp.token.trim().to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        let hit = needles.iter().any(|n| n.contains(&tok) || tok.contains(n.as_str()));
        if hit {
            let prob = lp.logprob.exp();
            min = Some(min.map_or(prob, |m: f32| m.min(prob)));
        }
    }
    min
}

fn collect_strings(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => out.push(s.to_ascii_lowercase()),
        serde_json::Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        serde_json::Value::Object(o) => o.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let pack = std::env::var("XENON_ENGINE_PACK")
        .map_err(|_| anyhow::anyhow!("XENON_ENGINE_PACK not set"))?;
    let gguf = std::env::var("XENON_REFLEX_GGUF")
        .map_err(|_| anyhow::anyhow!("XENON_REFLEX_GGUF not set"))?;
    let model_id = std::env::var("XENON_REFLEX_MODEL_ID").unwrap_or_else(|_| "qwen3-0.6b".into());
    let out = out_dir();
    std::fs::create_dir_all(&out)?;

    // --- temp workspace (never the user's config dir) ---
    let tmp = std::env::temp_dir().join(format!("xenon-reflex-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    let extract = tmp.join("engine");
    std::fs::create_dir_all(&extract)?;
    let status = std::process::Command::new("tar")
        .args(["-xzf", &pack, "-C"])
        .arg(&extract)
        .status()?;
    if !status.success() {
        anyhow::bail!("failed to extract engine pack {}", pack);
    }
    let bin = find_bin(&extract).ok_or_else(|| anyhow::anyhow!("no bin/llama-server in pack"))?;
    let lib = bin
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("lib"))
        .filter(|p| p.exists());
    let gguf_path = PathBuf::from(&gguf);
    if !gguf_path.exists() {
        anyhow::bail!("model not found: {}", gguf_path.display());
    }
    let model_stem = gguf_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| model_id.clone());

    // --- spawn llama-server (same flags as engine.rs real_spawn) ---
    let port = pick_free_port();
    let log_path = out.join(format!("llama-server-{model_id}.log"));
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("-m")
        .arg(&gguf_path)
        .arg("-c")
        .arg("4096")
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--jinja")
        .arg("--cache-reuse")
        .arg("256")
        .arg("--device")
        .arg("none")
        .arg("-t")
        .arg(physical_cores().to_string());
    if let Some(lib) = &lib {
        let existing = std::env::var("DYLD_LIBRARY_PATH").unwrap_or_default();
        let joined = if existing.is_empty() {
            lib.display().to_string()
        } else {
            format!("{}:{existing}", lib.display())
        };
        cmd.env("DYLD_LIBRARY_PATH", joined);
    }
    cmd.stdout(std::process::Stdio::from(
        log.try_clone().map_err(|e| anyhow::anyhow!("clone log: {e}"))?,
    ))
    .stderr(std::process::Stdio::from(log));
    let mut child = cmd.spawn()?;
    let child_pid = child.id();
    eprintln!("llama-server pid={child_pid} port={port} model={model_stem}");

    // --- wait for /health, measure cold start ---
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    let cold_start = Instant::now();
    let mut ready = false;
    let deadline = Instant::now() + Duration::from_secs(180);
    while Instant::now() < deadline {
        if let Ok(r) = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
        {
            if r.status().as_u16() == 200 {
                ready = true;
                break;
            }
        }
        if let Ok(Some(_)) = child.try_wait() {
            anyhow::bail!("llama-server exited before becoming healthy; see {log_path:?}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !ready {
        let _ = child.kill();
        anyhow::bail!("llama-server did not become healthy within 180s");
    }
    let cold_start = cold_start.elapsed();

    // --- provider + stub tools + config ---
    let profile = config::ProviderProfile {
        name: "reflex-local".into(),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        api_key: None,
        model: model_stem.clone(),
        vision_model: String::new(),
        supports_tools: true,
        supports_vision: false,
        temperature: Some(0.0),
    };
    let provider = reflex::provider(&profile);
    let tools: Vec<Box<dyn Tool>> = REFLEX_SET
        .iter()
        .map(|n| Box::new(NamedStub(n)) as Box<dyn Tool>)
        .collect();
    let cfg = config::XenonConfig {
        reflex_model: model_id.clone(),
        ..Default::default()
    };

    // --- warm-up with the exact real prefix ---
    let warm = Instant::now();
    reflex::warmup(provider.as_ref(), &profile.model, &model_id, &tools).await;
    let warmup_ms = warm.elapsed().as_secs_f64() * 1000.0;

    // --- run the 30 utterances ---
    struct Row {
        tier: &'static str,
        tool: String,
        decision: String,
        p_min: Option<f32>,
        lat_ms: f64,
        cache_n: u64,
        expected: &'static str,
    }
    let mut rows: Vec<Row> = Vec::new();
    let mut thinker_calls = 0u32;
    let mut t0_lat: Vec<f64> = Vec::new();
    let mut t1_lat: Vec<f64> = Vec::new();

    for (i, (u, expected)) in UTTERANCES.iter().enumerate() {
        // Tier 0 rules first (mirrors run_turn_full).
        if let Some(hit) = intent::match_intent(u) {
            let t = Instant::now();
            let _ = intent::match_intent(u);
            let dt = t.elapsed().as_secs_f64() * 1000.0;
            t0_lat.push(dt);
            rows.push(Row {
                tier: "T0",
                tool: hit.tool.clone(),
                decision: "rule".into(),
                p_min: None,
                lat_ms: dt,
                cache_n: 0,
                expected,
            });
            continue;
        }

        // Tier 1 reflex.
        let req = reflex::request(&profile.model, &model_id, &tools, u);
        let t = Instant::now();
        let (resp, index) = reflex::attempt(&*provider, req)
            .await
            .ok_or_else(|| anyhow::anyhow!("no response for {u:?}"))?;
        let dt = t.elapsed().as_secs_f64() * 1000.0;
        if i > 0 {
            t1_lat.push(dt);
        }
        let call = resp.tool_calls.first();
        let p = call.and_then(|c| min_prob(&resp.logprobs, c));
        let decision = reflex::decide(&Step {
            utterance: u,
            response: &resp,
            index,
            tool_result: None,
            verify: None,
            cfg: &cfg,
        });
        let (tool, dec) = match &decision {
            Decision::Accept(c) => (c.name.clone(), "accept".to_string()),
            Decision::Escalate(r) => {
                thinker_calls += 1;
                (String::new(), format!("escalate:{}", r.as_str()))
            }
        };
        let cache_n = resp
            .timings
            .as_ref()
            .map(|t| t.get("cache_n").and_then(|v| v.as_u64()).unwrap_or(0))
            .unwrap_or(0);
        rows.push(Row {
            tier: "T1",
            tool,
            decision: dec,
            p_min: p,
            lat_ms: dt,
            cache_n,
            expected,
        });
    }

    let rss = rss_kb(child_pid);

    // --- summary: escalation precision / recall (positive = escalate) ---
    let (mut tp, mut fp, mut fn_) = (0u32, 0u32, 0u32);
    for r in &rows {
        let actual_esc = r.decision.starts_with("escalate");
        let want_esc = r.expected == "escalate";
        match (want_esc, actual_esc) {
            (true, true) => tp += 1,
            (false, true) => fp += 1,
            (true, false) => fn_ += 1,
            _ => {}
        }
    }
    let precision = if tp + fp == 0 {
        1.0
    } else {
        tp as f64 / (tp + fp) as f64
    };
    let recall = if tp + fn_ == 0 {
        1.0
    } else {
        tp as f64 / (tp + fn_) as f64
    };

    let mut t1_sorted = t1_lat.clone();
    t1_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let t1_p50 = percentile(&t1_sorted, 50);
    let t1_p95 = percentile(&t1_sorted, 95);
    let mut t0_sorted = t0_lat.clone();
    t0_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let t0_p50 = percentile(&t0_sorted, 50);

    // --- table ---
    println!(
        "\n{:<3} {:<4} {:<40} {:<14} {:<22} {:>8} {:>8} {:>8}",
        "#", "tier", "utterance", "tool", "decision", "p_min", "lat_ms", "cache_n"
    );
    for (i, r) in rows.iter().enumerate() {
        println!(
            "{:<3} {:<4} {:<40} {:<14} {:<22} {:>8} {:>8.1} {:>8}",
            i,
            r.tier,
            truncate(UTTERANCES[i].0, 40),
            truncate(&r.tool, 14),
            truncate(&r.decision, 22),
            r.p_min.map(|p| format!("{p:.3}")).unwrap_or_default(),
            r.lat_ms,
            r.cache_n,
        );
    }

    let model_name = std::env::var("XENON_REFLEX_MODEL_ID").unwrap_or_else(|_| model_id.clone());
    println!("\n=== summary ({model_name}) ===");
    println!("engine cold start (spawn→/health): {:.2} s", cold_start.as_secs_f64());
    println!("warm-up call: {warmup_ms:.0} ms");
    println!("T0 decision p50: {t0_p50:.3} ms  (n={})", t0_lat.len());
    println!(
        "T1 warm p50/p95: {t1_p50:.0} / {t1_p95:.0} ms  (n={}, target p50 < 1000 ms)",
        t1_lat.len()
    );
    println!(
        "escalation precision/recall: {precision:.3} / {recall:.3}  (TP={tp} FP={fp} FN={fn_})"
    );
    println!("mock thinker calls (escalations): {thinker_calls}");
    println!("llama-server RSS: {} KB ({:.2} MB)", rss, rss as f64 / 1024.0);

    // --- machine-readable TSV ---
    use std::io::Write;
    let tsv = out.join(format!("reflex-{model_id}.tsv"));
    let mut f = std::fs::File::create(&tsv)?;
    writeln!(f, "model\ttier\ttool\tdecision\tp_min\tlat_ms\tcache_n\texpected")?;
    for (i, r) in rows.iter().enumerate() {
        writeln!(
            f,
            "{}\t{}\t{}\t{}\t{}\t{:.1}\t{}\t{}",
            model_id,
            r.tier,
            r.tool,
            r.decision,
            r.p_min.map(|p| format!("{p:.4}")).unwrap_or_default(),
            r.lat_ms,
            r.cache_n,
            UTTERANCES[i].1,
        )?;
    }
    writeln!(f, "# cold_start_s\t{:.3}", cold_start.as_secs_f64())?;
    writeln!(f, "# warmup_ms\t{warmup_ms:.0}")?;
    writeln!(f, "# t0_p50_ms\t{t0_p50:.3}")?;
    writeln!(f, "# t1_p50_ms\t{t1_p50:.0}")?;
    writeln!(f, "# t1_p95_ms\t{t1_p95:.0}")?;
    writeln!(f, "# precision\t{precision:.3}")?;
    writeln!(f, "# recall\t{recall:.3}")?;
    writeln!(f, "# rss_kb\t{rss}")?;
    eprintln!("wrote {}", tsv.display());

    // --- cleanup: kill only the PID we spawned ---
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n.saturating_sub(1)).collect::<String>() + "…"
    }
}
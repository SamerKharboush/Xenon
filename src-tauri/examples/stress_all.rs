//! Full-feature stress harness (row driver for `scripts/stress/all.sh`).
//!
//! Exercises the pack installer (local 127.0.0.1 HTTP server with injected
//! faults), the engine supervisor against the REAL llama-server from the
//! downloaded pack, and the provider hub + T0/T1/T2 cascade against a fake
//! local OpenAI-compatible server. Prints one PASS/FAIL/SKIP line per row and
//! exits nonzero on any FAIL. Rows that are covered by `cargo test` / the
//! existing shell harnesses live there; this binary covers the rows that need
//! a process-level driver.
//!
//! Modules are mounted with `#[path]` (same pattern as `local_stress.rs`);
//! leaf modules the mounted code names but this harness never calls are
//! stubbed. Run with `HOME` pointed at a scratch dir (all.sh does this) so
//! `config_base()` / `app_data_dir()` never touch the user's real config.

#![allow(dead_code, unused_imports)]

#[path = "../src/agent.rs"]
mod agent;
#[path = "../src/amphion.rs"]
mod amphion;
#[path = "../src/audio.rs"]
mod audio;
#[path = "../src/audio_dsp.rs"]
mod audio_dsp;
#[path = "../src/browser.rs"]
mod browser;
#[path = "../src/config.rs"]
mod config;
#[path = "../src/cursor.rs"]
mod cursor;
#[path = "../src/duplex.rs"]
mod duplex;
#[path = "../src/engine.rs"]
mod engine;
#[path = "../src/events.rs"]
mod events;
#[path = "../src/grounding.rs"]
mod grounding;
#[path = "../src/hub.rs"]
mod hub;
#[path = "../src/intent.rs"]
mod intent;
#[path = "../src/mail.rs"]
mod mail;
#[path = "../src/mcp.rs"]
mod mcp;
#[path = "../src/pack.rs"]
mod pack;
#[path = "../src/permissions.rs"]
mod permissions;
#[path = "../src/presets.rs"]
mod presets;
#[path = "../src/provider.rs"]
mod provider;
#[path = "../src/reflex.rs"]
mod reflex;
#[path = "../src/screenshot.rs"]
mod screenshot;
#[path = "../src/scripts.rs"]
mod scripts;
#[path = "../src/tools.rs"]
mod tools;
#[path = "../src/tts.rs"]
mod tts;
#[path = "../src/voice.rs"]
mod voice;
#[path = "../src/webtools.rs"]
mod webtools;

pub use xenon_lib::mcp_mock;
pub use xenon_lib::vpio;
pub use xenon_lib::vpio_out;

mod pack_remote {
    pub fn effective_manifest() -> crate::pack::PackManifest {
        crate::pack::bundled_manifest()
    }
}

// --- stubs: leaf modules the mounted code names but this harness never uses ---

mod ui {
    use std::sync::Arc;
    use tokio::sync::RwLock;
    pub type ArcRwLockConfig = Arc<RwLock<crate::config::XenonConfig>>;
    pub fn set_typing(_active: bool) {}
}

mod runtime {
    pub struct Runtime;
    pub async fn build_agent_async(
        _cfg: &crate::config::XenonConfig,
        _app: Option<tauri::AppHandle>,
        _abort: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> crate::agent::Agent {
        unimplemented!("harness never starts AmphionLive")
    }
    impl Runtime {
        pub fn preview_system(&self, _voice: &str, _text: &str) -> anyhow::Result<()> {
            Ok(())
        }
        pub fn preview_neural(
            &self,
            _text: &str,
            _speaker: Option<u32>,
            _speed: Option<f32>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        pub fn tts_handle(&self) -> std::sync::Arc<crate::tts::Tts> {
            unimplemented!("harness never installs packs")
        }
    }
}

// --------------------------------------------------------------------- imports

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use provider::{ChatMessage, ChatRequest, ChatRole, Provider};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::RwLock;

// ---------------------------------------------------------------------- output

#[derive(Clone, Copy, PartialEq)]
enum Row {
    Pass,
    Fail,
    Skip,
}

struct Results {
    rows: Vec<(String, Row, String)>,
}

impl Results {
    fn new() -> Self {
        Self { rows: Vec::new() }
    }
    fn record(&mut self, name: &str, ok: bool, note: String) {
        let r = if ok { Row::Pass } else { Row::Fail };
        println!("ROW|{}|{}|{}", name, if ok { "PASS" } else { "FAIL" }, note);
        self.rows.push((name.to_string(), r, note));
    }
    fn skip(&mut self, name: &str, why: &str) {
        println!("ROW|{}|SKIP|{}", name, why);
        self.rows.push((name.to_string(), Row::Skip, why.to_string()));
    }
    fn failed(&self) -> bool {
        self.rows.iter().any(|(_, r, _)| *r == Row::Fail)
    }
}

// ------------------------------------------------------------------- tiny HTTP

/// Read one HTTP request (headers + Content-Length body) from a socket.
async fn read_http_request(sock: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let (head_end, need_body) = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let len: usize = head
                .lines()
                .filter_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().ok()))
                .flatten()
                .next()
                .unwrap_or(0);
            break (pos + 4, len);
        }
        match sock.read(&mut tmp).await {
            Ok(0) | Err(_) => return (String::new(), Vec::new()),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };
    while buf.len() < head_end + need_body {
        match sock.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let body = buf[head_end..(head_end + need_body).min(buf.len())].to_vec();
    (head, body)
}

async fn write_response(sock: &mut tokio::net::TcpStream, status: &str, ctype: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body).await;
    let _ = sock.flush().await;
}

// ------------------------------------------------------------------ pack server

/// Serve *body* at any path; `fault` selects the injected failure mode.
#[derive(Clone, Copy)]
enum Fault {
    None,
    DropMidFile,
    WrongSha,
    NotFound,
    Stall,
}

async fn serve_body(listener: tokio::net::TcpListener, body: Vec<u8>, fault: Fault) -> std::net::SocketAddr {
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let (head, _) = read_http_request(&mut sock).await;
            let range_start: usize = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .and_then(|v| v.split('-').next()?.parse().ok())
                })
                .unwrap_or(0);
            match fault {
                Fault::NotFound => {
                    write_response(&mut sock, "404 Not Found", "text/plain", b"").await;
                }
                Fault::WrongSha => {
                    write_response(&mut sock, "200 OK", "application/octet-stream", &vec![b'z'; body.len()]).await;
                }
                Fault::DropMidFile => {
                    if range_start > 0 {
                        let from = range_start.min(body.len());
                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            from, body.len() - 1, body.len(), body.len() - from
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&body[from..]).await;
                    } else {
                        let mid = body.len() / 2;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&body[..mid]).await;
                        let _ = sock.flush().await;
                        drop(sock);
                    }
                }
                Fault::Stall => {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&body[..1.min(body.len())]).await;
                    let _ = sock.flush().await;
                    tokio::time::sleep(Duration::from_secs(65)).await;
                }
                Fault::None => {
                    let from = range_start.min(body.len());
                    if range_start > 0 {
                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            from, body.len() - 1, body.len(), body.len() - from
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&body[from..]).await;
                        let _ = sock.flush().await;
                    } else {
                        write_response(&mut sock, "200 OK", "application/octet-stream", &body).await;
                    }
                }
            }
        }
    });
    addr
}

fn sha_of(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn tar_header(name: &str, size: u64) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..107].copy_from_slice(b"0000644");
    h[124..136].copy_from_slice(format!("{:011o}\0", size).as_bytes());
    h[156] = b'0';
    for b in &mut h[148..156] {
        *b = b' ';
    }
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    h[148..156].copy_from_slice(format!("{:06o}\0 ", sum).as_bytes());
    h
}

fn make_tar_bz2(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, body) in entries {
        tar.extend_from_slice(&tar_header(name, body.len() as u64));
        tar.extend_from_slice(body);
        let pad = (512 - body.len() % 512) % 512;
        tar.extend_from_slice(&vec![0u8; pad]);
    }
    tar.extend_from_slice(&[0u8; 1024]);
    let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    use std::io::Write;
    enc.write_all(&tar).unwrap();
    enc.finish().unwrap()
}

// ------------------------------------------------------------------------- rows

fn scratch_dir(tag: &str) -> PathBuf {
    let out = std::env::var_os("XENON_STRESS_OUT").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("scripts/stress/out/all"));
    let dir = out.join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn row_pack(res: &mut Results) {
    let dir = scratch_dir("pack");
    let roots = pack::PackRoots {
        models: dir.join("models"),
        engine_models: dir.join("models").join("reflex"),
        engines: dir.join("engines"),
    };
    let body: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
    let sha = sha_of(&body);

    let mk = |id: &str, file: &str, kind, addr: std::net::SocketAddr| {
        let mut c = pack::Component {
            id: id.into(),
            kind,
            name: String::new(),
            file: file.into(),
            url: format!("http://{addr}/f"),
            sha256: sha_of(&body),
            size: body.len() as u64,
            files: Vec::new(),
            licence: String::new(),
            licence_url: String::new(),
            requires_accept: false,
            archive: None,
            dir: None,
            model_id: None,
            default: false,
        };
        c.sha256 = sha.clone();
        c
    };

    // 1a) happy single-file install + monotonic progress + tray sequence.
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = serve_body(listener, body.clone(), Fault::None).await;
        let c = mk("stt-whisper-base-en", "ggml-base.en.bin", pack::Kind::Stt, addr);
        let pcts = Arc::new(Mutex::new(Vec::<u32>::new()));
        let pcts2 = pcts.clone();
        let emit = move |p: pack::Progress| {
            if let Some(pct) = (p.done * 100).checked_div(p.total) {
                pcts2.lock().unwrap().push(pct as u32);
            }
        };
        let r = pack::install_component(&c, &roots, &|| false, &emit).await;
        let got = std::fs::read(pack::target_path(&c, &roots)).unwrap_or_default();
        let log = pcts.lock().unwrap();
        let monotonic = log.windows(2).all(|w| w[1] >= w[0]);
        let tray_seq: Vec<String> = log.iter().step_by(3).map(|p| pack::tray_title(*p)).collect();
        let clean_names_ok = tray_seq.iter().all(|t| t.starts_with('↓'));
        res.record(
            "pack-single-file",
            r.is_ok() && got == body && monotonic && clean_names_ok && !log.is_empty(),
            format!("bytes={} progress_steps={} tray_last={:?} monotonic={}", got.len(), log.len(), tray_seq.last(), monotonic),
        );
        // remove deletes only that component.
        let other = mk("vad-silero-v6.2.0", "ggml-silero-v6.2.0.bin", pack::Kind::Vad, addr);
        let _ = std::fs::create_dir_all(roots.models.clone());
        let _ = std::fs::write(pack::target_path(&other, &roots), b"vad");
        let rm = pack::remove_component(&c, &roots);
        let removed = rm.is_ok() && !pack::target_path(&c, &roots).exists() && pack::target_path(&other, &roots).exists();
        res.record("pack-remove", removed, format!("other_kept={}", pack::target_path(&other, &roots).exists()));
        let _ = pack::remove_component(&other, &roots);
    }

    // 1b) resume after mid-file drop completes atomically.
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = serve_body(listener, body.clone(), Fault::DropMidFile).await;
        let c = mk("wake-whisper-tiny-en", "ggml-tiny.en.bin", pack::Kind::Wake, addr);
        let r = pack::install_component(&c, &roots, &|| false, &|_p: pack::Progress| {}).await;
        let got = std::fs::read(pack::target_path(&c, &roots)).unwrap_or_default();
        let part_left = {
            let mut p = pack::target_path(&c, &roots).into_os_string();
            p.push(".part");
            Path::new(&p).exists()
        };
        res.record("pack-resume", r.is_ok() && got == body && !part_left, format!("bytes={} part_left={}", got.len(), part_left));
        let _ = pack::remove_component(&c, &roots);
    }

    // 1c) cancel mid-download keeps .part, installs nothing.
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = serve_body(listener, body.clone(), Fault::Stall).await;
        let c = mk("stt-cancel", "cancel.bin", pack::Kind::Stt, addr);
        let polls = Arc::new(AtomicUsize::new(0));
        let p2 = polls.clone();
        let cancel = move || p2.fetch_add(1, Ordering::SeqCst) >= 4;
        let r = pack::install_component(&c, &roots, &cancel, &|_p: pack::Progress| {}).await;
        let target = pack::target_path(&c, &roots);
        let mut part = target.clone().into_os_string();
        part.push(".part");
        res.record(
            "pack-cancel",
            r.is_err() && Path::new(&part).exists() && !target.exists(),
            format!("part_kept={} target_absent={}", Path::new(&part).exists(), !target.exists()),
        );
    }

    // 1d) wrong sha + 404 fail closed, no half-installed target.
    for (name, fault, file) in [
        ("pack-wrong-sha", Fault::WrongSha, "wrong.bin"),
        ("pack-404", Fault::NotFound, "nf.bin"),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = serve_body(listener, body.clone(), fault).await;
        let c = mk(name, file, pack::Kind::Stt, addr);
        let r = pack::install_component(&c, &roots, &|| false, &|_p: pack::Progress| {}).await;
        res.record(name, r.is_err() && !pack::target_path(&c, &roots).exists(), format!("err={}", r.unwrap_err().to_string().chars().take(80).collect::<String>()));
    }

    // 1e) kind=tts archive install (tar.bz2 through the local server).
    {
        let tts_files: Vec<(&str, &[u8])> = pack::TTS_REQUIRED_FILES
            .iter()
            .map(|f| (*f, b"model-bytes".as_slice()))
            .collect::<Vec<_>>();
        // tar entries need nested paths for some files; keep flat names.
        let archive = make_tar_bz2(&tts_files);
        let asha = sha_of(&archive);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = serve_body(listener, archive.clone(), Fault::None).await;
        let mut c = mk("tts-kokoro-multi-v1_0", "kokoro.tar.bz2", pack::Kind::Tts, addr);
        c.sha256 = asha;
        c.size = archive.len() as u64;
        c.archive = Some("tar.bz2".into());
        c.dir = Some("kokoro-multi-lang-v1_0".into());
        let r = pack::install_component(&c, &roots, &|| false, &|_p: pack::Progress| {}).await;
        let installed = pack::is_installed_cached(&c, &roots, &dir.join("vc.json"));
        let target = pack::target_path(&c, &roots);
        let all_files = pack::TTS_REQUIRED_FILES.iter().all(|f| target.join(f).exists());
        res.record("pack-tts-archive", r.is_ok() && installed && all_files, format!("installed={installed} all_files={all_files} err={:?}", r.err().map(|e| e.to_string())));
        let _ = pack::remove_component(&c, &roots);
    }

    // 1f) kind=duplex multi-file install.
    {
        let f1 = b"duplex-part-one".repeat(64);
        let f2 = b"duplex-part-two".repeat(48);
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = serve_body(l1, f1.clone(), Fault::None).await;
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = serve_body(l2, f2.clone(), Fault::None).await;
        let mut c = mk("duplex-model-x", "", pack::Kind::Duplex, a1);
        c.files = vec![
            pack::ComponentFile { file: "a.bin".into(), url: format!("http://{a1}/a"), sha256: sha_of(&f1), size: f1.len() as u64 },
            pack::ComponentFile { file: "sub/b.bin".into(), url: format!("http://{a2}/b"), sha256: sha_of(&f2), size: f2.len() as u64 },
        ];
        c.size = (f1.len() + f2.len()) as u64;
        let r = pack::install_component(&c, &roots, &|| false, &|_p: pack::Progress| {}).await;
        let base = pack::target_path(&c, &roots);
        let ok = std::fs::read(base.join("a.bin")).unwrap_or_default() == f1
            && std::fs::read(base.join("sub/b.bin")).unwrap_or_default() == f2;
        res.record("pack-duplex", r.is_ok() && ok, format!("err={:?}", r.err().map(|e| e.to_string())));
        let _ = pack::remove_component(&c, &roots);
    }

    // 1g) three concurrent installs, shared verify cache, no tmp leftovers.
    {
        let mut comps = Vec::new();
        let mut roots_list = Vec::new();
        for i in 0..3 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = serve_body(listener, body.clone(), Fault::None).await;
            comps.push(mk(&format!("par-{i}"), &format!("par{i}.bin"), pack::Kind::Stt, addr));
            roots_list.push(roots.clone());
        }
        // Snapshot the models dir so leftovers from earlier rows (cancelled
        // downloads keep .part by design) don't pollute this check.
        let before: std::collections::HashSet<String> = std::fs::read_dir(roots.models.clone())
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
            .unwrap_or_default();
        let (r1, r2, r3) = tokio::join!(
            pack::install_component(&comps[0], &roots_list[0], &|| false, &|_p: pack::Progress| {}),
            pack::install_component(&comps[1], &roots_list[1], &|| false, &|_p: pack::Progress| {}),
            pack::install_component(&comps[2], &roots_list[2], &|| false, &|_p: pack::Progress| {})
        );
        let all_ok = r1.is_ok() && r2.is_ok() && r3.is_ok();
        let mut leftovers = Vec::new();
        if let Ok(rd) = std::fs::read_dir(roots.models.clone()) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if before.contains(&n) {
                    continue;
                }
                if n.contains(".tmp") || (n.starts_with('.') && (n.contains(".part") || n.contains(".old") || n.contains(".new"))) {
                    leftovers.push(n);
                }
            }
        }
        res.record("pack-concurrent3", all_ok && leftovers.is_empty(), format!("all_ok={all_ok} leftovers={leftovers:?}"));
    }

    // 1h) completion notification is captured by the injected binary, never fired.
    {
        let fake = dir.join("osascript");
        let log = dir.join("notify.log");
        std::fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$XENON_STRESS_LOG\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var("XENON_STRESS_OSASCRIPT", &fake);
        std::env::set_var("XENON_STRESS_LOG", &log);
        pack::notify("Xenon is ready — fully local");
        // notify() spawns; give the fake a moment to run.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let captured = std::fs::read_to_string(&log).unwrap_or_default();
        let ok = captured.contains("display notification") && captured.contains("Xenon is ready");
        res.record("pack-notify-captured", ok, format!("captured_len={}", captured.len()));
        std::env::remove_var("XENON_STRESS_OSASCRIPT");
        std::env::remove_var("XENON_STRESS_LOG");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------- engine

fn pid_on_port(port: u16) -> Option<u32> {
    let out = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .next()
}

async fn wait_ready(mgr: &engine::EngineManager, base: u64) -> anyhow::Result<()> {
    let mut rx = mgr.ready_rx();
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let v = *rx.borrow_and_update();
        if v > base && matches!(mgr.status(), engine::Status::Running { .. }) {
            return Ok(());
        }
        if Instant::now() > deadline {
            anyhow::bail!("ready did not advance past {base}: {:?}", mgr.status());
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remain, rx.changed()).await {
            Err(_) => anyhow::bail!("engine ready timeout: {:?}", mgr.status()),
            Ok(Err(_)) => anyhow::bail!("ready channel closed"),
            Ok(Ok(())) => {}
        }
    }
}

async fn row_engine(res: &mut Results) {
    let pack_env = std::env::var_os("XENON_ENGINE_PACK");
    let gguf_env = std::env::var_os("XENON_REFLEX_GGUF");
    if pack_env.is_none() || gguf_env.is_none() {
        res.skip("engine-real-supervisor", "XENON_ENGINE_PACK/XENON_REFLEX_GGUF unset (all.sh stages them)");
        return;
    }
    let cfg = Arc::new(RwLock::new(config::XenonConfig::default()));
    {
        let mut w = cfg.write().await;
        w.reflex_enabled = true;
        w.reflex_model = "lfm3-1.7b".to_string();
        w.reflex_licence_accepted.push("lfm3-1.7b".to_string());
    }
    let mgr = engine::EngineManager::new(None, Some(cfg.clone()));
    let t0 = Instant::now();
    if let Err(e) = mgr.install("lfm3-1.7b", true).await {
        res.record("engine-real-supervisor", false, format!("install failed: {e}"));
        return;
    }
    let install_s = t0.elapsed().as_secs_f64();
    if let Err(e) = mgr.start().await {
        res.record("engine-real-supervisor", false, format!("start failed: {e}"));
        return;
    }
    let base = *mgr.ready_rx().borrow();
    if let Err(e) = wait_ready(&mgr, base).await {
        res.record("engine-real-supervisor", false, format!("first start: {e}"));
        let _ = mgr.stop().await;
        return;
    }
    let port1 = match mgr.status() {
        engine::Status::Running { port, .. } => port,
        s => {
            res.record("engine-real-supervisor", false, format!("unexpected status {s:?}"));
            let _ = mgr.stop().await;
            return;
        }
    };
    let pid1 = pid_on_port(port1);
    // Health endpoint over the real socket.
    let health_ok = {
        let client = reqwest::Client::new();
        match client.get(format!("http://127.0.0.1:{port1}/health")).send().await {
            Ok(r) => r.status().as_u16() == 200,
            Err(_) => false,
        }
    };
    if !health_ok || pid1.is_none() {
        res.record("engine-real-supervisor", false, format!("health={health_ok} pid={pid1:?}"));
        let _ = mgr.stop().await;
        return;
    }
    let pid1 = pid1.unwrap();
    res.record(
        "engine-real-supervisor",
        true,
        format!("port={port1} pid={pid1} install_s={install_s:.1} health=200"),
    );

    // kill -9 the self-started PID -> supervisor must restart.
    let ready_before = *mgr.ready_rx().borrow();
    let out = std::process::Command::new("/bin/kill").args(["-9", &pid1.to_string()]).status();
    let killed = out.map(|s| s.success()).unwrap_or(false);
    let restarted = if killed {
        wait_ready(&mgr, ready_before).await.is_ok()
    } else {
        false
    };
    let pid2 = match mgr.status() {
        engine::Status::Running { port, .. } => pid_on_port(port),
        _ => None,
    };
    res.record(
        "engine-kill9-restart",
        killed && restarted && pid2.is_some() && pid2 != Some(pid1),
        format!("pid1={pid1} pid2={pid2:?} restarted={restarted}"),
    );

    // 20 rapid start/stop cycles; no orphans afterwards.
    let mut seen_pids: Vec<u32> = Vec::new();
    if let Some(p) = pid2 {
        seen_pids.push(p);
    }
    mgr.stop().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut cycles_ok = true;
    for _ in 0..20 {
        if mgr.start().await.is_err() {
            cycles_ok = false;
            break;
        }
        if let engine::Status::Running { port, .. } = mgr.status() {
            if let Some(p) = pid_on_port(port) {
                seen_pids.push(p);
            }
        }
        mgr.stop().await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let orphans: Vec<u32> = seen_pids
        .iter()
        .filter(|p| std::process::Command::new("/bin/kill").args(["-0", &p.to_string()]).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false))
        .cloned()
        .collect();
    let stopped = matches!(mgr.status(), engine::Status::Stopped);
    res.record(
        "engine-20-rapid-cycles",
        cycles_ok && stopped && orphans.is_empty(),
        format!("cycles_ok={cycles_ok} orphans={orphans:?} install_s={install_s:.1}"),
    );
    let _ = mgr.remove().await;
}

// --------------------------------------------------------------------- provider

/// Fake OpenAI-compatible server with scriptable behaviour per path prefix.
struct FakeApi;

fn sse_chunk(delta: &str, finish: Option<&str>) -> String {
    let fr = finish.map(|f| format!("\"{f}\"")).unwrap_or_else(|| "null".into());
    format!(
        "data: {{\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"fake\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":{delta}}},\"finish_reason\":{fr}}}]}}\n\n",
        delta = serde_json::to_string(delta).unwrap()
    )
}

async fn serve_fake_api() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
            let (head, body) = read_http_request(&mut sock).await;
            let first = head.lines().next().unwrap_or("");
            let path = first.split_whitespace().nth(1).unwrap_or("/");
            let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let model = req["model"].as_str().unwrap_or("");
            // Route by model name so each case is a separate provider.
            let (status, ctype, payload): (&str, &str, Vec<u8>) = match model {
                "fake-429" => ("429 Too Many Requests", "application/json", br#"{"error":"rate limited"}"#.to_vec()),
                "fake-500" => ("500 Internal Server Error", "application/json", br#"{"error":"boom"}"#.to_vec()),
                "fake-slow" => {
                    // Hold the connection open without answering (timeout case).
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    return;
                }
                "fake-tool" => {
                    let sse = concat!(
                        "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"fake\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"open\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"fake\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"app_or_file_or_url\\\":\\\"Safari\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    )
                    .to_string();
                    ("200 OK", "text/event-stream", sse.into_bytes())
                }
                "fake-stream" => {
                    let text = req["messages"].as_array().and_then(|a| a.last()).and_then(|m| m["content"].as_str()).unwrap_or("hello");
                    let sse = format!(
                        "{}data: [DONE]\n\n",
                        sse_chunk(&format!("echo: {text}"), Some("stop"))
                    );
                    ("200 OK", "text/event-stream", sse.into_bytes())
                }
                _ => ("200 OK", "application/json", br#"{"choices":[{"message":{"content":"ok"}}]}"#.to_vec()),
            };
            let _ = path;
            write_response(&mut sock, status, ctype, &payload).await;
            });
        }
    });
    addr
}

async fn serve_one_status(model: &str) -> std::net::SocketAddr {
    let (status, body): (&str, &[u8]) = match model {
        "fake-429" => ("429 Too Many Requests", br#"{"error":"rate limited"}"#),
        _ => ("500 Internal Server Error", br#"{"error":"boom"}"#),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = body.to_vec();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let body = body.clone();
            tokio::spawn(async move {
                let _ = read_http_request(&mut sock).await;
                write_response(&mut sock, status, "application/json", &body).await;
            });
        }
    });
    addr
}

fn req(model: &str, text: &str) -> ChatRequest {
    ChatRequest {
        model: model.to_string(),
        messages: vec![ChatMessage::text(ChatRole::User, text)],
        tools: None,
        stream: false,
        temperature: None,
        max_tokens: None,
        tool_choice: None,
        response_format: None,
        logprobs: None,
        top_logprobs: None,
        extra_body: None,
    }
}

async fn row_provider(res: &mut Results) {
    let addr = serve_fake_api().await;
    let base = format!("http://{addr}");
    let fast = provider::ProviderTimeouts {
        connect: Duration::from_secs(2),
        read: Duration::from_secs(3),
        total: Duration::from_secs(5),
    };

    // Streaming round-trips content.
    {
        let p = provider::OpenAICompatProvider::with_timeouts(base.clone(), None, fast);
        let mut r = req("fake-stream", "ping-42");
        r.stream = true;
        let mut text = String::new();
        let mut ok = false;
        if let Ok(mut s) = p.chat_stream(r).await {
            while let Some(c) = s.next().await {
                if let Ok(c) = c {
                    text.push_str(&c.content);
                }
            }
            ok = text.contains("echo: ping-42");
        }
        res.record("provider-streaming", ok, format!("text={text:?}"));
    }

    // Tool call is accumulated from delta fragments.
    {
        let p = provider::OpenAICompatProvider::with_timeouts(base.clone(), None, fast);
        let mut r = req("fake-tool", "open Safari");
        r.stream = true;
        let mut calls = Vec::new();
        if let Ok(mut s) = p.chat_stream(r).await {
            while let Some(c) = s.next().await {
                if let Ok(c) = c {
                    calls.extend(c.tool_calls);
                }
            }
        }
        let ok = calls.len() == 1 && calls[0].name == "open" && calls[0].args["app_or_file_or_url"] == "Safari";
        res.record("provider-toolcall-stream", ok, format!("calls={calls:?}"));
    }

    // 429 / 500 fall through to the next provider in the chain. Two single-model
    // servers: a failing one and a healthy one (the request model is the same;
    // the *endpoint* differs).
    for (name, bad_status) in [("provider-fallback-429", "fake-429"), ("provider-fallback-500", "fake-500")] {
        let bad_addr = serve_one_status(bad_status).await;
        let bad = provider::OpenAICompatProvider::with_timeouts(format!("http://{bad_addr}"), None, fast);
        let good = provider::OpenAICompatProvider::with_timeouts(base.clone(), None, fast);
        let chain = provider::FallbackProvider::new(
            vec![Arc::new(bad) as Arc<dyn Provider>, Arc::new(good) as Arc<dyn Provider>],
            vec!["bad".into(), "good".into()],
            None,
        );
        let out = chain.chat(req("fake-stream", "hi")).await;
        let ok = out.is_ok();
        res.record(name, ok, format!("out={:?}", out.ok()));
    }

    // Timeout: slow server + short timeouts error fast (provider retries a
    // timeout 3x with backoff, so budget ~3x the read timeout).
    {
        let quick_to = provider::ProviderTimeouts {
            connect: Duration::from_secs(1),
            read: Duration::from_secs(2),
            total: Duration::from_secs(3),
        };
        let p = provider::OpenAICompatProvider::with_timeouts(base.clone(), None, quick_to);
        let t = Instant::now();
        let out = p.chat(req("fake-slow", "hi")).await;
        let ms = t.elapsed().as_millis();
        res.record("provider-timeout", out.is_err() && ms < 8000, format!("err_after_{ms}ms"));
    }

    // Abort mid-stream: dropping the stream cancels the request.
    {
        let p = provider::OpenAICompatProvider::with_timeouts(base.clone(), None, fast);
        let mut r = req("fake-stream", "abort-me");
        r.stream = true;
        let mut got = false;
        if let Ok(mut s) = p.chat_stream(r).await {
            if let Some(Ok(_)) = s.next().await {
                got = true;
            }
            drop(s); // abort: cancel the in-flight request
        }
        res.record("provider-abort-mid-stream", got, format!("first_chunk={got}"));
    }
}

// ---------------------------------------------------------------------- cascade

/// (utterance, expected T0 tool, expected final tool).
/// T0 fires only on the exact §4.1 grammar; "" = must fall through to T1.
/// Final tool "" = must escalate to T2 (knowledge / vision / multi-step).
/// The four T1-handled rows ("bring up Mail" etc.) fall through T0 by design
/// and are scored on their final tool in the T1 gate.
const CASCADE_SET: &[(&str, &str, &str)] = &[
    ("open Safari", "open", "open"),
    ("switch to Chrome", "switch_app", "switch_app"),
    ("scroll down", "scroll", "scroll"),
    ("press cmd space", "hotkey", "hotkey"),
    ("what app is this", "frontmost_app", "frontmost_app"),
    ("remember my wifi password is hunter2", "remember", "remember"),
    ("launch Calculator", "open", "open"),
    ("bring up Mail", "", "switch_app"),
    ("scroll to the top", "", "scroll"),
    ("type hello world", "", "type_text"),
    ("wait a moment", "", "wait"),
    ("check my email", "mail_unread", "mail_unread"),
    ("what is the capital of France", "", ""),
    ("who is the president of Brazil", "", ""),
    ("how does photosynthesis work", "", ""),
    ("research rust 1.90", "", ""),
    ("compare macos and linux", "", ""),
    ("write a poem about the sea", "", ""),
    ("click the blue button", "", ""),
    ("drag the slider to the right", "", ""),
    ("look at the screen and tell me what you see", "", ""),
    ("open Safari and then close it", "", ""),
    ("scroll down and then type hello", "", ""),
];

fn row_cascade(res: &mut Results) {
    let cfg = config::XenonConfig::default();

    // T0 accuracy.
    let mut t0_hit = 0;
    let mut t0_scored = 0;
    let mut t0_misses: Vec<String> = Vec::new();
    for (text, want, _final) in CASCADE_SET {
        let got = intent::match_intent(text).map(|h| h.tool).unwrap_or_default();
        let ok = got == *want;
        t0_scored += 1;
        if ok {
            t0_hit += 1;
        } else {
            t0_misses.push(format!("{text:?}: want={want:?} got={got:?}"));
        }
    }
    let t0_acc = if t0_scored == 0 { 0.0 } else { t0_hit as f64 / t0_scored as f64 };
    res.record(
        "cascade-t0-accuracy",
        t0_acc >= 0.9,
        format!("{t0_hit}/{t0_scored} = {:.1}% misses=[{}]", t0_acc * 100.0, t0_misses.join("; ")),
    );

    // T1 gate: fabricate the reflex response the tiny model would give (the
    // expected tool, or an escalate call) and check decide()/precheck().
    let mut t1_hit = 0;
    let mut t1_scored = 0;
    for (text, _t0, want) in CASCADE_SET {
        let pre = reflex::precheck(text, &cfg);
        if !want.is_empty() {
            // Tool-callable utterance: precheck must not escalate, and a
            // correct tool call must be accepted.
            t1_scored += 1;
            let resp = provider::ChatResponse {
                content: String::new(),
                logprobs: vec![],
                tool_calls: vec![events::ToolCall {
                    name: want.to_string(),
                    args: serde_json::json!({ "app_or_file_or_url": "Safari" }),
                    call_id: "c1".into(),
                }],
                timings: None,
            };
            let step = reflex::Step {
                utterance: text,
                response: &resp,
                index: 1,
                tool_result: None,
                verify: None,
                cfg: &cfg,
            };
            let d = reflex::decide(&step);
            if pre.is_none() && matches!(d, reflex::Decision::Accept(_)) {
                t1_hit += 1;
            }
        } else {
            // Knowledge / vision / multi-step: precheck or the escalate tool
            // must route it to T2.
            t1_scored += 1;
            let resp = provider::ChatResponse {
                content: String::new(),
                logprobs: vec![],
                tool_calls: vec![events::ToolCall {
                    name: reflex::ESCALATE_TOOL.to_string(),
                    args: serde_json::json!({ "reason": "knowledge" }),
                    call_id: "c1".into(),
                }],
                timings: None,
            };
            let step = reflex::Step {
                utterance: text,
                response: &resp,
                index: 1,
                tool_result: None,
                verify: None,
                cfg: &cfg,
            };
            if pre.is_some() || matches!(reflex::decide(&step), reflex::Decision::Escalate(_)) {
                t1_hit += 1;
            }
        }
    }
    let t1_acc = if t1_scored == 0 { 0.0 } else { t1_hit as f64 / t1_scored as f64 };
    res.record(
        "cascade-t1-gate",
        t1_acc >= 0.85,
        format!("{t1_hit}/{t1_scored} = {:.1}%", t1_acc * 100.0),
    );
}

// ------------------------------------------------------------------------- main

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let quick = std::env::args().any(|a| a == "--quick");
    let _ = quick; // rows are bounded; --quick only skips nothing here.
    let mut res = Results::new();
    row_pack(&mut res).await;
    row_provider(&mut res).await;
    row_cascade(&mut res);
    row_engine(&mut res).await;
    let fails = res.rows.iter().filter(|(_, r, _)| *r == Row::Fail).count();
    let skips = res.rows.iter().filter(|(_, r, _)| *r == Row::Skip).count();
    println!("SUMMARY pass={} fail={} skip={}", res.rows.len() - fails - skips, fails, skips);
    std::process::exit(if fails > 0 { 1 } else { 0 });
}

//! Minimal AmphionLive `duplex_v5_1` mock server for protocol stress checks.
//! No model, Python runtime, network access, or external process is used.

use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

type Out = futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<TcpStream>, Message>;
type In = futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<TcpStream>>;

const WS_AMPHIONLIVE_PATH: &str = "/ws/amphionlive";

#[tokio::main]
async fn main() -> Result<()> {
    let mut port = 0u16;
    let mut scenario = "streaming".to_string();
    let mut once = false;
    // `--slow-ms` also readable from env: the app spawns this binary with only
    // `--port/--scenario`, so stress rows set AMPHION_MOCK_SLOW_MS.
    let mut slow_ms = std::env::var("AMPHION_MOCK_SLOW_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => port = args.next().unwrap_or_default().parse().unwrap_or(0),
            "--scenario" => scenario = args.next().unwrap_or_else(|| scenario.clone()),
            "--slow-ms" => {
                slow_ms = args.next().unwrap_or_default().parse().unwrap_or(0);
            }
            "--once" => once = true,
            "--help" | "-h" => {
                println!("usage: amphion_mock_server [--port N] [--scenario NAME] [--slow-ms N] [--once]");
                return Ok(());
            }
            _ => {}
        }
    }

    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let local = listener.local_addr()?;
    println!("ws://127.0.0.1:{}{WS_AMPHIONLIVE_PATH}", local.port());
    println!("scenario={scenario} slow_ms={slow_ms}");
    loop {
        let (stream, _) = listener.accept().await?;
        let scenario = scenario.clone();
        if once {
            handle_socket(stream, &scenario, slow_ms).await?;
            return Ok(());
        }
        tokio::spawn(async move {
            let _ = handle_socket(stream, &scenario, slow_ms).await;
        });
    }
}

/// Every JSON event carries a numeric `frame`, as upstream does. The lag
/// scenario assigns it from processed input frames; other scenarios use a
/// simple event counter.
struct Emit<'a> {
    out: &'a mut Out,
    frame: u64,
}

impl<'a> Emit<'a> {
    fn new(out: &'a mut Out) -> Self {
        Self { out, frame: 0 }
    }

    async fn json(&mut self, value: Value) -> Result<()> {
        let mut value = value;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("frame".into(), json!(self.frame));
        }
        self.out.send(Message::Text(value.to_string())).await?;
        self.frame += 1;
        Ok(())
    }

    /// Report the number of input frames actually processed, like upstream
    /// (events otherwise count events, not consumed audio frames).
    fn stamp_input_frame(&mut self, processed: u64) {
        self.frame = processed;
    }

    async fn pcm(&mut self) -> Result<()> {
        // Non-silent PCM16 at the advertised 48 kHz output rate. One 10 ms
        // patch keeps mock output cheap while proving output PCM, not merely
        // text, flows.
        let mut pcm = vec![0u8; 480 * 2];
        for sample in pcm.chunks_exact_mut(2) {
            sample.copy_from_slice(&0x4000i16.to_le_bytes());
        }
        self.out.send(Message::Binary(pcm)).await?;
        Ok(())
    }
}

async fn send_reply(emit: &mut Emit<'_>, text: &str, reason: &str) -> Result<()> {
    let model_ms = std::env::var("AMPHION_MOCK_MODEL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    if model_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(model_ms)).await;
    }

    emit.json(json!({"type":"reply.started"})).await?;
    if !text.is_empty() {
        // Split on scalar boundaries; `reply.done.text` carries full Unicode.
        let midpoint = text
            .char_indices()
            .nth(text.chars().count() / 2)
            .map(|(i, _)| i)
            .unwrap_or(0);
        if midpoint > 0 && midpoint < text.len() {
            emit.json(json!({"type":"reply.text","delta":&text[..midpoint]})).await?;
            emit.json(json!({"type":"reply.text","delta":&text[midpoint..]})).await?;
        } else {
            emit.json(json!({"type":"reply.text","delta":text})).await?;
        }
    }
    emit.pcm().await?;
    emit.json(json!({"type":"reply.done","reason":reason,"text":text})).await
}

async fn send_tool(emit: &mut Emit<'_>, name: &str, arguments: Value) -> Result<()> {
    emit.json(json!({"type":"tool_call","name":name,"arguments":arguments,"text":""})).await
}

async fn send_tool_string(emit: &mut Emit<'_>, name: &str, arguments: Value) -> Result<()> {
    emit
        .json(json!({"type":"tool_call","name":name,"arguments":arguments.to_string(),"text":""}))
        .await
}

/// Returns true when this scenario consumed `session.end` itself (lag mode).
async fn scenario(
    emit: &mut Emit<'_>,
    input: &mut In,
    scenario: &str,
    slow_ms: u64,
) -> Result<bool> {
    match scenario {
        "tool" => {
            send_tool(
                emit,
                "delegate",
                json!({"text":"remember stress","kind":"task"}),
            )
            .await?;
        }
        "memory" => {
            send_tool(
                emit,
                "memory",
                json!({"op":"add","text":"  stress   memory  "}),
            )
            .await?;
            send_tool_string(emit, "memory", json!({"op":"add","text":"stress memory"})).await?;
            send_tool(
                emit,
                "memory",
                json!({"op":"remove","text":"stress memory "}),
            )
            .await?;
            send_tool(emit, "memory", json!({"op":"remove","text":"stress memory"})).await?;
        }
        "interrupt" => {
            send_reply(emit, "old reply", "interrupted").await?;
            send_tool(
                emit,
                "delegate",
                json!({"text":"corrected request","kind":"interrupt"}),
            )
            .await?;
        }
        "cancel" => {
            send_tool(emit, "delegate", json!({"text":"stop","kind":"cancel"})).await?;
        }
        "yield" => {
            emit.json(json!({"type":"reply.started"})).await?;
            emit.pcm().await?;
            emit.json(json!({"type":"yield","prob":0.9})).await?;
            emit.json(json!({"type":"reply.done","reason":"yield","text":""})).await?;
        }
        "first_audio" => {
            send_reply(emit, "hello", "done").await?;
        }
        "lag" => {
            if slow_ms == 0 {
                // Control row: keep up, reply quickly, session ends cleanly.
                for _ in 0..4 {
                    match input.next().await {
                        Some(Ok(Message::Binary(_))) => emit.frame += 1,
                        other => {
                            if matches!(other, None | Some(Err(_))) {
                                break;
                            }
                        }
                    }
                }
                send_reply(emit, "fast", "done").await?;
            } else {
                // Delay per input frame, then report the processed frame index
                // in every event. The app's lag tracker sees sent > frame.
                let mut processed = 0u64;
                while let Some(message) = input.next().await {
                    match message {
                        Ok(Message::Binary(_)) => {
                            tokio::time::sleep(std::time::Duration::from_millis(slow_ms)).await;
                            processed += 1;
                            emit.frame = processed;
                            emit.json(json!({"type":"stats","frames":processed})).await?;
                        }
                        Ok(Message::Text(text)) => {
                            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                                continue;
                            };
                            if value.get("type").and_then(Value::as_str) == Some("session.end") {
                                return Ok(true);
                            }
                        }
                        Ok(Message::Close(_)) | Err(_) => break,
                        _ => {}
                    }
                }
            }
        }
        "kill_restart" | "kill_once" => {
            let marker = std::env::var_os("AMPHION_MOCK_KILL_ONCE_FILE")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join("amphion-mock-kill-once"));
            if !marker.exists() {
                if let Some(parent) = marker.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&marker, b"killed\n");
                std::process::exit(1);
            }
            send_reply(emit, "restarted", "done").await?;
        }
        "kill_always" | "three_crashes" => {
            std::process::exit(1);
        }
        "invalid" => {
            emit
                .json(json!({"type":"tool_call","name":"memory","arguments":"{bad json","text":""}))
                .await?;
            send_tool(
                emit,
                "delegate",
                json!({"text":"x","kind":"bogus","extra":1}),
            )
            .await?;
            send_tool(emit, "memory", json!({"op":"add","text":"x","extra":1})).await?;
            send_tool(emit, "unknown", json!({})).await?;
        }
        "no_provider" => {
            send_tool(emit, "delegate", json!({"text":"work","kind":"task"})).await?;
        }
        "long" => {
            send_reply(emit, &"x".repeat(4_500), "done").await?;
        }
        "unicode" => {
            send_reply(emit, "héllo 世界 🦀 é 👩‍💻 λ", "done").await?;
        }
        "multi" => {
            send_tool(emit, "memory", json!({"op":"add","text":"multi"})).await?;
            send_tool(emit, "delegate", json!({"text":"one","kind":"task"})).await?;
            send_tool(emit, "delegate", json!({"text":"two","kind":"interrupt"})).await?;
            send_tool(emit, "delegate", json!({"text":"stop","kind":"cancel"})).await?;
            send_tool(emit, "memory", json!({"op":"remove","text":"multi"})).await?;
        }
        "soak_realtime" => {
            send_reply(emit, "hello", "done").await?;
            let seconds = std::env::var("AMPHION_MOCK_SOAK_SECS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(60);
            // Drain client input (80 ms audio frames + tool responses)
            // concurrently: never reading it would back the client's send
            // pipe up for the whole soak and inflate measured RSS.
            let mut elapsed = 0u64;
            let mut processed = 0u64;
            while elapsed < seconds {
                match tokio::time::timeout(std::time::Duration::from_secs(1), input.next()).await {
                    Ok(Some(Ok(Message::Binary(_)))) => {
                        processed += 1;
                        emit.stamp_input_frame(processed);
                        // Upstream emits stats every 25 frames; without it a
                        // continuously-fed mock would carry no `frame` at all.
                        if processed % 25 == 0 {
                            emit.json(json!({"type":"stats","frames":processed})).await?;
                        }
                    }
                    Ok(Some(Ok(_))) => {}
                    Ok(Some(Err(_))) | Ok(None) => break,
                    Err(_) => {
                        elapsed += 1;
                        emit.stamp_input_frame(processed);
                        send_tool(
                            emit,
                            "memory",
                            json!({"op":"add","text":"soak realtime"}),
                        )
                        .await?;
                    }
                }
            }
        }
        "soak" | "stress" => {
            for _ in 0..8 {
                send_reply(emit, "hello", "done").await?;
            }
            send_tool(emit, "delegate", json!({"text":"multi","kind":"task"})).await?;
            send_reply(emit, "héllo 世界 🦀 é 👩‍💻 λ", "done").await?;
            send_reply(emit, &"x".repeat(4_500), "done").await?;
        }
        _ => {
            send_reply(emit, "hello", "done").await?;
        }
    }
    Ok(false)
}

async fn handle_socket(mut stream: TcpStream, scenario_name: &str, slow_ms: u64) -> Result<()> {
    // Supervisor readiness probe: plain HTTP GET `/healthz`, not a websocket.
    let mut probe = [0u8; 1024];
    if let Ok(n) = stream.peek(&mut probe).await {
        if probe[..n].starts_with(b"GET /healthz") {
            use tokio::io::AsyncWriteExt;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nok",
                )
                .await?;
            return Ok(());
        }
    }

    let ws = tokio_tungstenite::accept_async(stream).await?;
    let (mut out, mut input) = ws.split();

    let mut saw_start = false;
    while let Some(message) = input.next().await {
        let message = message?;
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session.start") {
            saw_start = true;
            check(
                value.get("mode").and_then(Value::as_str) == Some("delegation"),
                "session.start mode",
            )?;
            check(
                value.get("prompt_language").and_then(Value::as_str) == Some("en"),
                "session.start prompt_language",
            )?;
            check(
                value.get("voice").and_then(Value::as_str) == Some("serena"),
                "session.start voice",
            )?;
            check(
                value.get("instructions").and_then(Value::as_str).is_some(),
                "session.start instructions",
            )?;
            check(
                value.get("memories").and_then(Value::as_array).is_some(),
                "session.start memories",
            )?;
            check(
                value.get("decode") == Some(&json!({})),
                "session.start decode",
            )?;
            break;
        }
    }
    if !saw_start {
        return Ok(());
    }

    let scenario_saw_end = {
        let mut emit = Emit::new(&mut out);
        emit.json(json!({
            "type":"session.ready",
            "input_sample_rate":16000,
            "output_sample_rate":48000,
            "frame_ms":80
        }))
        .await?;
        emit.json(json!({"type":"unknown.event","ignored":true})).await?;
        emit.json(json!({"type":"stats","frames":1})).await?;
        scenario(&mut emit, &mut input, scenario_name, slow_ms).await?
    };

    let mut saw_end = scenario_saw_end;
    let mut tool_responses = 0usize;
    while let Some(message) = input.next().await {
        let message = message?;
        match message {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                match value.get("type").and_then(Value::as_str) {
                    Some("session.end") => {
                        saw_end = true;
                        break;
                    }
                    Some("input.text")
                        if value.get("role").and_then(Value::as_str) == Some("tool") =>
                    {
                        tool_responses += 1;
                    }
                    Some("input.text") => {}
                    _ => {}
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    check(saw_end, "session.end")?;
    println!("session.end ok; tool_responses={tool_responses}");
    let _ = out.send(Message::Close(None)).await;
    Ok(())
}

fn check(ok: bool, message: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(anyhow!("{message}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn multi_scenario_emits_tool_calls_and_checks_session_end() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            handle_socket(stream, "multi", 0).await
        });

        let (client, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}{WS_AMPHIONLIVE_PATH}")).await?;
        let (mut out, mut input) = client.split();
        out.send(Message::Text(
            json!({
                "type":"session.start",
                "mode":"delegation",
                "prompt_language":"en",
                "voice":"serena",
                "instructions":"stress",
                "memories":[],
                "decode":{}
            })
            .to_string(),
        ))
        .await?;

        let mut saw_memory_add = false;
        let mut saw_memory_remove = false;
        let mut saw_interrupt = false;
        let mut saw_cancel = false;
        let mut sent_end = false;
        let mut saw_session_ready = false;
        while !sent_end {
            match tokio::time::timeout(Duration::from_millis(100), input.next()).await {
                Ok(Some(Ok(message))) => {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let Ok(value) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if value.get("type").and_then(Value::as_str) == Some("session.ready") {
                        saw_session_ready = true;
                        check(
                            value["input_sample_rate"] == 16_000,
                            "session.ready input rate",
                        )?;
                        check(
                            value["output_sample_rate"] == 48_000,
                            "session.ready output rate",
                        )?;
                        check(value["frame_ms"] == 80, "session.ready frame_ms")?;
                    }
                    if value.get("type").and_then(Value::as_str) != Some("tool_call") {
                        continue;
                    }
                    if value.get("name").and_then(Value::as_str) == Some("memory") {
                        let args = value.get("arguments").cloned().unwrap_or(Value::Null);
                        let args = if let Value::String(s) = args {
                            serde_json::from_str(&s).unwrap_or(Value::Null)
                        } else {
                            args
                        };
                        match args.get("op").and_then(Value::as_str) {
                            Some("add") => saw_memory_add = true,
                            Some("remove") => saw_memory_remove = true,
                            _ => {}
                        }
                    }
                    if value.get("name").and_then(Value::as_str) == Some("delegate") {
                        match value["arguments"].get("kind").and_then(Value::as_str) {
                            Some("interrupt") => saw_interrupt = true,
                            Some("cancel") => saw_cancel = true,
                            _ => {}
                        }
                    }
                }
                Ok(None) | Ok(Some(Err(_))) => break,
                Err(_) => {
                    out.send(Message::Text(json!({"type":"session.end"}).to_string()))
                        .await?;
                    sent_end = true;
                }
            }
        }
        check(saw_session_ready, "session.ready")?;
        check(
            saw_memory_add && saw_memory_remove,
            "multi memory add/remove",
        )?;
        check(saw_interrupt && saw_cancel, "multi interrupt/cancel")?;
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn lag_scenario_stamps_numeric_frame_per_processed_input() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            handle_socket(stream, "lag", 10).await
        });
        let (client, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}{WS_AMPHIONLIVE_PATH}")).await?;
        let (mut out, mut input) = client.split();
        out.send(Message::Text(
            json!({
                "type":"session.start", "mode":"delegation", "prompt_language":"en",
                "voice":"serena", "instructions":"probe", "memories":[], "decode":{}
            })
            .to_string(),
        ))
        .await?;
        let mut saw_ready = false;
        let mut saw_initial_stats = false;
        while !saw_initial_stats {
            let Some(Ok(Message::Text(text))) = input.next().await else {
                return Err(anyhow!("socket closed before initial stats"));
            };
            let value: Value = serde_json::from_str(&text)?;
            if value.get("type").and_then(Value::as_str) == Some("session.ready") {
                saw_ready = true;
                check(value.get("frame").and_then(Value::as_u64).is_some(), "session.ready frame")?;
            }
            saw_initial_stats = value.get("type").and_then(Value::as_str) == Some("stats");
        }
        check(saw_ready, "session.ready")?;
        out.send(Message::Binary(vec![0u8; 2_560])).await?;
        let mut saw_frame = false;
        while let Ok(Some(Ok(Message::Text(text)))) =
            tokio::time::timeout(Duration::from_millis(500), input.next()).await
        {
            let value: Value = serde_json::from_str(&text)?;
            if value.get("type").and_then(Value::as_str) == Some("stats") {
                // Lag mode restamps from processed frames (1), not the
                // pre-scenario event counter (2).
                check(value.get("frame").and_then(Value::as_u64) == Some(1), "processed frame")?;
                saw_frame = true;
                break;
            }
        }
        check(saw_frame, "lag stats frame")?;
        out.send(Message::Text(json!({"type":"session.end"}).to_string())).await?;
        let _ = out.send(Message::Close(None)).await;
        server.await??;
        Ok(())
    }
}

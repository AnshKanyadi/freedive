//! Gemini Live API adapter over a raw websocket.
//!
//! Protocol: https://ai.google.dev/api/live

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use freefall_core::protocol::{Downlink, Uplink};
use freefall_core::tools;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const ENDPOINT: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

#[derive(Debug, Clone)]
pub struct GeminiConfig {
    pub api_key: String,
    pub model: String,
    pub system_prompt: String,
    /// "AUDIO" or "TEXT". Native audio models only accept AUDIO.
    pub modality: String,
}

pub fn setup_message(cfg: &GeminiConfig) -> Value {
    let mut setup = json!({
        "model": format!("models/{}", cfg.model.trim_start_matches("models/")),
        "generationConfig": { "responseModalities": [cfg.modality] },
        "systemInstruction": { "parts": [{ "text": cfg.system_prompt }] },
        "tools": tools::gemini_declarations(),
        // Images fill the context fast. Let the server slide the window instead of ending the session.
        "contextWindowCompression": { "slidingWindow": {} },
    });
    if cfg.modality == "AUDIO" {
        setup["outputAudioTranscription"] = json!({});
    }
    json!({ "setup": setup })
}

pub fn encode_uplink(msg: &Uplink) -> Value {
    match msg {
        Uplink::Frame(f) => json!({
            "realtimeInput": { "video": { "data": B64.encode(&f.jpeg), "mimeType": "image/jpeg" } }
        }),
        Uplink::Audio(pcm) => {
            let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
            json!({
                "realtimeInput": { "audio": { "data": B64.encode(bytes), "mimeType": "audio/pcm;rate=16000" } }
            })
        }
        Uplink::Text(t) => json!({ "realtimeInput": { "text": t } }),
        Uplink::ToolResult {
            id,
            name,
            ok,
            message,
        } => {
            let response = if *ok {
                json!({ "result": message })
            } else {
                json!({ "error": message })
            };
            json!({ "toolResponse": { "functionResponses": [{ "id": id, "name": name, "response": response }] } })
        }
    }
}

/// Turns one server message into zero or more downlink events. Speech
/// transcripts arrive in fragments, so they are collected in `said` and
/// flushed at the end of a turn or before a tool call.
pub fn decode_server(v: &Value, said: &mut String) -> Vec<Downlink> {
    let mut out = Vec::new();
    let flush = |said: &mut String, out: &mut Vec<Downlink>| {
        let t = said.trim();
        if !t.is_empty() {
            out.push(Downlink::Transcript(t.to_string()));
        }
        said.clear();
    };

    if let Some(sc) = v.get("serverContent") {
        if let Some(t) = sc
            .pointer("/outputTranscription/text")
            .and_then(Value::as_str)
        {
            said.push_str(t);
        }
        if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(Value::as_array) {
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    said.push_str(t);
                }
            }
        }
        if sc.get("interrupted").and_then(Value::as_bool) == Some(true) {
            flush(said, &mut out);
            out.push(Downlink::Interrupted);
        }
        if sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
            flush(said, &mut out);
            out.push(Downlink::TurnDone);
        }
    }

    if let Some(calls) = v
        .pointer("/toolCall/functionCalls")
        .and_then(Value::as_array)
    {
        flush(said, &mut out);
        for c in calls {
            out.push(Downlink::ToolCall {
                id: c
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                name: c
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                args: c.get("args").cloned().unwrap_or_else(|| json!({})),
            });
        }
    }

    if let Some(left) = v.pointer("/goAway/timeLeft") {
        out.push(Downlink::Error(format!(
            "server will close the session in {left}"
        )));
    }
    if let Some(e) = v.get("error") {
        out.push(Downlink::Error(e.to_string()));
    }
    out
}

fn parse(msg: Message) -> Option<Result<Value>> {
    let text = match msg {
        Message::Text(t) => t.to_string(),
        // The Live API sends JSON in binary frames.
        Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
        Message::Close(frame) => {
            let why = frame
                .map(|f| format!("{} {}", f.code, f.reason))
                .unwrap_or_default();
            return Some(Err(anyhow!("server closed the connection {why}")));
        }
        _ => return None,
    };
    Some(serde_json::from_str(&text).context("bad json from server"))
}

/// Connects, finishes setup, then pumps messages until either side closes.
pub async fn connect(
    cfg: GeminiConfig,
    mut up: mpsc::Receiver<Uplink>,
    down: mpsc::Sender<Downlink>,
) -> Result<tokio::task::JoinHandle<()>> {
    let url = format!("{ENDPOINT}?key={}", cfg.api_key);
    let (ws, _) = tokio_tungstenite::connect_async(url.as_str())
        .await
        .context("websocket connect")?;
    let (mut tx, mut rx) = ws.split();

    tx.send(Message::text(setup_message(&cfg).to_string()))
        .await?;

    let wait_setup = async {
        while let Some(msg) = rx.next().await {
            if let Some(v) = parse(msg?) {
                let v = v?;
                if v.get("setupComplete").is_some() {
                    return Ok(());
                }
                if let Some(e) = v.get("error") {
                    bail!("setup rejected: {e}");
                }
            }
        }
        bail!("connection closed during setup")
    };
    tokio::time::timeout(Duration::from_secs(15), wait_setup)
        .await
        .context("timed out waiting for setupComplete")??;
    let _ = down.send(Downlink::Ready).await;

    let writer = {
        let down = down.clone();
        tokio::spawn(async move {
            while let Some(msg) = up.recv().await {
                let body = encode_uplink(&msg).to_string();
                if let Err(e) = tx.send(Message::text(body)).await {
                    let _ = down
                        .send(Downlink::Error(format!("send failed: {e}")))
                        .await;
                    break;
                }
            }
            let _ = tx.close().await;
        })
    };

    Ok(tokio::spawn(async move {
        let mut said = String::new();
        while let Some(msg) = rx.next().await {
            let v = match msg.map_err(anyhow::Error::from).map(parse) {
                Ok(None) => continue,
                Ok(Some(Ok(v))) => v,
                Ok(Some(Err(e))) | Err(e) => {
                    let _ = down.send(Downlink::Error(e.to_string())).await;
                    break;
                }
            };
            for ev in decode_server(&v, &mut said) {
                if down.send(ev).await.is_err() {
                    return;
                }
            }
        }
        writer.abort();
        let _ = down.send(Downlink::Closed).await;
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GeminiConfig {
        GeminiConfig {
            api_key: "k".into(),
            model: "gemini-3.1-flash-live-preview".into(),
            system_prompt: "sys".into(),
            modality: "AUDIO".into(),
        }
    }

    #[test]
    fn setup_shape() {
        let s = setup_message(&cfg());
        assert_eq!(s["setup"]["model"], "models/gemini-3.1-flash-live-preview");
        assert_eq!(
            s["setup"]["generationConfig"]["responseModalities"][0],
            "AUDIO"
        );
        assert!(s["setup"]["outputAudioTranscription"].is_object());
        assert!(s["setup"]["tools"][0]["functionDeclarations"].is_array());
    }

    #[test]
    fn tool_results_map_to_result_or_error() {
        let ok = encode_uplink(&Uplink::ToolResult {
            id: "1".into(),
            name: "click".into(),
            ok: true,
            message: "done".into(),
        });
        assert_eq!(
            ok["toolResponse"]["functionResponses"][0]["response"]["result"],
            "done"
        );
        let bad = encode_uplink(&Uplink::ToolResult {
            id: "1".into(),
            name: "click".into(),
            ok: false,
            message: "nope".into(),
        });
        assert_eq!(
            bad["toolResponse"]["functionResponses"][0]["response"]["error"],
            "nope"
        );
    }

    #[test]
    fn audio_is_little_endian_pcm() {
        let v = encode_uplink(&Uplink::Audio(vec![1, -1]));
        let data = v["realtimeInput"]["audio"]["data"].as_str().unwrap();
        assert_eq!(B64.decode(data).unwrap(), vec![1, 0, 0xff, 0xff]);
    }

    #[test]
    fn decodes_transcript_then_tool_call() {
        let mut said = String::new();
        let a = decode_server(
            &json!({"serverContent": {"outputTranscription": {"text": "Opening "}}}),
            &mut said,
        );
        assert!(a.is_empty());
        let b = decode_server(
            &json!({"serverContent": {"outputTranscription": {"text": "Safari."}}}),
            &mut said,
        );
        assert!(b.is_empty());
        let c = decode_server(
            &json!({"toolCall": {"functionCalls": [{"id": "fc1", "name": "click", "args": {"x": 1, "y": 2}}]}}),
            &mut said,
        );
        assert!(matches!(&c[0], Downlink::Transcript(t) if t == "Opening Safari."));
        assert!(
            matches!(&c[1], Downlink::ToolCall { id, name, .. } if id == "fc1" && name == "click")
        );
        let d = decode_server(&json!({"serverContent": {"turnComplete": true}}), &mut said);
        assert!(matches!(d[0], Downlink::TurnDone));
    }
}

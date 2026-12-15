//! Gemini Live API adapter over a raw websocket.
//!
//! Protocol: https://ai.google.dev/api/live

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use freedive_core::encode::Encoded;
use freedive_core::protocol::{Downlink, Uplink};
use freedive_core::tools;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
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
    // Shows what the model understood, so a request cut short is visible.
    setup["inputAudioTranscription"] = json!({});
    json!({ "setup": setup })
}

fn inline_jpeg(f: &Encoded) -> Value {
    json!({
        "inlineData": {
            "mimeType": "image/jpeg",
            "data": B64.encode(&f.jpeg),
            "displayName": format!("screen-{}.jpg", f.seq),
        }
    })
}

/// Frames sent as `realtimeInput` are taken in concurrently with everything
/// else, so a request or tool result right behind one is answered before the
/// model has seen it. Instead the latest frame is held and attached to the
/// next message, which the model then reads together with the image.
///
/// Speech is the exception: a spoken request has no message to carry a frame,
/// but it lasts seconds, so a frame sent as video when the speech starts has
/// been taken in by the time the model answers.
#[derive(Default)]
pub struct UplinkEncoder {
    frame: Option<Arc<Encoded>>,
    /// Sequence of the last frame sent as video, so each goes out once.
    video_seq: Option<u64>,
}

impl UplinkEncoder {
    /// Returns the messages to send, often none.
    pub fn encode(&mut self, msg: &Uplink) -> Vec<Value> {
        vec![match msg {
            Uplink::Frame(f) => {
                self.frame = Some(f.clone());
                return vec![];
            }
            Uplink::Audio(pcm) => {
                let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                let audio = json!({
                    "realtimeInput": { "audio": { "data": B64.encode(bytes), "mimeType": "audio/pcm;rate=16000" } }
                });
                match &self.frame {
                    Some(f) if self.video_seq != Some(f.seq) => {
                        self.video_seq = Some(f.seq);
                        let video = json!({ "realtimeInput": { "video": {
                            "data": B64.encode(&f.jpeg), "mimeType": "image/jpeg"
                        }}});
                        return vec![video, audio];
                    }
                    _ => audio,
                }
            }
            Uplink::AudioEnd => json!({ "realtimeInput": { "audioStreamEnd": true } }),
            Uplink::Text(t) => match self.frame.take() {
                Some(f) => json!({
                    "clientContent": {
                        "turns": [{ "role": "user", "parts": [inline_jpeg(&f), { "text": t }] }],
                        "turnComplete": true,
                    }
                }),
                None => json!({ "realtimeInput": { "text": t } }),
            },
            Uplink::ToolResult {
                id,
                name,
                ok,
                message,
            } => {
                let mut response = if *ok {
                    json!({ "result": message })
                } else {
                    json!({ "error": message })
                };
                let mut fr = json!({ "id": id, "name": name });
                if let Some(f) = self.frame.take() {
                    // The response points at the image by its display name.
                    response["screenshot"] = json!({ "$ref": format!("screen-{}.jpg", f.seq) });
                    fr["parts"] = json!([inline_jpeg(&f)]);
                }
                fr["response"] = response;
                json!({ "toolResponse": { "functionResponses": [fr] } })
            }
        }]
    }
}

/// Speech transcripts arrive in fragments, so they are collected here and
/// flushed whole.
#[derive(Debug, Default)]
pub struct Transcripts {
    /// The model's own speech or text.
    said: String,
    /// The user's speech as the model heard it.
    heard: String,
}

/// Turns one server message into zero or more downlink events. What the model
/// said is flushed at the end of a turn or before a tool call. What it heard
/// is flushed as soon as the model starts answering.
pub fn decode_server(v: &Value, t: &mut Transcripts) -> Vec<Downlink> {
    let mut out = Vec::new();
    let flush = |said: &mut String, out: &mut Vec<Downlink>| {
        let t = said.trim();
        if !t.is_empty() {
            out.push(Downlink::Transcript(t.to_string()));
        }
        said.clear();
    };
    let flush_heard = |heard: &mut String, out: &mut Vec<Downlink>| {
        let t = heard.trim();
        if !t.is_empty() {
            out.push(Downlink::Heard(t.to_string()));
        }
        heard.clear();
    };
    let said = &mut t.said;

    if let Some(sc) = v.get("serverContent") {
        if let Some(h) = sc
            .pointer("/inputTranscription/text")
            .and_then(Value::as_str)
        {
            t.heard.push_str(h);
        }
        let answering = sc.get("outputTranscription").is_some()
            || sc.get("modelTurn").is_some()
            || sc.get("turnComplete").is_some();
        if answering {
            flush_heard(&mut t.heard, &mut out);
        }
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
                if let Some(a) = decode_audio(p) {
                    out.push(a);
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
        flush_heard(&mut t.heard, &mut out);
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

/// Model speech arrives as base64 PCM16 with the rate in the mime type.
fn decode_audio(part: &Value) -> Option<Downlink> {
    let inline = part.get("inlineData")?;
    let mime = inline.get("mimeType")?.as_str()?;
    if !mime.starts_with("audio/pcm") {
        return None;
    }
    let rate = mime
        .split(';')
        .find_map(|p| p.trim().strip_prefix("rate="))
        .and_then(|r| r.parse().ok())
        .unwrap_or(24_000);
    let bytes = B64.decode(inline.get("data")?.as_str()?).ok()?;
    let pcm = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    Some(Downlink::Audio { pcm, rate })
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
            let mut enc = UplinkEncoder::default();
            while let Some(msg) = up.recv().await {
                for body in enc.encode(&msg) {
                    if let Err(e) = tx.send(Message::text(body.to_string())).await {
                        let _ = down
                            .send(Downlink::Error(format!("send failed: {e}")))
                            .await;
                        return;
                    }
                }
            }
            let _ = tx.close().await;
        })
    };

    Ok(tokio::spawn(async move {
        let mut said = Transcripts::default();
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
    use std::time::Instant;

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

    fn frame(seq: u64) -> Uplink {
        Uplink::Frame(Arc::new(Encoded {
            seq,
            jpeg: vec![0xff, 0xd8],
            width: 2,
            height: 1,
            captured_at: Instant::now(),
            took: Duration::ZERO,
        }))
    }

    fn result(ok: bool) -> Uplink {
        Uplink::ToolResult {
            id: "1".into(),
            name: "click".into(),
            ok,
            message: if ok { "done" } else { "nope" }.into(),
        }
    }

    #[test]
    fn frames_are_held_for_the_next_message() {
        assert!(UplinkEncoder::default().encode(&frame(1)).is_empty());
    }

    #[test]
    fn tool_result_carries_the_latest_frame() {
        let mut enc = UplinkEncoder::default();
        enc.encode(&frame(1));
        enc.encode(&frame(2));
        let v = enc.encode(&result(true)).remove(0);
        let fr = &v["toolResponse"]["functionResponses"][0];
        assert_eq!(fr["response"]["result"], "done");
        assert_eq!(fr["response"]["screenshot"]["$ref"], "screen-2.jpg");
        assert_eq!(fr["parts"][0]["inlineData"]["displayName"], "screen-2.jpg");
        assert_eq!(
            fr["parts"][0]["inlineData"]["data"],
            B64.encode([0xff, 0xd8])
        );
        // Each frame is sent once.
        let again = enc.encode(&result(true)).remove(0);
        assert!(again["toolResponse"]["functionResponses"][0]
            .get("parts")
            .is_none());
    }

    #[test]
    fn request_after_a_frame_is_one_turn_with_the_image() {
        let mut enc = UplinkEncoder::default();
        enc.encode(&frame(7));
        let v = enc.encode(&Uplink::Text("open safari".into())).remove(0);
        let parts = &v["clientContent"]["turns"][0]["parts"];
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/jpeg");
        assert_eq!(parts[1]["text"], "open safari");
        assert_eq!(v["clientContent"]["turnComplete"], true);
    }

    #[test]
    fn request_without_a_frame_is_plain_text() {
        let v = UplinkEncoder::default()
            .encode(&Uplink::Text("hi".into()))
            .remove(0);
        assert_eq!(v["realtimeInput"]["text"], "hi");
    }

    #[test]
    fn speech_carries_the_frame_once_and_ends_the_stream() {
        let mut enc = UplinkEncoder::default();
        enc.encode(&frame(4));
        let first = enc.encode(&Uplink::Audio(vec![0; 4]));
        assert!(first[0]["realtimeInput"]["video"]["data"].is_string());
        assert!(first[1]["realtimeInput"]["audio"].is_object());
        assert_eq!(enc.encode(&Uplink::Audio(vec![0; 4])).len(), 1);
        let end = enc.encode(&Uplink::AudioEnd);
        assert_eq!(end[0]["realtimeInput"]["audioStreamEnd"], true);
        // The frame is still there for the tool result that follows.
        let r = enc.encode(&result(true)).remove(0);
        assert!(r["toolResponse"]["functionResponses"][0]["parts"].is_array());
    }

    #[test]
    fn what_the_model_heard_is_flushed_when_it_answers() {
        let mut t = Transcripts::default();
        let heard = |s: &str| json!({"serverContent": {"inputTranscription": {"text": s}}});
        assert!(decode_server(&heard("open safari"), &mut t).is_empty());
        assert!(decode_server(&heard(" and go to example.com"), &mut t).is_empty());
        let out = decode_server(
            &json!({"toolCall": {"functionCalls": [{"id": "a", "name": "wait", "args": {}}]}}),
            &mut t,
        );
        assert!(
            matches!(&out[0], Downlink::Heard(h) if h == "open safari and go to example.com"),
            "{out:?}"
        );
        assert!(matches!(&out[1], Downlink::ToolCall { .. }));
    }

    #[test]
    fn decodes_model_speech() {
        let mut said = Transcripts::default();
        let data = B64.encode([1u8, 0, 0xff, 0xff]);
        let out = decode_server(
            &json!({"serverContent": {"modelTurn": {"parts": [
                {"inlineData": {"mimeType": "audio/pcm;rate=24000", "data": data}}
            ]}}}),
            &mut said,
        );
        assert!(matches!(&out[0], Downlink::Audio { pcm, rate: 24000 } if pcm == &vec![1, -1]));
    }

    #[test]
    fn tool_results_map_to_result_or_error() {
        let mut enc = UplinkEncoder::default();
        let ok = enc.encode(&result(true)).remove(0);
        assert_eq!(
            ok["toolResponse"]["functionResponses"][0]["response"]["result"],
            "done"
        );
        let bad = enc.encode(&result(false)).remove(0);
        assert_eq!(
            bad["toolResponse"]["functionResponses"][0]["response"]["error"],
            "nope"
        );
    }

    #[test]
    fn audio_is_little_endian_pcm() {
        let v = UplinkEncoder::default()
            .encode(&Uplink::Audio(vec![1, -1]))
            .remove(0);
        let data = v["realtimeInput"]["audio"]["data"].as_str().unwrap();
        assert_eq!(B64.decode(data).unwrap(), vec![1, 0, 0xff, 0xff]);
    }

    #[test]
    fn decodes_transcript_then_tool_call() {
        let mut said = Transcripts::default();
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

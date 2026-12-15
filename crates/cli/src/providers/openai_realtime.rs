//! OpenAI Realtime over a websocket, driven in step mode. The server keeps
//! the conversation, so each step sends only the turns added since the last.

use super::jpeg_b64;
use freedive_core::encode::Encoded;
use freedive_core::step::{Call, Reply, StepModel, Turn};
use freedive_core::tools;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct Realtime {
    tx: SplitSink<Ws, Message>,
    rx: SplitStream<Ws>,
    /// Turns of the history already on the server.
    sent: usize,
}

impl Realtime {
    pub async fn connect(
        base_url: &str,
        model: &str,
        api_key: &str,
        system_prompt: &str,
    ) -> anyhow::Result<Self> {
        let mut req = format!("{base_url}?model={model}").into_client_request()?;
        req.headers_mut()
            .insert("authorization", format!("Bearer {api_key}").parse()?);
        let (ws, _) = tokio_tungstenite::connect_async(req).await?;
        let (mut tx, rx) = ws.split();
        tx.send(Message::text(session_update(system_prompt).to_string()))
            .await?;
        Ok(Self { tx, rx, sent: 0 })
    }

    async fn send(&mut self, v: Value) -> Result<(), String> {
        self.tx
            .send(Message::text(v.to_string()))
            .await
            .map_err(|e| format!("realtime send failed: {e}"))
    }
}

impl StepModel for Realtime {
    async fn step(&mut self, history: &[Turn]) -> Result<Reply, String> {
        let new: Vec<Value> = history[self.sent.min(history.len())..]
            .iter()
            .flat_map(turn_items)
            .collect();
        self.sent = history.len();
        for item in new {
            self.send(item).await?;
        }
        self.send(json!({ "type": "response.create" })).await?;

        let wait = async {
            while let Some(msg) = self.rx.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Binary(b)) => String::from_utf8_lossy(&b).into_owned(),
                    Ok(Message::Close(f)) => {
                        return Err(format!(
                            "realtime closed: {}",
                            f.map(|f| f.reason.to_string()).unwrap_or_default()
                        ))
                    }
                    Ok(_) => continue,
                    Err(e) => return Err(format!("realtime read failed: {e}")),
                };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                match v.get("type").and_then(Value::as_str) {
                    Some("response.done") => return parse_done(&v),
                    Some("error") => {
                        return Err(v
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .unwrap_or("realtime error")
                            .to_string())
                    }
                    _ => {}
                }
            }
            Err("realtime connection ended".into())
        };
        tokio::time::timeout(Duration::from_secs(90), wait)
            .await
            .map_err(|_| "realtime response timed out".to_string())?
    }
}

pub fn session_update(system_prompt: &str) -> Value {
    let tools: Vec<Value> = tools::json_schema_tools()
        .into_iter()
        .map(|t| {
            json!({ "type": "function", "name": t["name"], "description": t["description"], "parameters": t["parameters"] })
        })
        .collect();
    json!({
        "type": "session.update",
        "session": {
            "type": "realtime",
            "instructions": system_prompt,
            "tools": tools,
            "tool_choice": "auto",
            "output_modalities": ["text"],
        }
    })
}

fn image(f: &Encoded) -> Value {
    json!({ "type": "input_image", "image_url": format!("data:image/jpeg;base64,{}", jpeg_b64(f)) })
}

fn create(item: Value) -> Value {
    json!({ "type": "conversation.item.create", "item": item })
}

/// Client events for one turn. The model's own turns are already on the server.
pub fn turn_items(turn: &Turn) -> Vec<Value> {
    match turn {
        Turn::User { text, image: img } => {
            let mut content = vec![json!({ "type": "input_text", "text": text })];
            if let Some(f) = img {
                content.push(image(f));
            }
            vec![create(
                json!({ "type": "message", "role": "user", "content": content }),
            )]
        }
        Turn::Assistant { .. } => vec![],
        Turn::Results {
            results,
            image: img,
        } => {
            let mut out: Vec<Value> = results
                .iter()
                .map(|r| {
                    let status = if r.ok { "ok" } else { "error" };
                    create(json!({
                        "type": "function_call_output",
                        "call_id": r.id,
                        "output": format!("{status}: {}", r.message),
                    }))
                })
                .collect();
            if let Some(f) = img {
                out.push(create(
                    json!({ "type": "message", "role": "user", "content": [
                        { "type": "input_text", "text": "Screenshot after the last action." },
                        image(f),
                    ]}),
                ));
            }
            out
        }
    }
}

pub fn parse_done(v: &Value) -> Result<Reply, String> {
    let resp = &v["response"];
    if resp.get("status").and_then(Value::as_str) == Some("failed") {
        let why = resp
            .pointer("/status_details/error/message")
            .and_then(Value::as_str)
            .unwrap_or("response failed");
        return Err(why.to_string());
    }
    let mut reply = Reply::default();
    for item in resp
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => reply.calls.push(Call {
                id: item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                args: item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .and_then(|a| serde_json::from_str(a).ok())
                    .unwrap_or_else(|| json!({})),
            }),
            Some("message") => {
                for c in item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let t = c
                        .get("text")
                        .or_else(|| c.get("transcript"))
                        .and_then(Value::as_str);
                    if let Some(t) = t {
                        reply.text.push_str(t);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::testutil::history;

    #[test]
    fn session_is_text_with_flat_function_tools() {
        let s = session_update("sys");
        assert_eq!(s["session"]["type"], "realtime");
        assert_eq!(s["session"]["output_modalities"][0], "text");
        assert_eq!(s["session"]["tools"][0]["type"], "function");
        assert_eq!(s["session"]["tools"][0]["name"], "click");
        assert_eq!(s["session"]["tools"][0]["parameters"]["type"], "object");
    }

    #[test]
    fn turns_become_items() {
        let h = history();
        let user = turn_items(&h[0]);
        assert_eq!(user[0]["item"]["content"][0]["type"], "input_text");
        assert_eq!(user[0]["item"]["content"][1]["type"], "input_image");
        assert!(turn_items(&h[1]).is_empty());
        let res = turn_items(&h[2]);
        assert_eq!(res[0]["item"]["type"], "function_call_output");
        assert_eq!(res[0]["item"]["call_id"], "c1");
        assert_eq!(res[0]["item"]["output"], "error: nope");
        assert_eq!(res[1]["item"]["role"], "user");
    }

    #[test]
    fn parses_response_done() {
        let v = json!({"type": "response.done", "response": {"status": "completed", "output": [
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Opening it."}]},
            {"type": "function_call", "call_id": "call_9", "name": "press_keys", "arguments": "{\"keys\":\"cmd+space\"}"}
        ]}});
        let r = parse_done(&v).unwrap();
        assert_eq!(r.text, "Opening it.");
        assert_eq!(r.calls[0].id, "call_9");
        assert_eq!(r.calls[0].args["keys"], "cmd+space");
    }

    #[test]
    fn failed_responses_are_errors() {
        let v = json!({"type": "response.done", "response": {"status": "failed",
            "status_details": {"error": {"message": "rate limit"}}}});
        assert_eq!(parse_done(&v).unwrap_err(), "rate limit");
    }
}

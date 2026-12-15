//! Anthropic Messages API in step mode.

use super::{jpeg_b64, post_json, KEEP_IMAGES};
use freedive_core::encode::Encoded;
use freedive_core::step::{recent_images, Call, Reply, StepModel, Turn};
use freedive_core::tools;
use serde_json::{json, Value};

pub struct AnthropicMessages {
    pub client: reqwest::Client,
    pub url: String,
    pub model: String,
    pub api_key: String,
    pub system_prompt: String,
}

impl AnthropicMessages {
    pub fn new(base_url: &str, model: &str, api_key: String, system_prompt: String) -> Self {
        Self {
            client: super::http_client(),
            url: format!("{base_url}/messages"),
            model: model.to_string(),
            api_key,
            system_prompt,
        }
    }
}

impl StepModel for AnthropicMessages {
    async fn step(&mut self, history: &[Turn]) -> Result<Reply, String> {
        let body = render(&self.model, &self.system_prompt, history);
        let headers = [
            ("x-api-key", self.api_key.as_str()),
            ("anthropic-version", "2023-06-01"),
        ];
        let v = post_json(&self.client, &self.url, &headers, &body).await?;
        parse(&v)
    }
}

fn image(f: &Encoded) -> Value {
    json!({ "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": jpeg_b64(f) } })
}

pub fn render(model: &str, system_prompt: &str, history: &[Turn]) -> Value {
    let keep = recent_images(history, KEEP_IMAGES);
    let mut messages: Vec<Value> = Vec::new();
    for (turn, keep) in history.iter().zip(keep) {
        let (role, content) = match turn {
            Turn::User { text, image: img } => {
                let mut c = Vec::new();
                if let (true, Some(f)) = (keep, img) {
                    c.push(image(f));
                }
                c.push(json!({ "type": "text", "text": text }));
                ("user", c)
            }
            Turn::Assistant { text, calls, raw } => match raw {
                Some(Value::Array(blocks)) => ("assistant", blocks.clone()),
                _ => {
                    let mut c = Vec::new();
                    // Empty text blocks are rejected.
                    if !text.is_empty() {
                        c.push(json!({ "type": "text", "text": text }));
                    }
                    for call in calls {
                        c.push(json!({ "type": "tool_use", "id": call.id, "name": call.name, "input": call.args }));
                    }
                    ("assistant", c)
                }
            },
            Turn::Results {
                results,
                image: img,
            } => {
                let last = results.len().saturating_sub(1);
                let c = results
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        let mut content = vec![json!({ "type": "text", "text": r.message })];
                        if let (true, true, Some(f)) = (keep, i == last, img) {
                            content.push(image(f));
                        }
                        json!({
                            "type": "tool_result",
                            "tool_use_id": r.id,
                            "content": content,
                            "is_error": !r.ok,
                        })
                    })
                    .collect();
                ("user", c)
            }
        };
        // Roles must alternate, so consecutive turns of one role are merged.
        match messages.last_mut() {
            Some(prev) if prev["role"] == role => {
                if let Some(arr) = prev["content"].as_array_mut() {
                    arr.extend(content);
                }
            }
            _ => messages.push(json!({ "role": role, "content": content })),
        }
    }
    let tools: Vec<Value> = tools::json_schema_tools()
        .into_iter()
        .map(|t| json!({ "name": t["name"], "description": t["description"], "input_schema": t["parameters"] }))
        .collect();
    json!({
        "model": model,
        "max_tokens": 1024,
        "system": system_prompt,
        "tools": tools,
        "messages": messages,
    })
}

pub fn parse(v: &Value) -> Result<Reply, String> {
    let Some(blocks) = v.get("content").and_then(Value::as_array) else {
        return Err(format!(
            "model returned no content: {}",
            v.to_string().chars().take(200).collect::<String>()
        ));
    };
    let mut reply = Reply {
        raw: Some(Value::Array(blocks.clone())),
        ..Default::default()
    };
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => reply
                .text
                .push_str(b.get("text").and_then(Value::as_str).unwrap_or_default()),
            Some("tool_use") => reply.calls.push(Call {
                id: b
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                name: b
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                args: b.get("input").cloned().unwrap_or_else(|| json!({})),
            }),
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
    fn renders_messages() {
        let v = render("m", "sys", &history());
        assert_eq!(v["system"], "sys");
        assert_eq!(v["tools"][0]["input_schema"]["type"], "object");
        let m = &v["messages"];
        assert_eq!(m[0]["content"][0]["type"], "image");
        assert_eq!(m[0]["content"][0]["source"]["media_type"], "image/jpeg");
        assert_eq!(m[1]["role"], "assistant");
        assert_eq!(m[1]["content"][1]["type"], "tool_use");
        let r = &m[2]["content"][0];
        assert_eq!(r["type"], "tool_result");
        assert_eq!(r["tool_use_id"], "c1");
        assert_eq!(r["is_error"], true);
        assert_eq!(r["content"][1]["type"], "image");
    }

    #[test]
    fn merges_consecutive_user_turns() {
        let mut h = history();
        h.push(Turn::User {
            text: "now this".into(),
            image: None,
        });
        let v = render("m", "s", &h);
        assert_eq!(v["messages"].as_array().unwrap().len(), 3);
        assert_eq!(v["messages"][2]["content"][1]["text"], "now this");
    }

    #[test]
    fn parses_blocks() {
        let v = json!({"content": [
            {"type": "text", "text": "Clicking."},
            {"type": "tool_use", "id": "t1", "name": "click", "input": {"x": 5, "y": 6}}
        ], "stop_reason": "tool_use"});
        let r = parse(&v).unwrap();
        assert_eq!(r.text, "Clicking.");
        assert_eq!(r.calls[0].id, "t1");
        assert_eq!(r.calls[0].args["x"], 5);
    }
}

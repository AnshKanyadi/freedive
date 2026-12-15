//! OpenAI Chat Completions in step mode. Also speaks to anything that copies
//! the API: Ollama, vLLM, LM Studio, OpenRouter.

use super::{jpeg_b64, post_json, KEEP_IMAGES};
use freedive_core::encode::Encoded;
use freedive_core::step::{recent_images, Call, Reply, StepModel, Turn};
use freedive_core::tools;
use serde_json::{json, Value};

pub struct OpenAiChat {
    pub client: reqwest::Client,
    pub url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub system_prompt: String,
}

impl OpenAiChat {
    pub fn new(
        base_url: &str,
        model: &str,
        api_key: Option<String>,
        system_prompt: String,
    ) -> Self {
        Self {
            client: super::http_client(),
            url: format!("{base_url}/chat/completions"),
            model: model.to_string(),
            api_key,
            system_prompt,
        }
    }
}

impl StepModel for OpenAiChat {
    async fn step(&mut self, history: &[Turn]) -> Result<Reply, String> {
        let body = render(&self.model, &self.system_prompt, history);
        let auth = self.api_key.as_ref().map(|k| format!("Bearer {k}"));
        let headers: Vec<(&str, &str)> = auth
            .as_deref()
            .map(|a| ("authorization", a))
            .into_iter()
            .collect();
        let v = post_json(&self.client, &self.url, &headers, &body).await?;
        parse(&v)
    }
}

fn image(f: &Encoded) -> Value {
    json!({ "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{}", jpeg_b64(f)) } })
}

pub fn render(model: &str, system_prompt: &str, history: &[Turn]) -> Value {
    let keep = recent_images(history, KEEP_IMAGES);
    let mut messages = vec![json!({ "role": "system", "content": system_prompt })];
    for (turn, keep) in history.iter().zip(keep) {
        match turn {
            Turn::User { text, image: img } => {
                let mut content = vec![json!({ "type": "text", "text": text })];
                if let (true, Some(f)) = (keep, img) {
                    content.push(image(f));
                }
                messages.push(json!({ "role": "user", "content": content }));
            }
            Turn::Assistant { text, calls, .. } => {
                let mut m = json!({ "role": "assistant", "content": text });
                if !calls.is_empty() {
                    m["tool_calls"] = calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": { "name": c.name, "arguments": c.args.to_string() },
                            })
                        })
                        .collect();
                }
                messages.push(m);
            }
            Turn::Results {
                results,
                image: img,
            } => {
                for r in results {
                    let status = if r.ok { "ok" } else { "error" };
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": r.id,
                        "content": format!("{status}: {}", r.message),
                    }));
                }
                // Tool messages only hold text, so the screenshot follows as a user message.
                if let (true, Some(f)) = (keep, img) {
                    messages.push(json!({ "role": "user", "content": [
                        { "type": "text", "text": "Screenshot after the last action." },
                        image(f),
                    ]}));
                }
            }
        }
    }
    let tools: Vec<Value> = tools::json_schema_tools()
        .into_iter()
        .map(|t| json!({ "type": "function", "function": t }))
        .collect();
    json!({ "model": model, "messages": messages, "tools": tools })
}

pub fn parse(v: &Value) -> Result<Reply, String> {
    let Some(msg) = v.pointer("/choices/0/message") else {
        return Err(format!(
            "model returned no message: {}",
            v.to_string().chars().take(200).collect::<String>()
        ));
    };
    let mut reply = Reply {
        text: msg
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        ..Default::default()
    };
    for c in msg
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let f = &c["function"];
        // Arguments come as a JSON string, but some local servers send an object.
        let args = match &f["arguments"] {
            Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
            Value::Object(_) => f["arguments"].clone(),
            _ => json!({}),
        };
        reply.calls.push(Call {
            id: c
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            name: f
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            args,
        });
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
        let m = &v["messages"];
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[1]["content"][1]["type"], "image_url");
        assert!(m[1]["content"][1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,"));
        assert_eq!(m[2]["tool_calls"][0]["id"], "c1");
        assert_eq!(
            m[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"x":10,"y":20}"#
        );
        assert_eq!(m[3]["role"], "tool");
        assert_eq!(m[3]["tool_call_id"], "c1");
        assert_eq!(m[3]["content"], "error: nope");
        assert_eq!(m[4]["role"], "user");
        assert_eq!(v["tools"][0]["type"], "function");
        assert_eq!(v["tools"][0]["function"]["name"], "click");
    }

    #[test]
    fn parses_string_and_object_arguments() {
        let v = json!({"choices": [{"message": {"content": null, "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "click", "arguments": "{\"x\":1,\"y\":2}"}},
            {"id": "b", "type": "function", "function": {"name": "wait", "arguments": {"ms": 100}}}
        ]}}]});
        let r = parse(&v).unwrap();
        assert_eq!(r.text, "");
        assert_eq!(r.calls[0].args["y"], 2);
        assert_eq!(r.calls[1].args["ms"], 100);
    }
}

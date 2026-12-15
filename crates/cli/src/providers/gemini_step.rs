//! Gemini `generateContent` in step mode.

use super::{jpeg_b64, post_json, KEEP_IMAGES};
use freedive_core::encode::Encoded;
use freedive_core::step::{image_name, recent_images, Call, Reply, StepModel, Turn};
use freedive_core::tools;
use serde_json::{json, Value};

pub struct GeminiStep {
    pub client: reqwest::Client,
    pub url: String,
    pub api_key: String,
    pub system_prompt: String,
}

impl GeminiStep {
    pub fn new(base_url: &str, model: &str, api_key: String, system_prompt: String) -> Self {
        Self {
            client: super::http_client(),
            url: format!("{base_url}/models/{model}:generateContent"),
            api_key,
            system_prompt,
        }
    }
}

impl StepModel for GeminiStep {
    async fn step(&mut self, history: &[Turn]) -> Result<Reply, String> {
        let body = render(&self.system_prompt, history);
        let headers = [("x-goog-api-key", self.api_key.as_str())];
        let v = post_json(&self.client, &self.url, &headers, &body).await?;
        parse(&v)
    }
}

fn inline(f: &Encoded) -> Value {
    json!({ "inlineData": {
        "mimeType": "image/jpeg",
        "data": jpeg_b64(f),
        "displayName": image_name(f),
    }})
}

pub fn render(system_prompt: &str, history: &[Turn]) -> Value {
    let keep = recent_images(history, KEEP_IMAGES);
    let contents: Vec<Value> = history
        .iter()
        .zip(keep)
        .map(|(turn, keep)| match turn {
            Turn::User { text, image } => {
                let mut parts = Vec::new();
                if let (true, Some(f)) = (keep, image) {
                    parts.push(inline(f));
                }
                parts.push(json!({ "text": text }));
                json!({ "role": "user", "parts": parts })
            }
            Turn::Assistant { text, calls, raw } => match raw {
                // Gemini 3 needs its thought signatures back exactly as sent.
                Some(raw) => raw.clone(),
                None => {
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({ "text": text }));
                    }
                    for c in calls {
                        parts.push(json!({ "functionCall": { "id": c.id, "name": c.name, "args": c.args } }));
                    }
                    json!({ "role": "model", "parts": parts })
                }
            },
            Turn::Results { results, image } => {
                let last = results.len().saturating_sub(1);
                let parts: Vec<Value> = results
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        let mut response = if r.ok {
                            json!({ "result": r.message })
                        } else {
                            json!({ "error": r.message })
                        };
                        let mut fr = json!({ "id": r.id, "name": r.name });
                        // The screenshot after the last action rides on its result.
                        if let (true, true, Some(f)) = (keep, i == last, image) {
                            response["screenshot"] = json!({ "$ref": image_name(f) });
                            fr["parts"] = json!([inline(f)]);
                        }
                        fr["response"] = response;
                        json!({ "functionResponse": fr })
                    })
                    .collect();
                json!({ "role": "user", "parts": parts })
            }
        })
        .collect();
    json!({
        "systemInstruction": { "parts": [{ "text": system_prompt }] },
        "contents": contents,
        "tools": tools::gemini_declarations(),
        // Each step is on the critical path, and long thinking costs seconds.
        "generationConfig": { "thinkingConfig": { "thinkingLevel": "low" } },
    })
}

pub fn parse(v: &Value) -> Result<Reply, String> {
    let Some(content) = v.pointer("/candidates/0/content") else {
        let why = v
            .pointer("/promptFeedback/blockReason")
            .or_else(|| v.pointer("/candidates/0/finishReason"))
            .and_then(Value::as_str)
            .unwrap_or("no reason given");
        return Err(format!("model returned nothing ({why})"));
    };
    let mut reply = Reply {
        raw: Some(content.clone()),
        ..Default::default()
    };
    for p in content
        .get("parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if p.get("thought").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(t) = p.get("text").and_then(Value::as_str) {
            reply.text.push_str(t);
        }
        if let Some(fc) = p.get("functionCall") {
            reply.calls.push(Call {
                id: fc
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                name: fc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                args: fc.get("args").cloned().unwrap_or_else(|| json!({})),
            });
        }
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::testutil::history;

    #[test]
    fn renders_images_and_results() {
        let v = render("sys", &history());
        assert_eq!(v["systemInstruction"]["parts"][0]["text"], "sys");
        let c = &v["contents"];
        assert_eq!(c[0]["parts"][0]["inlineData"]["mimeType"], "image/jpeg");
        assert_eq!(c[0]["parts"][1]["text"], "open safari");
        assert_eq!(c[1]["role"], "model");
        assert_eq!(c[1]["parts"][1]["functionCall"]["id"], "c1");
        let fr = &c[2]["parts"][0]["functionResponse"];
        assert_eq!(fr["response"]["error"], "nope");
        assert_eq!(fr["response"]["screenshot"]["$ref"], "screen-2.jpg");
        assert_eq!(fr["parts"][0]["inlineData"]["displayName"], "screen-2.jpg");
    }

    #[test]
    fn echoes_raw_model_content() {
        let mut h = history();
        let raw = json!({"role": "model", "parts": [{"functionCall": {"name": "click"}, "thoughtSignature": "sig"}]});
        if let Turn::Assistant { raw: r, .. } = &mut h[1] {
            *r = Some(raw.clone());
        }
        assert_eq!(render("s", &h)["contents"][1], raw);
    }

    #[test]
    fn parses_text_and_calls_and_skips_thoughts() {
        // Shape recorded from gemini-3-flash-preview.
        let v = json!({"candidates": [{"content": {"role": "model", "parts": [
            {"text": "thinking...", "thought": true},
            {"text": "On it."},
            {"functionCall": {"name": "click", "args": {"x": 1, "y": 2}, "id": "call_1"}, "thoughtSignature": "abc"}
        ]}}]});
        let r = parse(&v).unwrap();
        assert_eq!(r.text, "On it.");
        assert_eq!(r.calls[0].id, "call_1");
        assert_eq!(r.calls[0].args["y"], 2);
        assert!(r.raw.unwrap()["parts"][2]["thoughtSignature"].is_string());
    }

    #[test]
    fn empty_answers_say_why() {
        let v = json!({"promptFeedback": {"blockReason": "SAFETY"}});
        assert!(parse(&v).unwrap_err().contains("SAFETY"));
    }
}

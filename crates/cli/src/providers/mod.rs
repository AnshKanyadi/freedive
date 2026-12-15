//! Model selection (`provider:model`) and the step mode HTTP providers.

pub mod anthropic;
pub mod gemini_step;
pub mod openai;
pub mod openai_realtime;
pub mod stt;

use anyhow::{bail, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use freedive_core::encode::Encoded;
use serde_json::Value;
use std::time::Duration;

/// Screenshots sent with each step. Older ones only cost tokens.
pub const KEEP_IMAGES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    GeminiLive,
    Gemini,
    OpenAi,
    OpenAiRealtime,
    Anthropic,
    Mock,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelSpec {
    pub kind: Kind,
    pub model: String,
    pub base_url: String,
    /// Environment variable holding the key. None for local servers.
    pub key_env: Option<&'static str>,
}

/// Parses `provider:model`. A bare provider gets its default model where one exists.
pub fn parse_spec(spec: &str, base_url: Option<&str>) -> Result<ModelSpec> {
    let (provider, model) = match spec.split_once(':') {
        Some((p, m)) => (p, Some(m.to_string()).filter(|m| !m.is_empty())),
        None => (spec, None),
    };
    let need = |what: &str| -> Result<String> {
        match &model {
            Some(m) => Ok(m.clone()),
            None => bail!("give a model, like `{provider}:{what}`"),
        }
    };
    let openai_like = |base: &str, key_env: Option<&'static str>, model: String| ModelSpec {
        kind: Kind::OpenAi,
        model,
        base_url: base_url.unwrap_or(base).trim_end_matches('/').to_string(),
        key_env,
    };
    let spec = match provider {
        "gemini-live" => ModelSpec {
            kind: Kind::GeminiLive,
            model: model.unwrap_or_else(|| "gemini-3.1-flash-live-preview".into()),
            base_url: String::new(),
            key_env: Some("GEMINI_API_KEY"),
        },
        "gemini" => ModelSpec {
            kind: Kind::Gemini,
            model: model.unwrap_or_else(|| "gemini-3-flash-preview".into()),
            base_url: base_url
                .unwrap_or("https://generativelanguage.googleapis.com/v1beta")
                .trim_end_matches('/')
                .to_string(),
            key_env: Some("GEMINI_API_KEY"),
        },
        "openai" => openai_like(
            "https://api.openai.com/v1",
            Some("OPENAI_API_KEY"),
            need("gpt-model")?,
        ),
        "openrouter" => openai_like(
            "https://openrouter.ai/api/v1",
            Some("OPENROUTER_API_KEY"),
            need("vendor/model")?,
        ),
        "ollama" => openai_like("http://localhost:11434/v1", None, need("qwen2.5vl")?),
        "lmstudio" => openai_like("http://localhost:1234/v1", None, need("model")?),
        "vllm" => openai_like("http://localhost:8000/v1", None, need("model")?),
        "openai-compatible" => {
            let Some(b) = base_url else {
                bail!("openai-compatible needs --base-url");
            };
            openai_like(b, None, need("model")?)
        }
        "openai-realtime" => ModelSpec {
            kind: Kind::OpenAiRealtime,
            model: need("realtime-model")?,
            base_url: base_url
                .unwrap_or("wss://api.openai.com/v1/realtime")
                .to_string(),
            key_env: Some("OPENAI_API_KEY"),
        },
        "anthropic" => ModelSpec {
            kind: Kind::Anthropic,
            model: need("claude-model")?,
            base_url: base_url
                .unwrap_or("https://api.anthropic.com/v1")
                .trim_end_matches('/')
                .to_string(),
            key_env: Some("ANTHROPIC_API_KEY"),
        },
        "mock" => ModelSpec {
            kind: Kind::Mock,
            model: String::new(),
            base_url: String::new(),
            key_env: None,
        },
        other => bail!(
            "unknown provider `{other}`. Use gemini-live, gemini, openai, openai-realtime, anthropic, \
             openrouter, ollama, lmstudio, vllm, openai-compatible or mock"
        ),
    };
    Ok(spec)
}

impl ModelSpec {
    /// The API key, if this provider uses one. Local servers work without.
    pub fn api_key(&self) -> Result<Option<String>> {
        let Some(var) = self.key_env else {
            return Ok(None);
        };
        match std::env::var(var) {
            Ok(k) if !k.is_empty() => Ok(Some(k)),
            _ if self.base_url.starts_with("http://localhost") => Ok(None),
            _ => bail!("set {var}"),
        }
    }
}

pub fn jpeg_b64(f: &Encoded) -> String {
    B64.encode(&f.jpeg)
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(90))
        .build()
        .expect("static client config")
}

/// POSTs JSON and returns the JSON reply. Retries overload and rate limit
/// answers a few times, since they are common and brief.
pub async fn post_json(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> Result<Value, String> {
    let mut wait = Duration::from_secs(1);
    for attempt in 1..=3 {
        let mut req = client.post(url).json(body);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = match req.send().await {
            Ok(r) => r,
            Err(e) if attempt < 3 => {
                let _ = e;
                tokio::time::sleep(wait).await;
                wait *= 2;
                continue;
            }
            // Without the URL, which can carry a key in a query string.
            Err(e) => return Err(format!("request failed: {}", e.without_url())),
        };
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        if status.is_success() {
            return serde_json::from_str(&text).map_err(|e| format!("bad json from model: {e}"));
        }
        let retry = matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504);
        if retry && attempt < 3 {
            tokio::time::sleep(wait).await;
            wait *= 2;
            continue;
        }
        return Err(format!(
            "model API answered {status}: {}",
            error_message(&text)
        ));
    }
    unreachable!("the last attempt always returns")
}

/// The human readable part of an API error body.
fn error_message(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let msg = v
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| body.to_string());
    msg.chars().take(300).collect()
}

#[cfg(test)]
pub mod testutil {
    use freedive_core::encode::Encoded;
    use freedive_core::step::{Call, CallResult, Turn};
    use serde_json::json;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    pub fn shot(seq: u64) -> Option<Arc<Encoded>> {
        Some(Arc::new(Encoded {
            seq,
            jpeg: vec![0xff, 0xd8],
            width: 2,
            height: 1,
            captured_at: Instant::now(),
            took: Duration::ZERO,
        }))
    }

    /// Request, one click, its result.
    pub fn history() -> Vec<Turn> {
        vec![
            Turn::User {
                text: "open safari".into(),
                image: shot(1),
            },
            Turn::Assistant {
                text: "Clicking.".into(),
                calls: vec![Call {
                    id: "c1".into(),
                    name: "click".into(),
                    args: json!({"x": 10, "y": 20}),
                }],
                raw: None,
            },
            Turn::Results {
                results: vec![CallResult {
                    id: "c1".into(),
                    name: "click".into(),
                    ok: false,
                    message: "nope".into(),
                }],
                image: shot(2),
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_parse() {
        let s = parse_spec("gemini", None).unwrap();
        assert_eq!(
            (s.kind, s.model.as_str()),
            (Kind::Gemini, "gemini-3-flash-preview")
        );
        let s = parse_spec("ollama:qwen2.5vl:7b", None).unwrap();
        assert_eq!(s.kind, Kind::OpenAi);
        assert_eq!(s.model, "qwen2.5vl:7b");
        assert_eq!(s.base_url, "http://localhost:11434/v1");
        assert_eq!(s.key_env, None);
        let s = parse_spec("openai:gpt-x", Some("http://box:9000/v1/")).unwrap();
        assert_eq!(s.base_url, "http://box:9000/v1");
        assert!(parse_spec("anthropic", None).is_err());
        assert!(parse_spec("openai-compatible:m", None).is_err());
        assert!(parse_spec("skynet:1", None).is_err());
        assert_eq!(parse_spec("mock", None).unwrap().kind, Kind::Mock);
    }

    #[test]
    fn error_bodies_are_trimmed_to_the_message() {
        assert_eq!(
            error_message(r#"{"error":{"message":"quota exceeded","code":429}}"#),
            "quota exceeded"
        );
        assert_eq!(error_message("plain"), "plain");
    }
}

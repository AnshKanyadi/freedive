//! Speech to text, so models that only take text and images can be talked to.

use super::{error_message, http_client, post_json};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use freedive_core::audio::MIC_RATE;
use freedive_core::step::Transcribe;
use serde_json::{json, Value};
use std::sync::Arc;

/// A 16 bit mono WAV file in memory.
pub fn wav(pcm: &[i16], rate: u32) -> Vec<u8> {
    let data_len = (pcm.len() * 2) as u32;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * 2).to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

const INSTRUCTION: &str = "Transcribe this speech exactly, in the language spoken. \
Reply with only the words, no quotes or notes. If there is no speech, reply with nothing.";

pub fn gemini_request(pcm: &[i16]) -> Value {
    json!({
        "contents": [{ "role": "user", "parts": [
            { "inlineData": { "mimeType": "audio/wav", "data": B64.encode(wav(pcm, MIC_RATE)) } },
            { "text": INSTRUCTION },
        ]}],
        "generationConfig": { "thinkingConfig": { "thinkingLevel": "low" } },
    })
}

pub fn gemini_text(v: &Value) -> String {
    v.pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| p.get("thought").and_then(Value::as_bool) != Some(true))
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<String>()
        .trim()
        .to_string()
}

/// Transcribes with a Gemini Flash model.
pub fn gemini(base_url: &str, model: &str, key: String) -> Transcribe {
    let url = format!("{base_url}/models/{model}:generateContent");
    let client = http_client();
    Arc::new(move |pcm: Vec<i16>| {
        let (url, client, key) = (url.clone(), client.clone(), key.clone());
        Box::pin(async move {
            let v = post_json(
                &client,
                &url,
                &[("x-goog-api-key", &key)],
                &gemini_request(&pcm),
            )
            .await?;
            Ok(gemini_text(&v))
        })
    })
}

/// Transcribes with OpenAI's transcription endpoint.
pub fn openai(base_url: &str, model: &str, key: String) -> Transcribe {
    let url = format!("{base_url}/audio/transcriptions");
    let model = model.to_string();
    let client = http_client();
    Arc::new(move |pcm: Vec<i16>| {
        let (url, client, key, model) = (url.clone(), client.clone(), key.clone(), model.clone());
        Box::pin(async move {
            let part = reqwest::multipart::Part::bytes(wav(&pcm, MIC_RATE))
                .file_name("speech.wav")
                .mime_str("audio/wav")
                .map_err(|e| e.to_string())?;
            let form = reqwest::multipart::Form::new()
                .text("model", model)
                .text("response_format", "json")
                .part("file", part);
            let res = client
                .post(&url)
                .bearer_auth(&key)
                .multipart(form)
                .send()
                .await
                .map_err(|e| format!("request failed: {}", e.without_url()))?;
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(format!(
                    "transcription API answered {status}: {}",
                    error_message(&text)
                ));
            }
            let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            Ok(v.get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_valid() {
        let w = wav(&[1, -1, 2], 16_000);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()), 36 + 6);
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 16_000);
        assert_eq!(&w[36..40], b"data");
        assert_eq!(w.len(), 44 + 6);
    }

    #[test]
    fn gemini_shapes() {
        let r = gemini_request(&[0; 10]);
        assert_eq!(
            r["contents"][0]["parts"][0]["inlineData"]["mimeType"],
            "audio/wav"
        );
        let v = json!({"candidates": [{"content": {"parts": [
            {"text": "hmm", "thought": true}, {"text": " open safari "}
        ]}}]});
        assert_eq!(gemini_text(&v), "open safari");
    }
}

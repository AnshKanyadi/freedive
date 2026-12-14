//! Messages between the engine and a model adapter.

use crate::encode::Encoded;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum Uplink {
    Frame(Arc<Encoded>),
    /// 16 kHz mono PCM16, little endian.
    Audio(Vec<i16>),
    Text(String),
    ToolResult {
        id: String,
        name: String,
        ok: bool,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub enum Downlink {
    Ready,
    ToolCall {
        id: String,
        name: String,
        args: Value,
    },
    /// Text from the model, either written or a transcript of its speech.
    Transcript(String),
    TurnDone,
    /// The model was interrupted by the user speaking.
    Interrupted,
    Error(String),
    Closed,
}

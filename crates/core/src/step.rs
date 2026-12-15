//! Step mode: drives request/response model APIs behind the streaming
//! Uplink/Downlink interface. A provider only turns the conversation into one
//! request and the reply back into text and tool calls.

use crate::encode::Encoded;
use crate::protocol::{Downlink, Uplink};
use serde_json::Value;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallResult {
    pub id: String,
    pub name: String,
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum Turn {
    User {
        text: String,
        image: Option<Arc<Encoded>>,
    },
    Assistant {
        text: String,
        calls: Vec<Call>,
        /// The provider's own message, for APIs that need it echoed back
        /// unchanged (Gemini thought signatures).
        raw: Option<Value>,
    },
    Results {
        results: Vec<CallResult>,
        image: Option<Arc<Encoded>>,
    },
}

impl Turn {
    pub fn image(&self) -> Option<&Arc<Encoded>> {
        match self {
            Turn::User { image, .. } | Turn::Results { image, .. } => image.as_ref(),
            Turn::Assistant { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Reply {
    pub text: String,
    pub calls: Vec<Call>,
    pub raw: Option<Value>,
}

/// One request to a model API.
pub trait StepModel: Send + 'static {
    fn step(&mut self, history: &[Turn]) -> impl Future<Output = Result<Reply, String>> + Send;
}

/// Screenshots fill the context fast and old ones only cost tokens, so only
/// the newest `keep` are sent. Returns, per turn, whether to include its image.
pub fn recent_images(history: &[Turn], keep: usize) -> Vec<bool> {
    let mut left = keep;
    let mut out = vec![false; history.len()];
    for (i, t) in history.iter().enumerate().rev() {
        if t.image().is_some() && left > 0 {
            out[i] = true;
            left -= 1;
        }
    }
    out
}

/// Name a screenshot goes by in requests, unique per frame.
pub fn image_name(f: &Encoded) -> String {
    format!("screen-{}.jpg", f.seq)
}

/// Turns 16 kHz mono speech into text, for models that cannot hear.
pub type Transcribe = Arc<
    dyn Fn(Vec<i16>) -> std::pin::Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

const NUDGE: &str = "If the request is finished, call done with a short summary. If not, \
continue with the next action.";

const SKIPPED: &str = "not run: only one action runs per step. Look at the new screenshot \
and choose the next action from what it shows.";

/// Longest request kept for transcription, one minute at 16 kHz.
const MAX_SPEECH: usize = 16_000 * 60;
/// Shorter bursts are coughs and clicks, not requests. 300 ms at 16 kHz.
const MIN_SPEECH: usize = 16_000 * 3 / 10;

pub fn spawn<M: StepModel>(
    model: M,
    up: mpsc::Receiver<Uplink>,
    down: mpsc::Sender<Downlink>,
) -> JoinHandle<()> {
    spawn_with_ears(model, None, up, down)
}

/// Like `spawn`, and with `ears` spoken requests are transcribed and then
/// handled exactly like typed ones.
pub fn spawn_with_ears<M: StepModel>(
    mut model: M,
    ears: Option<Transcribe>,
    mut up: mpsc::Receiver<Uplink>,
    down: mpsc::Sender<Downlink>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if down.send(Downlink::Ready).await.is_err() {
            return;
        }
        let mut history: Vec<Turn> = Vec::new();
        let mut frame: Option<Arc<Encoded>> = None;
        let mut waiting: Vec<Call> = Vec::new();
        let mut results: Vec<CallResult> = Vec::new();
        let mut next_id = 0u64;
        let mut speech: Vec<i16> = Vec::new();
        // Whether this request already got the reminder to call done.
        let mut nudged = false;

        while let Some(msg) = up.recv().await {
            let msg = match msg {
                Uplink::Audio(chunk) => {
                    if ears.is_some() && speech.len() < MAX_SPEECH {
                        speech.extend_from_slice(&chunk);
                    }
                    continue;
                }
                Uplink::AudioEnd => {
                    let Some(ears) = &ears else { continue };
                    let pcm = std::mem::take(&mut speech);
                    if pcm.len() < MIN_SPEECH {
                        continue;
                    }
                    match ears(pcm).await {
                        Ok(t) if !t.trim().is_empty() => {
                            let t = t.trim().to_string();
                            if down.send(Downlink::Heard(t.clone())).await.is_err() {
                                return;
                            }
                            Uplink::Text(t)
                        }
                        Ok(_) => continue,
                        Err(e) => {
                            let _ = down
                                .send(Downlink::Error(format!("transcription failed: {e}")))
                                .await;
                            continue;
                        }
                    }
                }
                other => other,
            };
            match msg {
                Uplink::Frame(f) => {
                    frame = Some(f);
                    continue;
                }
                Uplink::Audio(_) | Uplink::AudioEnd => continue,
                Uplink::Text(text) => {
                    nudged = false;
                    // A new request abandons calls the model is still waiting
                    // on, and every API rejects a call left without a result.
                    if !waiting.is_empty() {
                        for c in waiting.drain(..) {
                            if !results.iter().any(|r| r.id == c.id) {
                                results.push(CallResult {
                                    id: c.id,
                                    name: c.name,
                                    ok: false,
                                    message: "cancelled: the user sent a new request".into(),
                                });
                            }
                        }
                        history.push(Turn::Results {
                            results: std::mem::take(&mut results),
                            image: None,
                        });
                    }
                    history.push(Turn::User {
                        text,
                        image: frame.take(),
                    });
                }
                Uplink::ToolResult {
                    id,
                    name,
                    ok,
                    message,
                } => {
                    if !waiting.iter().any(|c| c.id == id) {
                        continue;
                    }
                    results.push(CallResult {
                        id,
                        name,
                        ok,
                        message,
                    });
                    if results.len() < waiting.len() {
                        continue;
                    }
                    // Answer in the order the calls were made.
                    results.sort_by_key(|r| waiting.iter().position(|c| c.id == r.id));
                    waiting.clear();
                    history.push(Turn::Results {
                        results: std::mem::take(&mut results),
                        image: frame.take(),
                    });
                }
            }

            loop {
                let reply = match model.step(&history).await {
                    Ok(r) => r,
                    Err(e) => {
                        // Drop a failed request so the user can simply retry. Tool
                        // results stay: without them the model's calls would be
                        // left unanswered, which APIs reject.
                        if matches!(history.last(), Some(Turn::User { .. })) {
                            history.pop();
                        }
                        let _ = down.send(Downlink::Error(e)).await;
                        let _ = down.send(Downlink::TurnDone).await;
                        break;
                    }
                };
                let mut calls = reply.calls;
                for c in &mut calls {
                    if c.id.is_empty() {
                        next_id += 1;
                        c.id = format!("call_{next_id}");
                    }
                }
                let text = reply.text.trim().to_string();
                if !text.is_empty() && down.send(Downlink::Transcript(text.clone())).await.is_err()
                {
                    return;
                }
                history.push(Turn::Assistant {
                    text,
                    calls: calls.clone(),
                    raw: reply.raw,
                });
                if calls.is_empty() {
                    // Step models often report success in words and stop. Ask once
                    // for the done call, so scripts and the tray learn it finished.
                    if !nudged {
                        nudged = true;
                        history.push(Turn::User {
                            text: NUDGE.into(),
                            image: frame.take(),
                        });
                        continue;
                    }
                    if down.send(Downlink::TurnDone).await.is_err() {
                        return;
                    }
                    break;
                }
                // Some models plan several actions in one reply. Run only the
                // first: the rest were chosen blind, before seeing its result.
                for c in &calls[1..] {
                    results.push(CallResult {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        ok: false,
                        message: SKIPPED.into(),
                    });
                }
                let c = &calls[0];
                let call = Downlink::ToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    args: c.args.clone(),
                };
                if down.send(call).await.is_err() {
                    return;
                }
                waiting = calls;
                break;
            }
        }
        let _ = down.send(Downlink::Closed).await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, Instant};

    fn frame(seq: u64) -> Uplink {
        Uplink::Frame(Arc::new(Encoded {
            seq,
            jpeg: vec![1],
            width: 1,
            height: 1,
            captured_at: Instant::now(),
            took: Duration::ZERO,
        }))
    }

    /// Replies from a script and records the history it was given each time.
    struct Scripted {
        replies: Vec<Result<Reply, String>>,
        seen: Arc<parking_lot::Mutex<Vec<Vec<Turn>>>>,
    }

    impl StepModel for Scripted {
        async fn step(&mut self, history: &[Turn]) -> Result<Reply, String> {
            self.seen.lock().push(history.to_vec());
            if self.replies.is_empty() {
                return Ok(Reply::default());
            }
            self.replies.remove(0)
        }
    }

    fn call(id: &str, name: &str) -> Call {
        Call {
            id: id.into(),
            name: name.into(),
            args: json!({}),
        }
    }

    fn result(id: &str) -> Uplink {
        Uplink::ToolResult {
            id: id.into(),
            name: "click".into(),
            ok: true,
            message: "done".into(),
        }
    }

    async fn next(rx: &mut mpsc::Receiver<Downlink>) -> Downlink {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn spoken_requests_are_transcribed_and_handled_like_text() {
        let (up_tx, up_rx) = mpsc::channel(64);
        let (down_tx, mut down_rx) = mpsc::channel(64);
        let ears: Transcribe = Arc::new(|pcm: Vec<i16>| {
            Box::pin(async move { Ok(format!("open safari ({} samples)", pcm.len())) })
        });
        spawn_with_ears(
            Scripted {
                replies: vec![Ok(Reply {
                    text: "On it.".into(),
                    ..Default::default()
                })],
                seen: Default::default(),
            },
            Some(ears),
            up_rx,
            down_tx,
        );
        assert!(matches!(next(&mut down_rx).await, Downlink::Ready));
        // A click is too short to be a request.
        up_tx.send(Uplink::Audio(vec![1; 320])).await.unwrap();
        up_tx.send(Uplink::AudioEnd).await.unwrap();
        for _ in 0..20 {
            up_tx.send(Uplink::Audio(vec![1; 320])).await.unwrap();
        }
        up_tx.send(Uplink::AudioEnd).await.unwrap();
        assert!(
            matches!(next(&mut down_rx).await, Downlink::Heard(t) if t == "open safari (6400 samples)")
        );
        assert!(matches!(next(&mut down_rx).await, Downlink::Transcript(t) if t == "On it."));
    }

    #[tokio::test]
    async fn request_and_results_carry_the_latest_frame() {
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let model = Scripted {
            replies: vec![
                Ok(Reply {
                    text: "clicking".into(),
                    calls: vec![call("a", "click")],
                    raw: None,
                }),
                Ok(Reply {
                    calls: vec![call("", "done")],
                    ..Default::default()
                }),
            ],
            seen: seen.clone(),
        };
        let (up_tx, up_rx) = mpsc::channel(16);
        let (down_tx, mut down_rx) = mpsc::channel(16);
        spawn(model, up_rx, down_tx);
        assert!(matches!(next(&mut down_rx).await, Downlink::Ready));

        up_tx.send(frame(1)).await.unwrap();
        up_tx.send(frame(2)).await.unwrap();
        up_tx.send(Uplink::Text("go".into())).await.unwrap();
        assert!(matches!(next(&mut down_rx).await, Downlink::Transcript(t) if t == "clicking"));
        assert!(matches!(next(&mut down_rx).await, Downlink::ToolCall { id, .. } if id == "a"));

        up_tx.send(frame(3)).await.unwrap();
        up_tx.send(result("a")).await.unwrap();
        // Missing ids get filled in so results can be matched.
        assert!(
            matches!(next(&mut down_rx).await, Downlink::ToolCall { id, name, .. } if id == "call_1" && name == "done")
        );

        let seen = seen.lock();
        assert_eq!(seen[0][0].image().unwrap().seq, 2);
        assert!(matches!(&seen[1][1], Turn::Assistant { calls, .. } if calls[0].id == "a"));
        assert_eq!(seen[1][2].image().unwrap().seq, 3);
    }

    #[tokio::test]
    async fn only_the_first_of_several_calls_runs() {
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let model = Scripted {
            replies: vec![
                Ok(Reply {
                    calls: vec![call("a", "click"), call("b", "type_text")],
                    ..Default::default()
                }),
                Ok(Reply::default()),
            ],
            seen: seen.clone(),
        };
        let (up_tx, up_rx) = mpsc::channel(16);
        let (down_tx, mut down_rx) = mpsc::channel(16);
        spawn(model, up_rx, down_tx);
        next(&mut down_rx).await;
        up_tx.send(Uplink::Text("go".into())).await.unwrap();
        assert!(matches!(next(&mut down_rx).await, Downlink::ToolCall { id, .. } if id == "a"));
        up_tx.send(result("a")).await.unwrap();
        assert!(matches!(next(&mut down_rx).await, Downlink::TurnDone));
        let history = &seen.lock()[1];
        let Turn::Results { results, .. } = &history[2] else {
            panic!("no results in {history:?}");
        };
        assert_eq!(results[0].id, "a");
        assert!(results[0].ok);
        assert_eq!(results[1].id, "b");
        assert!(!results[1].ok && results[1].message.starts_with("not run"));
    }

    #[tokio::test]
    async fn a_reply_without_actions_gets_one_reminder_to_call_done() {
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let model = Scripted {
            replies: vec![
                Ok(Reply {
                    text: "Calendar is open.".into(),
                    ..Default::default()
                }),
                Ok(Reply {
                    calls: vec![call("d", "done")],
                    ..Default::default()
                }),
            ],
            seen: seen.clone(),
        };
        let (up_tx, up_rx) = mpsc::channel(16);
        let (down_tx, mut down_rx) = mpsc::channel(16);
        spawn(model, up_rx, down_tx);
        next(&mut down_rx).await;
        up_tx
            .send(Uplink::Text("open calendar".into()))
            .await
            .unwrap();
        assert!(matches!(next(&mut down_rx).await, Downlink::Transcript(_)));
        assert!(
            matches!(next(&mut down_rx).await, Downlink::ToolCall { name, .. } if name == "done")
        );
        let history = &seen.lock()[1];
        assert!(matches!(&history[2], Turn::User { text, .. } if text == NUDGE));
    }

    #[tokio::test]
    async fn errors_are_reported_and_the_turn_dropped() {
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let model = Scripted {
            replies: vec![Err("rate limited".into()), Ok(Reply::default())],
            seen: seen.clone(),
        };
        let (up_tx, up_rx) = mpsc::channel(16);
        let (down_tx, mut down_rx) = mpsc::channel(16);
        spawn(model, up_rx, down_tx);
        next(&mut down_rx).await;
        up_tx.send(Uplink::Text("one".into())).await.unwrap();
        assert!(matches!(next(&mut down_rx).await, Downlink::Error(e) if e == "rate limited"));
        assert!(matches!(next(&mut down_rx).await, Downlink::TurnDone));
        up_tx.send(Uplink::Text("two".into())).await.unwrap();
        next(&mut down_rx).await;
        assert_eq!(seen.lock()[1].len(), 1);
    }

    #[tokio::test]
    async fn a_new_request_closes_unanswered_calls() {
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let model = Scripted {
            replies: vec![
                Ok(Reply {
                    calls: vec![call("a", "click")],
                    ..Default::default()
                }),
                Ok(Reply::default()),
            ],
            seen: seen.clone(),
        };
        let (up_tx, up_rx) = mpsc::channel(16);
        let (down_tx, mut down_rx) = mpsc::channel(16);
        spawn(model, up_rx, down_tx);
        next(&mut down_rx).await;
        up_tx.send(Uplink::Text("one".into())).await.unwrap();
        next(&mut down_rx).await;
        up_tx.send(Uplink::Text("two".into())).await.unwrap();
        assert!(matches!(next(&mut down_rx).await, Downlink::TurnDone));
        let seen = seen.lock();
        // Every API rejects a tool call without a result, so one is filled in.
        assert!(
            matches!(&seen[1][2], Turn::Results { results, .. } if results[0].id == "a" && !results[0].ok)
        );
        assert!(matches!(&seen[1][3], Turn::User { text, .. } if text == "two"));
    }

    #[test]
    fn only_recent_images_are_kept() {
        let img = || match frame(1) {
            Uplink::Frame(f) => Some(f),
            _ => None,
        };
        let h = vec![
            Turn::User {
                text: "a".into(),
                image: img(),
            },
            Turn::Assistant {
                text: String::new(),
                calls: vec![],
                raw: None,
            },
            Turn::Results {
                results: vec![],
                image: img(),
            },
            Turn::Results {
                results: vec![],
                image: None,
            },
            Turn::Results {
                results: vec![],
                image: img(),
            },
        ];
        assert_eq!(recent_images(&h, 2), vec![false, false, true, false, true]);
    }
}

//! A scripted stand-in for a real model.

use crate::protocol::{Downlink, Uplink};
use serde_json::Value;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct MockConfig {
    /// Simulated time between seeing a frame and answering.
    pub think: Duration,
    /// Tool calls to make, in order, one per frame after the first prompt.
    pub script: Vec<(String, Value)>,
}

pub fn spawn(
    cfg: MockConfig,
    mut up: mpsc::Receiver<Uplink>,
    down: mpsc::Sender<Downlink>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if down.send(Downlink::Ready).await.is_err() {
            return;
        }
        let mut prompted = false;
        let mut waiting = false;
        let mut next = 0usize;

        while let Some(msg) = up.recv().await {
            match msg {
                Uplink::Text(_) => prompted = true,
                Uplink::ToolResult { .. } => waiting = false,
                Uplink::Frame(_) if prompted && !waiting && next < cfg.script.len() => {
                    tokio::time::sleep(cfg.think).await;
                    let (name, args) = cfg.script[next].clone();
                    let call = Downlink::ToolCall {
                        id: format!("call_{next}"),
                        name,
                        args,
                    };
                    next += 1;
                    waiting = true;
                    if down.send(call).await.is_err() {
                        return;
                    }
                }
                _ => {}
            }
        }
        let _ = down.send(Downlink::Closed).await;
    })
}

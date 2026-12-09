//! A model endpoint on loopback that plays scripts: OpenAI Responses (Recur's own harness,
//! Codex) and Anthropic Messages (Claude Code).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

/// One part of a model's answer.
#[derive(Clone)]
pub enum Say {
    Think(&'static str),
    Text(String),
    Call(&'static str, Value),
    /// Holds the stream until the test adds a permit.
    Hold(Arc<Semaphore>),
    /// This many text deltas, this far apart.
    Flood(usize, Duration),
}

pub fn text(s: &str) -> Say {
    Say::Text(s.to_owned())
}

pub fn gate() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(0))
}

struct Script {
    marker: String,
    rounds: VecDeque<Vec<Say>>,
}

#[derive(Default)]
struct Inner {
    scripts: Mutex<Vec<Script>>,
    seen: Mutex<Vec<(String, Value)>>,
}

#[derive(Clone)]
pub struct Model {
    pub url: String,
    inner: Arc<Inner>,
}

impl Model {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let model = Self {
            url: format!("http://{}", listener.local_addr().expect("addr")),
            inner: Arc::default(),
        };
        let inner = Arc::clone(&model.inner);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(serve(Arc::clone(&inner), sock));
            }
        });
        model
    }

    /// Plays `rounds`, one per request, for the conversation whose text has `marker` in it.
    pub fn script(&self, marker: &str, rounds: Vec<Vec<Say>>) {
        self.inner.scripts.lock().push(Script {
            marker: marker.to_owned(),
            rounds: rounds.into(),
        });
    }

    /// Bodies of the turn requests so far, those with `marker` in them.
    pub fn requests(&self, marker: &str) -> Vec<Value> {
        let seen = self.inner.seen.lock();
        seen.iter()
            .filter(|(_, b)| has_tools(b) && b.to_string().contains(marker))
            .map(|(_, b)| b.clone())
            .collect()
    }
}

fn has_tools(body: &Value) -> bool {
    body["tools"].as_array().is_some_and(|t| !t.is_empty())
}

/// What the user wrote, without tool results.
fn user_text(body: &Value) -> String {
    let items = [&body["input"], &body["messages"]];
    let items = items.into_iter().filter_map(Value::as_array).flatten();
    items
        .filter(|i| i["role"] == "user")
        .flat_map(|i| match &i["content"] {
            Value::Array(parts) => parts.clone(),
            one => vec![json!({"text": one})],
        })
        .map(|p| p["text"].as_str().unwrap_or_default().to_owned() + "\n")
        .collect()
}

impl Inner {
    /// The next round of the script whose marker comes last in the conversation.
    fn round(&self, body: &Value) -> Vec<Say> {
        let said = user_text(body);
        let mut scripts = self.scripts.lock();
        let script = scripts
            .iter_mut()
            .filter(|s| !s.rounds.is_empty())
            .filter_map(|s| said.rfind(&s.marker).map(|at| (at, s)))
            .max_by_key(|(at, _)| *at);
        if !has_tools(body) {
            return vec![text("Mock title")];
        }
        script
            .and_then(|(_, s)| s.rounds.pop_front())
            .unwrap_or_else(|| vec![text("Nothing scripted.")])
    }
}

async fn serve(inner: Arc<Inner>, mut sock: TcpStream) {
    let Some((path, body)) = read(&mut sock).await else {
        return;
    };
    let body: Value = serde_json::from_str(&body).unwrap_or_default();
    inner.seen.lock().push((path.clone(), body.clone()));
    let anthropic = path.starts_with("/v1/messages");
    if !(path.contains("/responses") || anthropic) || path.contains("count_tokens") {
        let json = r#"{"data":[],"models":[],"input_tokens":1}"#;
        let _ = sock
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json}",
                    json.len()
                )
                .as_bytes(),
            )
            .await;
        return;
    }
    let round = inner.round(&body);
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let mut out = Out {
        sock,
        anthropic,
        block: 0,
        open: String::new(),
        text: String::new(),
    };
    let _ = async {
        out.sock.write_all(head.as_bytes()).await?;
        out.play(round).await
    }
    .await;
    let _ = out.sock.shutdown().await;
}

async fn read(sock: &mut TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::new();
    let mut chunk = vec![0; 1 << 16];
    loop {
        let n = sock.read(&mut chunk).await.ok().filter(|n| *n > 0)?;
        buf.extend_from_slice(&chunk[..n]);
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
        let len: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        if head.contains("transfer-encoding: chunked") {
            panic!("a chunked request body");
        }
        if buf.len() >= end + 4 + len {
            let path = head.lines().next()?.split(' ').nth(1)?.to_owned();
            let body = String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).into_owned();
            return Some((path, body));
        }
    }
}

struct Out {
    sock: TcpStream,
    anthropic: bool,
    block: usize,
    /// The kind of the open block.
    open: String,
    text: String,
}

impl Out {
    async fn event(&mut self, v: Value) -> std::io::Result<()> {
        let name = v["type"].as_str().unwrap_or_default();
        let frame = format!("event: {name}\ndata: {v}\n\n");
        self.sock.write_all(frame.as_bytes()).await
    }

    async fn play(&mut self, round: Vec<Say>) -> std::io::Result<()> {
        let calls = round.iter().any(|s| matches!(s, Say::Call(..)));
        let usage = json!({"input_tokens": 10, "output_tokens": 5, "total_tokens": 15,
            "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0});
        if self.anthropic {
            self.event(
                json!({"type": "message_start", "message": {"id": "msg_mock",
                "type": "message", "role": "assistant", "model": "mock", "content": [],
                "stop_reason": null, "usage": usage}}),
            )
            .await?;
        } else {
            self.event(json!({"type": "response.created", "response": {"id": "resp_mock"}}))
                .await?;
        }
        for say in round {
            match say {
                Say::Hold(gate) => {
                    if let Ok(p) = gate.acquire().await {
                        p.forget();
                    }
                }
                Say::Think(t) => self.delta("thinking", t).await?,
                Say::Text(t) => self.delta("text", &t).await?,
                Say::Flood(n, every) => {
                    for i in 0..n {
                        self.delta("text", &format!("word{i} ")).await?;
                        tokio::time::sleep(every).await;
                    }
                }
                Say::Call(name, args) => self.call(name, args).await?,
            }
        }
        self.close().await?;
        if self.anthropic {
            let why = if calls { "tool_use" } else { "end_turn" };
            self.event(
                json!({"type": "message_delta", "delta": {"stop_reason": why,
                "stop_sequence": null}, "usage": {"output_tokens": 5}}),
            )
            .await?;
            self.event(json!({"type": "message_stop"})).await
        } else {
            self.event(
                json!({"type": "response.completed", "response": {"id": "resp_mock",
                "status": "completed", "output": [], "usage": {"input_tokens": 10,
                "output_tokens": 5, "total_tokens": 15}}}),
            )
            .await
        }
    }

    fn id(&self) -> String {
        format!("item_{}", self.block)
    }

    async fn delta(&mut self, kind: &str, t: &str) -> std::io::Result<()> {
        if self.open != kind {
            self.close().await?;
            kind.clone_into(&mut self.open);
            let (id, index) = (self.id(), self.block);
            let start = match (self.anthropic, kind) {
                (true, "text") => json!({"type": "content_block_start", "index": index,
                    "content_block": {"type": "text", "text": ""}}),
                (true, _) => json!({"type": "content_block_start", "index": index,
                    "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
                (false, "text") => json!({"type": "response.output_item.added",
                    "output_index": index,
                    "item": {"type": "message", "role": "assistant", "id": id, "content": []}}),
                (false, _) => json!({"type": "response.output_item.added",
                    "output_index": index,
                    "item": {"type": "reasoning", "id": id, "summary": []}}),
            };
            self.event(start).await?;
        }
        self.text.push_str(t);
        let (id, index) = (self.id(), self.block);
        self.event(match (self.anthropic, kind) {
            (true, "text") => json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "text_delta", "text": t}}),
            (true, _) => json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "thinking_delta", "thinking": t}}),
            (false, "text") => json!({"type": "response.output_text.delta",
                "item_id": id, "output_index": index, "content_index": 0, "delta": t}),
            (false, _) => json!({"type": "response.reasoning_summary_text.delta",
                "item_id": id, "output_index": index, "summary_index": 0, "delta": t}),
        })
        .await
    }

    async fn close(&mut self) -> std::io::Result<()> {
        let (id, index) = (self.id(), self.block);
        let said = std::mem::take(&mut self.text);
        let kind = std::mem::take(&mut self.open);
        if kind.is_empty() {
            return Ok(());
        }
        self.block += 1;
        if self.anthropic {
            if kind == "thinking" {
                self.event(json!({"type": "content_block_delta", "index": index,
                    "delta": {"type": "signature_delta", "signature": "c2ln"}}))
                    .await?;
            }
            return self
                .event(json!({"type": "content_block_stop", "index": index}))
                .await;
        }
        let item = if kind == "text" {
            json!({"type": "message", "role": "assistant", "id": id,
                "content": [{"type": "output_text", "text": said, "annotations": []}]})
        } else {
            json!({"type": "reasoning", "id": id,
                "summary": [{"type": "summary_text", "text": said}]})
        };
        self.event(
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        )
        .await
    }

    async fn call(&mut self, name: &str, args: Value) -> std::io::Result<()> {
        self.close().await?;
        let index = self.block;
        self.block += 1;
        let id = format!("call_{}", uuid());
        if self.anthropic {
            self.event(json!({"type": "content_block_start", "index": index,
                "content_block": {"type": "tool_use", "id": format!("toolu_{id}"),
                "name": name, "input": {}}}))
                .await?;
            self.event(json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "input_json_delta", "partial_json": args.to_string()}}))
                .await?;
            return self
                .event(json!({"type": "content_block_stop", "index": index}))
                .await;
        }
        let mut item = json!({"type": "function_call", "id": id, "call_id": id,
            "name": name, "arguments": args.to_string()});
        // Codex groups an MCP server's tools under a namespace.
        if let Some((ns, tool)) = name.split_once('/') {
            item["namespace"] = ns.into();
            item["name"] = tool.into();
        }
        self.event(
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        )
        .await
    }
}

/// Unique across requests, as providers' call ids are.
fn uuid() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

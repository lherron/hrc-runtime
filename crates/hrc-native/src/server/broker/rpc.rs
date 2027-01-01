//! NDJSON JSON-RPC used by both ASP preparation and the external broker.
//! Notification reads run even with no request in flight. A broker client
//! surfaces `invocation.event` notifications once per (invocation, seq), in
//! arrival order (spaces-harness-broker-client InvocationEventHub), and answers
//! the broker's own `invocation.permission.request` calls.
use anyhow::{Context, Result, anyhow, bail};
use cardo_local_tokio::LocalStream as UnixStream;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{Notify, mpsc, oneshot},
};

type Reply = oneshot::Sender<std::result::Result<Value, String>>;
struct Call {
    method: String,
    params: Value,
    reply: Reply,
}
/// Answers a broker-to-client request (method, params) -> result.
pub type Inbound = Arc<dyn Fn(&str, &Value) -> Result<Value> + Send + Sync>;

/// The peer answered with a JSON-RPC error: a known outcome, unlike a
/// timeout or a closed connection. Displays as the error object.
#[derive(Debug)]
pub struct ErrorReply(pub Value);
impl std::fmt::Display for ErrorReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for ErrorReply {}

#[derive(Clone)]
pub struct JsonRpc {
    calls: mpsc::Sender<Call>,
    timeout: Duration,
    closer: Arc<Notify>,
    received: Arc<AtomicI64>,
    superseded: Arc<AtomicBool>,
}

struct Peer {
    events: Option<mpsc::UnboundedSender<Value>>,
    inbound: Option<Inbound>,
    /// Top-level `client` stamped on every request frame (aspc request log).
    client: Option<String>,
}

impl JsonRpc {
    pub async fn connect(path: &Path, timeout: Duration) -> Result<Self> {
        Self::open(
            path,
            timeout,
            Peer {
                events: None,
                inbound: None,
                client: None,
            },
        )
        .await
    }
    /// A plain connection that names itself on every request frame.
    pub async fn connect_as(path: &Path, timeout: Duration, client: String) -> Result<Self> {
        Self::open(
            path,
            timeout,
            Peer {
                events: None,
                inbound: None,
                client: Some(client),
            },
        )
        .await
    }
    /// A broker connection whose invocation events arrive on the receiver. The
    /// receiver ends when the transport closes.
    pub async fn connect_broker(
        path: &Path,
        timeout: Duration,
        inbound: Inbound,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Value>)> {
        let (events, receiver) = mpsc::unbounded_channel();
        let client = Self::open(
            path,
            timeout,
            Peer {
                events: Some(events),
                inbound: Some(inbound),
                client: None,
            },
        )
        .await?;
        Ok((client, receiver))
    }
    async fn open(path: &Path, timeout: Duration, peer: Peer) -> Result<Self> {
        let stream = tokio::time::timeout(Duration::from_secs(3), UnixStream::connect(path))
            .await
            .context("RPC connect timeout")?
            .with_context(|| format!("RPC service unavailable at {}", path.display()))?;
        let (calls, incoming) = mpsc::channel(64);
        let closer = Arc::new(Notify::new());
        let closed = closer.clone();
        let received = Arc::new(AtomicI64::new(0));
        let seen = received.clone();
        tokio::spawn(async move {
            if let Err(error) = drive(stream, incoming, peer, closed, seen).await {
                super::stderr_json(
                    "warn",
                    "rpc",
                    "rpc.closed",
                    json!({"message":error.to_string()}),
                );
            }
        });
        Ok(Self {
            calls,
            timeout,
            closer,
            received,
            superseded: Arc::new(AtomicBool::new(false)),
        })
    }
    /// Close the transport for every clone (client.close()); pending calls fail.
    pub fn close(&self) {
        self.closer.notify_one();
    }

    /// The newest broker event seq this connection has delivered, or that a
    /// replay over it covered. Frames arrive in order, so once a reply names a
    /// newer seq, that event was not sent here.
    pub fn received(&self) -> i64 {
        self.received.load(Ordering::SeqCst)
    }
    pub fn replayed(&self, through: i64) {
        self.received.fetch_max(through, Ordering::SeqCst);
    }

    /// HRC is replacing this connection. The broker closes it when the new one
    /// attaches, before HRC binds the new one; that close is not a broker death.
    pub fn supersede(&self, by_a_new_connection: bool) {
        self.superseded.store(by_a_new_connection, Ordering::SeqCst);
    }
    pub fn superseded(&self) -> bool {
        self.superseded.load(Ordering::SeqCst)
    }

    pub fn is_closed(&self) -> bool {
        self.calls.is_closed()
    }
    pub fn same(&self, other: &Self) -> bool {
        self.calls.same_channel(&other.calls)
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_within(method, params, self.timeout).await
    }
    pub async fn request_within(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let (reply, receive) = oneshot::channel();
        let pending = async {
            self.calls
                .send(Call {
                    method: method.into(),
                    params,
                    reply,
                })
                .await
                .map_err(|_| anyhow!("RPC connection closed"))?;
            receive
                .await
                .context("RPC connection closed before reply")?
                .map_err(|message| match serde_json::from_str::<Value>(&message) {
                    Ok(error) if error.is_object() => anyhow::Error::new(ErrorReply(error)),
                    _ => anyhow!(message),
                })
        };
        tokio::time::timeout(timeout, pending)
            .await
            .with_context(|| format!("RPC request timeout: {method}"))?
    }
}

async fn drive(
    stream: UnixStream,
    mut calls: mpsc::Receiver<Call>,
    peer: Peer,
    closer: Arc<Notify>,
    received: Arc<AtomicI64>,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut next_id = 1_u64;
    let mut pending = HashMap::<u64, Reply>::new();
    let mut surfaced = HashMap::<String, i64>::new();
    // close() half-closes (socket.end()): no new calls, but frames the peer
    // already sent, such as invocation.disposed after a dispose reply, are still
    // read until it closes or the drain bound passes.
    let drain = tokio::time::sleep(Duration::from_secs(86_400 * 365));
    tokio::pin!(drain);
    let mut closing = false;
    loop {
        tokio::select! {
            _ = closer.notified(), if !closing => {
                closing = true;
                calls.close();
                let _ = write.shutdown().await;
                drain.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(5));
            }
            _ = &mut drain => return Ok(()),
            call = calls.recv(), if !closing => {
                let Some(call) = call else { return Ok(()); };
                let id = next_id;
                next_id += 1;
                let mut frame = json!({"jsonrpc":"2.0","id":id,"method":call.method,"params":call.params});
                if let Some(client) = &peer.client {
                    frame["client"] = json!(client);
                }
                let mut raw = serde_json::to_vec(&frame)?;
                raw.push(b'\n');
                // Install the waiter before writing so a fast reply has an owner.
                pending.insert(id, call.reply);
                write.write_all(&raw).await.context("write RPC request")?;
            }
            line = lines.next_line() => {
                let Some(line) = line.context("read RPC response")? else {
                    if closing { return Ok(()); }
                    bail!("RPC peer closed");
                };
                let frame: Value = serde_json::from_str(&line).context("malformed RPC JSON")?;
                if let Some(method) = frame["method"].as_str() {
                    if frame.get("id").is_some_and(|id| !id.is_null()) {
                        let result = match &peer.inbound {
                            Some(handler) => handler(method, &frame["params"]),
                            None => Err(anyhow!("Unsupported broker-to-client request: {method}")),
                        };
                        let response = match result {
                            Ok(result) => json!({"jsonrpc":"2.0","id":frame["id"],"result":result}),
                            Err(error) => json!({"jsonrpc":"2.0","id":frame["id"],"error":{"code":-32603,"message":error.to_string()}}),
                        };
                        let mut raw = serde_json::to_vec(&response)?;
                        raw.push(b'\n');
                        if !closing {
                            write.write_all(&raw).await.context("write RPC response")?;
                        }
                    } else if method == "invocation.event"
                        && let Some(events) = &peer.events
                    {
                        let event = frame["params"].clone();
                        let invocation = event["invocationId"].as_str().unwrap_or("").to_owned();
                        let seq = event["seq"].as_i64().unwrap_or(0);
                        if surfaced.get(&invocation).is_some_and(|last| seq <= *last) {
                            continue;
                        }
                        surfaced.insert(invocation, seq);
                        received.fetch_max(seq, Ordering::SeqCst);
                        let _ = events.send(event);
                    }
                    continue;
                }
                if let Some(id) = frame["id"].as_u64()
                    && let Some(reply) = pending.remove(&id) {
                    let result = if let Some(error) = frame.get("error") {
                        Err(error.to_string())
                    } else if let Some(result) = frame.get("result") {
                        Ok(result.clone())
                    } else {
                        Err("RPC response has neither result nor error".into())
                    };
                    let _ = reply.send(result);
                }
            }
        }
    }
}

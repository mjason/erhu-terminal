use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use super::{
    journal::{Cursor, Journal},
    thread_id,
};

pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;
const OBSERVER_MESSAGE_LIMIT: usize = 128 * 1024 * 1024;
type Pending = HashMap<u64, Response>;

fn observer_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(OBSERVER_MESSAGE_LIMIT))
        .max_frame_size(Some(OBSERVER_MESSAGE_LIMIT))
}

#[derive(Debug)]
pub(super) struct ResponseTooLarge;

impl std::fmt::Display for ResponseTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Codex response exceeds the Erhu stream limit; request a smaller page")
    }
}

impl std::error::Error for ResponseTooLarge {}

struct Response {
    send: oneshot::Sender<Value>,
    resume: bool,
}

#[derive(Clone)]
pub struct Rpc {
    queue: mpsc::Sender<Outbound>,
    events: broadcast::Sender<Arc<Value>>,
    approvals: Arc<Mutex<HashMap<String, Value>>>,
    journal: Arc<Mutex<Journal>>,
    pub server_version: Option<String>,
}

struct Outbound {
    body: Value,
    reply: Option<Response>,
}

impl Rpc {
    pub async fn connect(stream: UnixStream) -> Result<Self> {
        let (ws, _) = tokio_tungstenite::client_async_with_config(
            "ws://localhost/",
            stream,
            Some(observer_websocket_config()),
        )
        .await
        .context("connect to Codex App Server socket")?;
        let (queue, receive) = mpsc::channel(16);
        let (events, _) = broadcast::channel(64);
        let mut rpc = Self {
            queue,
            events,
            approvals: Arc::default(),
            journal: Arc::new(Mutex::new(Journal::new()?)),
            server_version: None,
        };
        tokio::spawn(run(
            ws,
            receive,
            rpc.events.clone(),
            rpc.approvals.clone(),
            rpc.journal.clone(),
        ));
        let initialized = rpc.call(
            "initialize",
            json!({
                "clientInfo": {"name":"erhu", "title":"Erhu", "version":env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi":true, "requiredHumanApproval":true}
            }),
        )
        .await?;
        rpc.server_version = initialized["userAgent"].as_str().map(str::to_owned);
        rpc.send(json!({"method":"initialized"})).await?;
        Ok(rpc)
    }

    pub fn closed(&self) -> bool {
        self.queue.is_closed()
    }

    pub fn listen(&self) -> broadcast::Receiver<Arc<Value>> {
        self.events.subscribe()
    }

    pub fn replay(&self, thread: &str, after: Option<&Cursor>) -> (Cursor, Vec<Value>, bool) {
        self.journal.lock().unwrap().replay(thread, after)
    }

    pub fn approvals(&self, thread: &str) -> Vec<Value> {
        self.approvals
            .lock()
            .unwrap()
            .values()
            .filter(|event| thread_id(event) == Some(thread))
            .cloned()
            .collect()
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let (send, recv) = oneshot::channel();
        timeout(Duration::from_secs(30), async {
            self.queue
                .send(Outbound {
                    body: json!({"method":method,"params":params}),
                    reply: Some(Response {
                        send,
                        resume: method == "thread/resume",
                    }),
                })
                .await
                .map_err(|_| anyhow::anyhow!("Codex connection closed"))?;
            let reply = recv.await.context("Codex connection closed")?;
            if let Some(error) = reply.get("error") {
                if error["code"] == "response_too_large" {
                    return Err(ResponseTooLarge.into());
                }
                bail!(
                    "{}",
                    error["message"]
                        .as_str()
                        .unwrap_or("Codex request rejected")
                );
            }
            reply.get("result").cloned().context("missing Codex result")
        })
        .await
        .context("Codex request timed out")?
    }

    pub async fn resolve(&self, thread: &str, id: &Value, result: Value) -> Result<()> {
        let key = id.to_string();
        let request = {
            let mut requests = self.approvals.lock().unwrap();
            ensure!(
                requests.get(&key).and_then(thread_id) == Some(thread),
                "Codex request is no longer pending for this thread"
            );
            requests.remove(&key).unwrap()
        };
        if let Err(error) = self.send(json!({"id":id,"result":result})).await {
            if !self.closed() {
                self.approvals.lock().unwrap().insert(key, request);
            }
            return Err(error);
        }
        Ok(())
    }

    async fn send(&self, body: Value) -> Result<()> {
        timeout(
            Duration::from_secs(5),
            self.queue.send(Outbound { body, reply: None }),
        )
        .await
        .context("Codex connection is busy")?
        .map_err(|_| anyhow::anyhow!("Codex connection closed"))
    }
}

async fn run(
    mut socket: WebSocketStream<UnixStream>,
    mut queue: mpsc::Receiver<Outbound>,
    events: broadcast::Sender<Arc<Value>>,
    approvals: Arc<Mutex<HashMap<String, Value>>>,
    journal: Arc<Mutex<Journal>>,
) {
    let mut next_id = 1_u64;
    let mut pending = Pending::new();
    loop {
        let result = tokio::select! {
            outgoing = queue.recv() => {
                let Some(Outbound {mut body, reply}) = outgoing else { break };
                if let Some(reply) = reply {
                    pending.retain(|_, reply| !reply.send.is_closed());
                    body["id"] = next_id.into();
                    pending.insert(next_id, reply);
                    next_id += 1;
                }
                timeout(Duration::from_secs(5), socket.send(Message::Text(body.to_string().into()))).await
                    .map_err(anyhow::Error::from).and_then(|result| result.map_err(Into::into))
            }
            incoming = socket.next() => match incoming {
                Some(Ok(Message::Text(text))) => match receive(&text, &mut pending, &events, &approvals, &journal) {
                    Ok(Some(response)) => socket.send(Message::Text(response.to_string().into())).await.map_err(Into::into),
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                },
                Some(Ok(Message::Ping(_))) => socket.flush().await.map_err(Into::into),
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => Ok(()),
                Some(Err(tokio_tungstenite::tungstenite::Error::Protocol(
                    tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                ))) => break,
                Some(Err(error)) => Err(error.into()),
            }
        };
        if let Err(error) = result {
            eprintln!("erhu Codex App Server: {error:#}");
            break;
        }
    }
    approvals.lock().unwrap().clear();
    let _ = events.send(Arc::new(json!({"method":"erhu/serverClosed"})));
}

fn receive(
    line: &str,
    pending: &mut Pending,
    events: &broadcast::Sender<Arc<Value>>,
    approvals: &Mutex<HashMap<String, Value>>,
    journal: &Mutex<Journal>,
) -> Result<Option<Value>> {
    if line.len() > MAX_MESSAGE {
        return receive_large(line, pending, events, journal);
    }
    let message: Value = serde_json::from_str(line).context("invalid Codex JSON")?;
    let Some(method) = message["method"].as_str() else {
        if let Some(reply) = message["id"].as_u64().and_then(|id| pending.remove(&id)) {
            let _ = reply.send.send(message);
        }
        return Ok(None);
    };
    if let Some(id) = message.get("id") {
        // Some App Server requests are endpoint-local (for example attestation).
        // Return a method error for requests that this client cannot serve.
        if thread_id(&message).is_some() {
            let mut requests = approvals.lock().unwrap();
            ensure!(
                requests.len() < 64 || requests.contains_key(&id.to_string()),
                "too many pending Codex requests"
            );
            requests.insert(id.to_string(), message.clone());
        } else {
            // Thread-independent requests cannot be routed to an Erhu controller.
            return Ok(Some(json!({"id":id,"error":{
                "code":-32601, "message":format!("Erhu cannot serve {method}")
            }})));
        }
    } else if method == "serverRequest/resolved" {
        approvals
            .lock()
            .unwrap()
            .remove(&message["params"]["requestId"].to_string());
    } else if method == "thread/closed"
        && let Some(thread) = thread_id(&message)
    {
        approvals
            .lock()
            .unwrap()
            .retain(|_, request| thread_id(request) != Some(thread));
    }
    if thread_id(&message).is_some() {
        let event = journal.lock().unwrap().record(message, line.len());
        let _ = events.send(event);
    }
    Ok(None)
}

#[derive(Deserialize)]
struct Envelope {
    id: Option<Value>,
    method: Option<String>,
    params: Option<EventThread>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventThread {
    thread_id: Option<String>,
}

#[derive(Deserialize)]
struct ResumeReply {
    result: ResumeResult,
}

#[derive(Deserialize)]
struct ResumeResult {
    thread: ThreadMetadata,
}

#[derive(Deserialize)]
struct ThreadMetadata {
    id: String,
    name: Option<String>,
    cwd: Option<String>,
    status: Option<Value>,
}

fn receive_large(
    line: &str,
    pending: &mut Pending,
    events: &broadcast::Sender<Arc<Value>>,
    journal: &Mutex<Journal>,
) -> Result<Option<Value>> {
    // Deserialize only the metadata. A long rollout can have tens of MiB
    // of turns, and building the full JSON tree would stall all controllers.
    let envelope: Envelope = serde_json::from_str(line).context("invalid large Codex message")?;
    if envelope.method.is_some() {
        if let Some(id) = envelope.id {
            return Ok(Some(json!({"id":id,"error":{
                "code":-32000, "message":"Codex request exceeds the Erhu stream limit"
            }})));
        }
        if let Some(thread) = envelope.params.and_then(|params| params.thread_id) {
            let event = journal.lock().unwrap().record(
                json!({"method":"erhu/resyncRequired","params":{"threadId":thread}}),
                128,
            );
            let _ = events.send(event);
        }
        return Ok(None);
    }

    let Some(response) = envelope
        .id
        .as_ref()
        .and_then(Value::as_u64)
        .and_then(|id| pending.remove(&id))
    else {
        return Ok(None);
    };
    let result = response.resume
        .then(|| serde_json::from_str::<ResumeReply>(line).ok()).flatten()
        .map(|payload| {
            let thread = payload.result.thread;
            json!({"result":{
                "thread":{"id":thread.id,"name":thread.name,"cwd":thread.cwd,"status":thread.status,"turns":[]},
                "historyTruncated":true
            }})
        })
        .unwrap_or_else(|| json!({"error":{"code":"response_too_large"}}));
    let _ = response.send.send(result);
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_resume_preserves_handoff_metadata_and_keeps_the_queue_usable() {
        let (send, mut received) = oneshot::channel();
        let mut pending = HashMap::from([(7, Response { send, resume: true })]);
        let (events, _) = broadcast::channel(1);
        let approvals = Mutex::new(HashMap::new());
        let journal = Mutex::new(Journal::new().unwrap());
        let history = "a".repeat(MAX_MESSAGE);
        let line = json!({"id":7,"result":{"thread":{
            "id":"large-thread","cwd":"/project","status":{"type":"active"},"turns":[{"text":history}]
        }}}).to_string();
        receive(&line, &mut pending, &events, &approvals, &journal).unwrap();
        let reply = received.try_recv().unwrap();
        assert_eq!(reply["result"]["thread"]["id"], "large-thread");
        assert_eq!(reply["result"]["thread"]["turns"], json!([]));
        assert_eq!(reply["result"]["historyTruncated"], true);

        let (send, mut received) = oneshot::channel();
        pending.insert(
            8,
            Response {
                send,
                resume: false,
            },
        );
        receive(
            r#"{"id":8,"result":{"ok":true}}"#,
            &mut pending,
            &events,
            &approvals,
            &journal,
        )
        .unwrap();
        assert_eq!(received.try_recv().unwrap()["result"]["ok"], true);
    }
}

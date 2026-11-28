use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use super::{
    journal::{Cursor, Journal},
    thread_id,
};

pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;
type Pending = HashMap<u64, oneshot::Sender<Value>>;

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
    reply: Option<oneshot::Sender<Value>>,
}

impl Rpc {
    pub async fn connect(stream: UnixStream) -> Result<Self> {
        let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
        config.max_message_size = Some(MAX_MESSAGE);
        config.max_frame_size = Some(MAX_MESSAGE);
        let (ws, _) =
            tokio_tungstenite::client_async_with_config("ws://localhost/", stream, Some(config))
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
                    reply: Some(send),
                })
                .await
                .map_err(|_| anyhow::anyhow!("Codex connection closed"))?;
            let reply = recv.await.context("Codex connection closed")?;
            if let Some(error) = reply.get("error") {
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
                    pending.retain(|_, reply| !reply.is_closed());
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
    let message: Value = serde_json::from_str(line).context("invalid Codex JSON")?;
    let Some(method) = message["method"].as_str() else {
        if let Some(reply) = message["id"].as_u64().and_then(|id| pending.remove(&id)) {
            let _ = reply.send(message);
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

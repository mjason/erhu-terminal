use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{
    accept_async_with_config, client_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use super::{Connection, Control, Manager, app_socket, rpc::Rpc};
use crate::files::runtime;

pub(super) struct Native {
    connection: Connection,
    listener: UnixListener,
    _directory: tempfile::TempDir,
    leases: HashMap<String, Control>,
    subscriptions: Subscriptions,
}

impl Native {
    pub fn bind(connection: Connection, thread: Option<String>) -> Result<(Self, PathBuf)> {
        let directory = tempfile::Builder::new()
            .prefix("c-")
            .rand_bytes(6)
            .tempdir_in(runtime::directory()?)?;
        let path = directory.path().join("t.sock");
        let listener = UnixListener::bind(&path).context("bind native Codex proxy")?;
        let mut leases = HashMap::new();
        if let Some(thread) = thread {
            leases.insert(thread.clone(), connection.claim(&thread)?);
        }
        Ok((
            Self {
                connection,
                listener,
                _directory: directory,
                leases,
                subscriptions: Subscriptions::default(),
            },
            path,
        ))
    }

    pub async fn run(
        mut self,
        mut launcher: BufReader<UnixStream>,
        manager: &Manager,
    ) -> Result<()> {
        let mut first_connection = true;
        loop {
            let accept = async {
                if first_connection {
                    Ok(timeout(Duration::from_secs(20), self.listener.accept()).await??)
                } else {
                    Ok::<_, anyhow::Error>(self.listener.accept().await?)
                }
            };
            let (socket, _) = tokio::select! {
                connection = accept => connection?,
                _ = launcher.read_u8() => break,
            };
            first_connection = false;
            // The launcher owns the endpoint, including when Codex reconnects.
            match self.bridge(socket, &mut launcher, manager).await {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => eprintln!("erhu native Codex connection: {error:#}"),
            }
        }
        self.subscriptions.finish().await;
        Ok(())
    }

    async fn bridge(
        &mut self,
        local: UnixStream,
        launcher: &mut BufReader<UnixStream>,
        manager: &Manager,
    ) -> Result<bool> {
        let mut local = timeout(
            Duration::from_secs(10),
            accept_async_with_config(local, Some(native_websocket_config())),
        )
        .await??;
        let upstream = UnixStream::connect(app_socket()?).await?;
        let (mut upstream, _) = timeout(
            Duration::from_secs(10),
            client_async_with_config("ws://localhost/", upstream, Some(native_websocket_config())),
        )
        .await??;
        let mut opens = HashSet::new();

        loop {
            tokio::select! {
                _ = launcher.read_u8() => {
                    // Keep the native subscription alive until any first-turn
                    // handoff subscription has had time to find its rollout.
                    self.subscriptions.finish().await;
                    return Ok(true);
                },
                incoming = local.next() => {
                    let Some(Ok(incoming)) = incoming else { break };
                    match incoming {
                        Message::Text(text) => {
                            // Unknown RPC shapes still go to Codex. Observe only
                            // the fields needed to coordinate thread ownership.
                            let request = if text.len() <= 256 * 1024 {
                                serde_json::from_str::<RequestHeader>(&text).ok()
                            } else {
                                let text = text.clone();
                                tokio::task::spawn_blocking(move || serde_json::from_str::<RequestHeader>(&text).ok())
                                    .await.ok().flatten()
                            };
                            if let Some(request) = &request
                                && let Err(error) = self.observe_request(request, &mut opens)
                            {
                                let response = json!({"id":request.id,"error":{"code":-32000,"message":error.to_string()}});
                                local.send(Message::Text(response.to_string().into())).await?;
                                continue;
                            }
                            upstream.send(Message::Text(text)).await?;
                            if let Some(request) = request
                                && request.method == "turn/start"
                                && let Some(thread) = request.params.and_then(|params| params.thread_id)
                            {
                                self.retain(manager, &thread);
                            }
                        }
                        Message::Ping(_) => local.flush().await?,
                        Message::Close(frame) => {
                            let _ = local.flush().await;
                            let _ = upstream.send(Message::Close(frame)).await;
                            break;
                        }
                        Message::Binary(bytes) => upstream.send(Message::Binary(bytes)).await?,
                        _ => {}
                    }
                }
                incoming = upstream.next() => {
                    let Some(incoming) = incoming else { break };
                    match incoming? {
                        Message::Text(text) => {
                            // A fork can return full history. Never parse or
                            // assemble a second large history to watch its ID.
                            let observe = !opens.is_empty() && text.len() <= 256 * 1024;
                            let metadata = observe.then(|| text.clone());
                            local.send(Message::Text(text)).await?;
                            if let Some(metadata) = metadata
                                && let Ok(response) = serde_json::from_str::<ThreadResponse>(&metadata)
                                && response.method.is_none()
                                && let Some(id) = response.id
                                && opens.remove(&id)
                                && let Some(result) = response.result
                            {
                                let _ = self.acquire(&result.thread.id);
                            }
                        }
                        Message::Ping(_) => upstream.flush().await?,
                        Message::Close(frame) => {
                            let _ = upstream.flush().await;
                            let _ = local.send(Message::Close(frame)).await;
                            break;
                        }
                        Message::Binary(bytes) => local.send(Message::Binary(bytes)).await?,
                        _ => {}
                    }
                }
                Some(joined) = self.subscriptions.tasks.join_next() => {
                    if let Ok((thread, result)) = joined {
                        self.subscriptions.complete(thread, result);
                    }
                }
            }
        }
        Ok(false)
    }

    fn retain(&mut self, manager: &Manager, thread: &str) {
        self.subscriptions
            .request(manager, &self.connection, thread);
    }

    fn observe_request(
        &mut self,
        message: &RequestHeader,
        opens: &mut HashSet<Value>,
    ) -> Result<()> {
        let Some(id) = &message.id else {
            return Ok(());
        };
        match message.method.as_str() {
            "thread/start" | "thread/fork" => {
                if opens.len() < 32 {
                    opens.insert(id.clone());
                }
            }
            "thread/resume" | "turn/start" | "turn/steer" | "turn/interrupt" => {
                if let Some(thread) = message.params.as_ref().and_then(|p| p.thread_id.as_deref()) {
                    self.acquire(thread)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn acquire(&mut self, thread: &str) -> Result<()> {
        if !self.leases.contains_key(thread) {
            self.leases
                .insert(thread.to_owned(), self.connection.claim(thread)?);
        }
        Ok(())
    }
}

fn native_websocket_config() -> WebSocketConfig {
    // Leave native message size enforcement to the Codex endpoints.
    WebSocketConfig::default()
        .max_message_size(None)
        .max_frame_size(None)
}

#[derive(Default)]
struct Subscriptions {
    observers: HashMap<String, Option<Rpc>>,
    tasks: JoinSet<(String, Result<Rpc>)>,
}

impl Subscriptions {
    fn request(&mut self, manager: &Manager, connection: &Connection, thread: &str) {
        if self
            .observers
            .get(thread)
            .is_some_and(|observer| observer.as_ref().is_none_or(|rpc| !rpc.closed()))
        {
            return;
        }
        self.observers.insert(thread.to_owned(), None);
        let manager = manager.clone();
        let connection = connection.clone();
        let thread = thread.to_owned();
        self.tasks.spawn(async move {
            let result = timeout(Duration::from_secs(8), async {
                let connection = manager.observer_for(&connection).await?;
                loop {
                    match connection.resume(&thread).await {
                        Ok(_) => return Ok(connection.rpc),
                        Err(error) if error.to_string().contains("no rollout found") => {
                            sleep(Duration::from_millis(100)).await;
                        }
                        Err(error) => return Err(error),
                    }
                }
            })
            .await
            .context("timed out waiting for Codex rollout")
            .and_then(|result| result);
            (thread, result)
        });
    }

    fn complete(&mut self, thread: String, result: Result<Rpc>) {
        match result {
            Ok(rpc) => {
                self.observers.insert(thread, Some(rpc));
            }
            Err(error) => {
                self.observers.remove(&thread);
                eprintln!("erhu Codex retain {thread}: {error:#}");
            }
        }
    }

    async fn finish(&mut self) {
        let _ = timeout(Duration::from_secs(8), async {
            while let Some(joined) = self.tasks.join_next().await {
                if let Ok((thread, result)) = joined {
                    self.complete(thread, result);
                }
            }
        })
        .await;
    }
}

#[derive(Deserialize)]
struct RequestHeader {
    id: Option<Value>,
    method: String,
    params: Option<RequestThread>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestThread {
    thread_id: Option<String>,
}

#[derive(Deserialize)]
struct ThreadResponse {
    id: Option<Value>,
    method: Option<String>,
    result: Option<ThreadResult>,
}

#[derive(Deserialize)]
struct ThreadResult {
    thread: ThreadId,
}

#[derive(Deserialize)]
struct ThreadId {
    id: String,
}

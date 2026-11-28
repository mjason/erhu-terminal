use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{accept_async, client_async, tungstenite::Message};

use super::{Connection, Control, app_socket, result_thread};
use crate::files::runtime;

pub(super) struct Native {
    connection: Connection,
    listener: UnixListener,
    _directory: tempfile::TempDir,
    leases: HashMap<String, Control>,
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
            },
            path,
        ))
    }

    pub async fn run(mut self, mut launcher: BufReader<UnixStream>) -> Result<()> {
        let (local, _) = tokio::select! {
            connection = timeout(Duration::from_secs(20), self.listener.accept()) => connection??,
            _ = launcher.read_u8() => return Ok(()),
        };
        let mut local = timeout(Duration::from_secs(10), accept_async(local)).await??;
        let upstream = UnixStream::connect(app_socket()?).await?;
        let (mut upstream, _) = timeout(
            Duration::from_secs(10),
            client_async("ws://localhost/", upstream),
        )
        .await??;
        let mut opens = HashMap::new();
        let mut retained = HashSet::new();
        let mut subscriptions = JoinSet::new();

        let result = async {
            loop {
                tokio::select! {
                    _ = launcher.read_u8() => break,
                    incoming = local.next() => {
                        let Some(Ok(incoming)) = incoming else { break };
                        match incoming {
                            Message::Text(text) => {
                                let message: Value = serde_json::from_str(&text)?;
                                match self.observe_request(&message, &mut opens) {
                                    Err(error) => {
                                        let response = json!({"id":message["id"],"error":{"code":-32000,"message":error.to_string()}});
                                        local.send(Message::Text(response.to_string().into())).await?;
                                    }
                                    Ok(()) => {
                                        if message["method"] == "turn/start"
                                            && let Some(thread) = message["params"]["threadId"].as_str()
                                        {
                                            self.retain(thread, &mut retained, &mut subscriptions);
                                        }
                                        upstream.send(Message::Text(text)).await?;
                                    }
                                }
                            }
                            Message::Ping(_) => local.flush().await?,
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                    incoming = upstream.next() => {
                        let Some(incoming) = incoming else { break };
                        match incoming? {
                            Message::Text(text) => {
                                let message: Value = serde_json::from_str(&text)?;
                                if message.get("method").is_none()
                                    && let Some(already_saved) = opens.remove(&message["id"].to_string())
                                    && let Some(result) = message.get("result")
                                {
                                    let thread = result_thread(result)?.to_owned();
                                    self.acquire(&thread)?;
                                    if already_saved {
                                        self.retain(&thread, &mut retained, &mut subscriptions);
                                    }
                                }
                                local.send(Message::Text(text)).await?;
                            }
                            Message::Ping(_) => upstream.flush().await?,
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                    Some(joined) = subscriptions.join_next() => {
                        if let Ok((thread, Err(error))) = joined {
                            retained.remove(&thread);
                            eprintln!("erhu Codex retain {thread}: {error:#}");
                        }
                    }
                }
            }
            Ok(())
        }.await;
        // Empty threads have no rollout to resume. When the TUI disconnects
        // during its first turn, keep its upstream subscription until the
        // retained connection has had a chance to subscribe.
        let _ = timeout(Duration::from_secs(8), async {
            while subscriptions.join_next().await.is_some() {}
        })
        .await;
        drop(upstream);
        result
    }

    fn retain(
        &self,
        thread: &str,
        retained: &mut HashSet<String>,
        subscriptions: &mut JoinSet<(String, Result<()>)>,
    ) {
        if retained.insert(thread.to_owned()) {
            let connection = self.connection.clone();
            let thread = thread.to_owned();
            subscriptions.spawn(async move {
                let result = timeout(Duration::from_secs(8), async {
                    loop {
                        match connection.resume(&thread).await {
                            Ok(_) => return Ok(()),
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
    }

    fn observe_request(
        &mut self,
        message: &Value,
        opens: &mut HashMap<String, bool>,
    ) -> Result<()> {
        let (Some(method), Some(id)) = (message["method"].as_str(), message.get("id")) else {
            return Ok(());
        };
        if matches!(method, "thread/start" | "thread/resume" | "thread/fork") {
            if method == "thread/resume"
                && let Some(thread) = message["params"]["threadId"].as_str()
            {
                self.acquire(thread)?;
            }
            ensure!(opens.len() < 32, "too many pending Codex thread requests");
            opens.insert(id.to_string(), method != "thread/start");
        } else if matches!(method, "turn/start" | "turn/steer" | "turn/interrupt")
            && let Some(thread) = message["params"]["threadId"].as_str()
        {
            self.acquire(thread)?;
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

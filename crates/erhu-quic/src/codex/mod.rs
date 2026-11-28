mod journal;
mod local;
mod native;
mod remote;
mod rpc;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};

use crate::files::runtime;
use local::RecentThread;
use rpc::Rpc;

pub(crate) use local::ControlSocket;
pub use local::{LocalCommand, LocalReply, local_request};
pub(crate) use remote::serve;

#[derive(Clone, Default)]
pub(crate) struct Manager(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    running: Option<Running>,
    launch: Option<Launch>,
}

#[derive(Clone)]
struct Launch {
    executable: PathBuf,
    path: Option<OsString>,
}

struct Running {
    child: Child,
    connection: Connection,
}

#[derive(Clone)]
struct Connection {
    rpc: Rpc,
    controllers: Arc<StdMutex<HashSet<String>>>,
    new_threads: Arc<StdMutex<HashMap<String, Value>>>,
}

#[derive(Debug)]
struct ThreadBusy;

impl std::fmt::Display for ThreadBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this Codex thread has a controller; close that client before taking over")
    }
}

impl std::error::Error for ThreadBusy {}

struct Control {
    thread: String,
    controllers: Arc<StdMutex<HashSet<String>>>,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.controllers.lock().unwrap().remove(&self.thread);
    }
}

impl Connection {
    fn claim(&self, thread: &str) -> Result<Control> {
        let mut controllers = self.controllers.lock().unwrap();
        if !controllers.insert(thread.to_owned()) {
            return Err(ThreadBusy.into());
        }
        Ok(Control {
            thread: thread.to_owned(),
            controllers: self.controllers.clone(),
        })
    }

    async fn start_thread(&self, cwd: &Path) -> Result<Value> {
        ensure!(
            cwd.is_absolute() && cwd.is_dir(),
            "cwd must be an existing absolute directory on the host"
        );
        let cwd = cwd.to_str().context("Codex project path must be UTF-8")?;
        let result = self.rpc.call("thread/start", json!({"cwd":cwd})).await?;
        let thread = result_thread(&result)?;
        let mut new_threads = self.new_threads.lock().unwrap();
        // Codex may defer the rollout until the first turn. Keep a bounded
        // cache so an empty Erhu-created thread can still be reattached.
        if new_threads.len() < 64 {
            new_threads.insert(thread.to_owned(), result.clone());
        }
        Ok(result)
    }

    async fn resume(&self, thread: &str) -> Result<Value> {
        // Omitting excludeTurns also works for hosts with legacy rollout storage.
        let result = self
            .rpc
            .call("thread/resume", json!({"threadId":thread}))
            .await;
        let mut new_threads = self.new_threads.lock().unwrap();
        match result {
            Ok(resumed) => {
                new_threads.remove(thread);
                Ok(resumed)
            }
            Err(error) if error.to_string().contains("no rollout found") => {
                new_threads.get(thread).cloned().ok_or(error)
            }
            Err(error) => Err(error),
        }
    }
}

impl Manager {
    async fn start(&self, launch: Option<Launch>) -> Result<Connection> {
        self.ensure_started(launch, true).await
    }

    async fn start_native(&self, launch: Launch) -> Result<Connection> {
        self.ensure_started(Some(launch), false).await
    }

    async fn ensure_started(
        &self,
        launch: Option<Launch>,
        require_observer: bool,
    ) -> Result<Connection> {
        let mut state = self.0.lock().await;
        if let Some(running) = &mut state.running
            && running.child.try_wait()?.is_none()
        {
            if require_observer {
                Self::refresh_observer(running).await?;
            }
            return Ok(running.connection.clone());
        }
        state.running = None;
        let launch = launch
            .or_else(|| state.launch.clone())
            .unwrap_or_else(|| Launch {
                executable: std::env::var_os("ERHU_CODEX_BIN")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| "codex".into()),
                path: None,
            });
        let socket = app_socket()?;
        remove_socket(&socket)?;
        let endpoint = format!(
            "unix://{}",
            socket.to_str().context("Codex socket path must be UTF-8")?
        );
        let mut command = Command::new(&launch.executable);
        command
            .args(["app-server", "--listen", &endpoint])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some(path) = &launch.path {
            command.env("PATH", path);
        }
        let mut child = command
            .spawn()
            .context("start Codex App Server (install Codex CLI or set ERHU_CODEX_BIN)")?;
        let rpc = timeout(Duration::from_secs(12), async {
            loop {
                if let Some(status) = child.try_wait()? {
                    bail!("Codex App Server exited: {status}");
                }
                match UnixStream::connect(&socket).await {
                    Ok(stream) => return Rpc::connect(stream).await,
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        })
        .await
        .context("Codex App Server did not become ready")??;
        let connection = Connection {
            rpc,
            controllers: Arc::default(),
            new_threads: Arc::default(),
        };
        state.launch = Some(launch);
        state.running = Some(Running {
            child,
            connection: connection.clone(),
        });
        Ok(connection)
    }

    async fn observer_for(&self, connection: &Connection) -> Result<Connection> {
        let mut state = self.0.lock().await;
        let running = state.running.as_mut().context("Codex App Server stopped")?;
        ensure!(
            Arc::ptr_eq(&running.connection.controllers, &connection.controllers)
                && running.child.try_wait()?.is_none(),
            "Codex App Server stopped or restarted"
        );
        Self::refresh_observer(running).await?;
        Ok(running.connection.clone())
    }

    async fn refresh_observer(running: &mut Running) -> Result<()> {
        if running.connection.rpc.closed() {
            // The shared observer is only a client of the existing daemon.
            // A broken observer must never restart other users' native TUIs.
            let socket = app_socket()?;
            running.connection.rpc = timeout(Duration::from_secs(12), async {
                Rpc::connect(UnixStream::connect(socket).await?).await
            })
            .await
            .context("reconnect to the running Codex App Server")??;
        }
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        let mut state = self.0.lock().await;
        if let Some(mut running) = state.running.take() {
            running
                .child
                .kill()
                .await
                .context("stop Codex App Server")?;
        }
        remove_socket(&app_socket()?)
    }

    async fn status(&self) -> Result<LocalReply> {
        Ok(self
            .active()
            .await?
            .map_or_else(LocalReply::default, |(reply, _)| reply))
    }

    async fn inspect(&self) -> Result<LocalReply> {
        let Some((mut reply, connection)) = self.active().await? else {
            return Ok(LocalReply::default());
        };
        let result = timeout(Duration::from_secs(3), async {
            self.observer_for(&connection)
                .await?
                .rpc
                .call("thread/list", json!({"limit":20}))
                .await
        })
        .await
        .context("Codex thread list timed out")
        .and_then(|result| result);
        match result {
            Ok(data) => {
                if let Some(threads) = data["data"].as_array() {
                    reply.threads = threads
                        .iter()
                        .take(20)
                        .filter_map(|thread| {
                            Some(RecentThread {
                                id: thread["id"].as_str()?.to_owned(),
                                name: thread["name"]
                                    .as_str()
                                    .map(|name| name.chars().take(100).collect()),
                                cwd: thread["cwd"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .chars()
                                    .take(512)
                                    .collect(),
                                status: thread["status"]["type"]
                                    .as_str()
                                    .unwrap_or("unknown")
                                    .to_owned(),
                            })
                        })
                        .collect();
                } else {
                    reply.threads_error = Some("Codex returned no thread list".into());
                }
            }
            Err(error) => reply.threads_error = Some(error.to_string().chars().take(256).collect()),
        }
        Ok(reply)
    }

    async fn active(&self) -> Result<Option<(LocalReply, Connection)>> {
        let mut state = self.0.lock().await;
        if let Some(running) = &mut state.running
            && running.child.try_wait()?.is_none()
        {
            let reply = LocalReply {
                running: true,
                pid: running.child.id(),
                server_version: running.connection.rpc.server_version.clone(),
                socket: Some(app_socket()?),
                controllers: running.connection.controllers.lock().unwrap().len(),
                ..Default::default()
            };
            return Ok(Some((reply, running.connection.clone())));
        }
        Ok(None)
    }
}

fn app_socket() -> Result<PathBuf> {
    Ok(runtime::directory()?.join("c-app.sock"))
}

fn remove_socket(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn thread_id(message: &Value) -> Option<&str> {
    let params = message.get("params")?;
    params["threadId"]
        .as_str()
        .or_else(|| params["thread"]["id"].as_str())
}

fn result_thread(result: &Value) -> Result<&str> {
    result["thread"]["id"]
        .as_str()
        .context("Codex returned no thread ID")
}

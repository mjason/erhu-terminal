use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;

use super::{Launch, Manager, native::Native, remove_socket};
use crate::files::runtime;

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LocalCommand {
    Start {
        executable: PathBuf,
        path: Option<OsString>,
    },
    Stop,
    Status,
    Inspect,
    Open {
        executable: PathBuf,
        path: Option<OsString>,
        cwd: PathBuf,
        thread: Option<String>,
    },
}

#[derive(Default, Deserialize, Serialize)]
pub struct LocalReply {
    pub running: bool,
    pub pid: Option<u32>,
    pub server_version: Option<String>,
    pub socket: Option<PathBuf>,
    pub controllers: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) threads: Vec<RecentThread>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) threads_error: Option<String>,
    pub(super) error: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct RecentThread {
    pub id: String,
    pub name: Option<String>,
    pub cwd: String,
    pub status: String,
}

pub(crate) struct ControlSocket {
    pub listener: UnixListener,
    path: PathBuf,
}

fn socket_path() -> Result<PathBuf> {
    Ok(runtime::directory()?.join("c-ctl.sock"))
}

impl ControlSocket {
    pub fn bind() -> Result<Self> {
        let path = socket_path()?;
        // The service already holds the runtime directory's listener lock.
        remove_socket(&path)?;
        let listener = UnixListener::bind(&path).context("bind Codex control socket")?;
        Ok(Self { listener, path })
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        let _ = remove_socket(&self.path);
    }
}

impl Manager {
    pub async fn local(&self, stream: UnixStream) -> Result<()> {
        let mut stream = BufReader::new(stream);
        let command = timeout(Duration::from_secs(10), read_line(&mut stream)).await??;
        let command: LocalCommand = serde_json::from_slice(&command)?;
        let (reply, lease) = match self.execute(command).await {
            Ok(result) => result,
            Err(error) => (
                LocalReply {
                    error: Some(format!("{error:#}")),
                    ..Default::default()
                },
                None,
            ),
        };
        let mut line = serde_json::to_vec(&reply)?;
        line.push(b'\n');
        stream.get_mut().write_all(&line).await?;
        if let Some(native) = lease {
            native.run(stream, self).await?;
        }
        Ok(())
    }

    async fn execute(&self, command: LocalCommand) -> Result<(LocalReply, Option<Native>)> {
        let (reply, lease) = match command {
            LocalCommand::Status => (self.status().await?, None),
            LocalCommand::Inspect => (self.inspect().await?, None),
            LocalCommand::Stop => {
                self.stop().await?;
                (LocalReply::default(), None)
            }
            LocalCommand::Start { executable, path } => {
                self.start(Some(launch(executable, path)?)).await?;
                (self.status().await?, None)
            }
            LocalCommand::Open {
                executable,
                path,
                cwd,
                thread,
            } => {
                if thread.is_none() {
                    ensure!(
                        cwd.is_absolute() && cwd.is_dir(),
                        "cwd must be an existing absolute directory on the host"
                    );
                }
                let connection = self.start_native(launch(executable, path)?).await?;
                let (native, socket) = Native::bind(connection, thread)?;
                (
                    LocalReply {
                        running: true,
                        socket: Some(socket),
                        ..Default::default()
                    },
                    Some(native),
                )
            }
        };
        Ok((reply, lease))
    }
}

fn launch(executable: PathBuf, path: Option<OsString>) -> Result<Launch> {
    ensure!(
        executable.is_absolute() && executable.is_file(),
        "Codex executable must be an absolute file path"
    );
    Ok(Launch { executable, path })
}

pub async fn local_request(command: &LocalCommand) -> Result<(LocalReply, UnixStream)> {
    let socket = socket_path()?;
    let mut stream = UnixStream::connect(socket)
        .await
        .context("connect to the local erhu service")?;
    let mut body = serde_json::to_vec(command)?;
    body.push(b'\n');
    stream.write_all(&body).await?;
    let mut stream = BufReader::new(stream);
    let response = timeout(Duration::from_secs(100), read_line(&mut stream)).await??;
    let response: LocalReply = serde_json::from_slice(&response)?;
    if let Some(error) = response.error {
        bail!("{error}");
    }
    Ok((response, stream.into_inner()))
}

async fn read_line(stream: &mut BufReader<UnixStream>) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    stream.take(64 * 1024).read_until(b'\n', &mut line).await?;
    ensure!(
        line.last() == Some(&b'\n'),
        "incomplete or oversized Codex control message"
    );
    Ok(line)
}

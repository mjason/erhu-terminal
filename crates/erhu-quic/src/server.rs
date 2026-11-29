use std::net::SocketAddr;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::{
    Attach, InputMethod, Kind, MAX_PAYLOAD, Size, TOKEN_LEN, Takeover, TakeoverResult,
};
use erhu_tty::{TerminalIo, spawn_pty};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use subtle::ConstantTimeEq;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::{
    TERMINAL_TYPE,
    files::{
        broker::{Hub, Registration},
        runtime::Socket,
        wire,
    },
    input_method::{MarkerFilter, Registry, Scope},
    read_token,
    sessions::{self, RunningSessions},
    stream, tls,
};

pub struct Service {
    pub listen: SocketAddr,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub token_file: PathBuf,
}

pub async fn serve(config: Service, executable: PathBuf, running: RunningSessions) -> Result<()> {
    let token = read_token(&config.token_file)?;
    let endpoint = Endpoint::server(tls::server(&config.cert, &config.key)?, config.listen)
        .context("bind QUIC listener")?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut connections = JoinSet::new();
    let mut transfers = JoinSet::new();
    let socket = Socket::bind()?;
    let clipboard = Arc::new(ClipboardUploads::new()?);
    let hub = Hub::default();
    let input_methods = Arc::new(Registry::default());
    sessions::ensure_main(&executable, running).await?;
    let monitor = sessions::monitor_main(&executable, running);
    tokio::pin!(monitor);
    eprintln!("erhu service listening on {}", endpoint.local_addr()?);

    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            _ = &mut monitor => unreachable!("the session monitor has no normal exit"),
            Some(result) = connections.join_next() => {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => eprintln!("erhu connection: {error:#}"),
                    Err(error) => eprintln!("erhu connection task: {error}"),
                }
            }
            Some(result) = transfers.join_next() => {
                if let Ok(Err(error)) = result {
                    eprintln!("erhu file relay: {error:#}");
                }
            }
            local = socket.listener.accept(), if transfers.len() < 64 => {
                let (stream, _) = local?;
                let hub = hub.clone();
                let input_methods = input_methods.clone();
                transfers.spawn(async move { hub.relay(stream, &input_methods).await });
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                if connections.len() >= 64 {
                    incoming.refuse();
                    continue;
                }
                let executable = executable.clone();
                let hub = hub.clone();
                let input_methods = input_methods.clone();
                let clipboard = clipboard.clone();
                connections.spawn(async move {
                    let connection = timeout(Duration::from_secs(10), incoming).await??;
                    handle(connection, &token, &executable, hub, running, &input_methods, &clipboard).await
                });
            }
        }
    }
    endpoint.close(0_u8.into(), b"service stopping");
    connections.shutdown().await;
    transfers.shutdown().await;
    endpoint.wait_idle().await;
    Ok(())
}

async fn handle(
    connection: Connection,
    token: &[u8; TOKEN_LEN],
    executable: &Path,
    hub: Hub,
    running: RunningSessions,
    input_methods: &Registry,
    clipboard: &ClipboardUploads,
) -> Result<()> {
    let (mut send, mut recv) = timeout(Duration::from_secs(10), connection.accept_bi()).await??;
    let mut payload = [0; MAX_PAYLOAD];
    let (kind, bytes) = timeout(
        Duration::from_secs(10),
        stream::receive(&mut recv, &mut payload),
    )
    .await??;
    if kind == Kind::ListSessions {
        if !bool::from(token.ct_eq(bytes)) {
            stream::send(&mut send, Kind::Error, b"session list rejected").await?;
        } else {
            let result = sessions::list(running).await.and_then(|list| {
                let encoded = serde_json::to_vec(&list)?;
                ensure!(
                    encoded.len() <= MAX_PAYLOAD,
                    "session list exceeds frame limit"
                );
                Ok(encoded)
            });
            match result {
                Ok(encoded) => stream::send(&mut send, Kind::SessionList, &encoded).await?,
                Err(error) => {
                    eprintln!("erhu session list: {error:#}");
                    stream::send(&mut send, Kind::Error, b"could not list sessions").await?;
                }
            }
        }
        return finish(&mut send).await;
    }
    if matches!(kind, Kind::ClipboardUpload | Kind::ClipboardFileUpload) {
        let (credential, name) = if kind == Kind::ClipboardUpload {
            (bytes, None)
        } else if let Some((credential, name)) = bytes.split_first_chunk::<TOKEN_LEN>() {
            (credential.as_slice(), Some(name))
        } else {
            (&[][..], None)
        };
        if bool::from(token.ct_eq(credential)) {
            let result = timeout(
                Duration::from_secs(25),
                clipboard.receive(name, &mut send, &mut recv),
            )
            .await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => wire::error(&mut send, &error).await,
                Err(error) => wire::error(&mut send, &error.into()).await,
            }
        } else {
            stream::send(&mut send, Kind::Error, b"clipboard upload rejected").await?;
        }
        finish(&mut send).await?;
        // Keep the connection open after the final frame is acknowledged so
        // the client can consume the response before the daemon closes QUIC.
        let _ = timeout(Duration::from_secs(5), connection.closed()).await;
        return Ok(());
    }
    let request = Attach::decode(bytes);
    let request = match (kind, request) {
        (Kind::Attach | Kind::AttachWithInputMethod, Ok(request))
            if bool::from(token.ct_eq(request.token)) =>
        {
            request
        }
        _ => {
            stream::send(&mut send, Kind::Error, b"attach rejected").await?;
            return finish(&mut send).await;
        }
    };
    stream::prioritize_interactive(&send)?;
    if !tokio::task::spawn_blocking(running)
        .await??
        .iter()
        .any(|name| name == request.session)
    {
        stream::send(&mut send, Kind::Error, b"session is not running").await?;
        return finish(&mut send).await;
    }

    let status = tempfile::Builder::new()
        .prefix("c-")
        .rand_bytes(8)
        .tempdir_in(crate::files::runtime::directory()?)?;
    let status_socket = status.path().join("session");
    let registration = match hub.register(status_socket.clone(), request.client, connection.clone())
    {
        Ok(registration) => registration,
        Err(error) => {
            stream::send(&mut send, Kind::Error, error.to_string().as_bytes()).await?;
            return finish(&mut send).await;
        }
    };
    let mut command = Command::new(executable);
    command
        .args(["attach", request.session])
        .env("TERM", TERMINAL_TYPE)
        .env(crate::session_status::SOCKET_ENV, status_socket)
        .env_remove("ZELLIJ")
        .env_remove("ZELLIJ_SESSION_NAME")
        .env_remove("ZELLIJ_PANE_ID");
    let (pty, mut child) = match spawn_pty(command, request.size.cols, request.size.rows) {
        Ok(terminal) => terminal,
        Err(error) => {
            eprintln!("erhu spawn attach: {error}");
            stream::send(&mut send, Kind::Error, b"could not start attach").await?;
            return finish(&mut send).await;
        }
    };
    stream::send(&mut send, Kind::Ready, registration.id.as_bytes()).await?;

    let outcome = {
        // Keep the writer alive across a graceful detach. Cancelling a partial
        // frame and then writing Exit would corrupt the stream.
        let ime = (kind == Kind::AttachWithInputMethod).then_some(input_methods);
        let (replies, receive_replies) = mpsc::channel(1);
        let outbound = send_output(&mut send, &pty, ime, receive_replies);
        tokio::pin!(outbound);
        async {
            tokio::select! {
                error = connection.closed() => Err(error.into()),
                inbound = receive_input(&mut recv, &pty, &registration, &replies) => {
                    inbound?;
                    // Kill only the attach client. Zellij owns the pane processes.
                    if child.try_wait()?.is_none() {
                        child.kill().await?;
                    }
                    timeout(Duration::from_secs(10), &mut outbound).await??;
                    Ok(true)
                }
                result = &mut outbound => {
                    result?;
                    Ok(false)
                }
            }
        }
        .await
    };
    let detached = match outcome {
        Ok(detached) => detached,
        Err(error) => {
            // Reap the Zellij attach child before announcing that this bridge is gone.
            if child.try_wait()?.is_none() {
                child.kill().await?;
            }
            if connection.close_reason().is_some() {
                return Ok(());
            }
            return Err(error);
        }
    };
    let status = child.wait().await?;
    let status = if detached {
        0
    } else {
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
    };
    stream::send(&mut send, Kind::Exit, &status.to_be_bytes()).await?;
    finish(&mut send).await
}

const MAX_CLIPBOARD_BYTES: usize = 20 * 1024 * 1024;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

struct ClipboardUploads {
    directory: tempfile::TempDir,
    slots: Arc<Semaphore>,
}

impl ClipboardUploads {
    fn new() -> Result<Self> {
        Ok(Self {
            directory: tempfile::Builder::new()
                .prefix("clipboard-")
                .tempdir_in(crate::files::runtime::directory()?)?,
            slots: Arc::new(Semaphore::new(128)),
        })
    }

    async fn receive(
        &self,
        name: Option<&[u8]>,
        send: &mut (impl tokio::io::AsyncWrite + Unpin),
        recv: &mut (impl tokio::io::AsyncRead + Unpin),
    ) -> Result<()> {
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .context("too many clipboard uploads")?;
        let screenshot = name.is_none();
        let name = match name {
            Some(bytes) => clipboard_file_name(bytes)?,
            None => "screenshot.png",
        };
        let staging = tempfile::Builder::new()
            .prefix("upload-")
            .tempdir_in(self.directory.path())?;
        let path = staging.path().join(name);
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .await?;
        wire::write(send, wire::ACCEPT, &[]).await?;
        let mut buffer = [0; MAX_PAYLOAD];
        let mut size = 0;
        loop {
            match wire::read(recv, &mut buffer).await? {
                (wire::DATA, bytes) if !bytes.is_empty() => {
                    if screenshot && size == 0 {
                        ensure!(
                            bytes.starts_with(PNG_SIGNATURE),
                            "expected a PNG screenshot"
                        );
                    }
                    size += bytes.len();
                    ensure!(
                        size <= MAX_CLIPBOARD_BYTES,
                        "clipboard upload exceeds 20 MiB"
                    );
                    file.write_all(bytes).await?;
                }
                (wire::DONE, []) if !screenshot || size > PNG_SIGNATURE.len() => break,
                _ => bail!("unexpected clipboard upload frame"),
            }
        }
        file.flush().await?;
        drop(file);
        let remote_path = path.to_str().context("clipboard path is not UTF-8")?;
        wire::write(send, wire::DONE, remote_path.as_bytes()).await?;
        tokio::spawn(async move {
            // Codex loads the file on submit, which may be later than the paste.
            tokio::time::sleep(Duration::from_secs(60 * 60)).await;
            drop(staging);
            drop(slot);
        });
        Ok(())
    }
}

fn clipboard_file_name(bytes: &[u8]) -> Result<&str> {
    let name = std::str::from_utf8(bytes).context("clipboard file name is not UTF-8")?;
    ensure!(
        !name.is_empty()
            && bytes.len() <= 255
            && name != "."
            && name != ".."
            && !name.contains('/')
            && !name.chars().any(char::is_control),
        "invalid clipboard file name"
    );
    Ok(name)
}

struct TakeoverReply {
    id: u32,
    result: Result<u16>,
}

async fn receive_input(
    recv: &mut RecvStream,
    pty: &TerminalIo,
    registration: &Registration,
    replies: &mpsc::Sender<TakeoverReply>,
) -> Result<()> {
    let mut payload = [0; MAX_PAYLOAD];
    loop {
        match stream::receive(recv, &mut payload).await? {
            (Kind::Input, bytes) => pty.write_all(bytes).await?,
            (Kind::Resize, bytes) => {
                let size = Size::decode(bytes)?;
                pty.resize(size.cols, size.rows)?;
            }
            (Kind::Takeover, bytes) => {
                let Takeover { id, size } = Takeover::decode(bytes)?;
                let result = async {
                    let count = registration.takeover().await?;
                    pty.refresh_size(size.cols, size.rows)?;
                    Ok(count)
                }
                .await;
                replies.send(TakeoverReply { id, result }).await?;
            }
            (Kind::Detach, []) => return Ok(()),
            _ => bail!("unexpected client frame"),
        }
    }
}

async fn send_output(
    send: &mut SendStream,
    pty: &TerminalIo,
    input_methods: Option<&Registry>,
    mut takeover_replies: mpsc::Receiver<TakeoverReply>,
) -> Result<()> {
    let mut payload = [0; MAX_PAYLOAD];
    let mut filter = MarkerFilter::default();
    let mut active = None::<(Scope, oneshot::Receiver<()>)>;
    let mut burst_bytes = 0;
    loop {
        let read = tokio::select! {
            Some(TakeoverReply { id, result }) = takeover_replies.recv() => {
                let error = result.as_ref().err().map(ToString::to_string);
                let response = TakeoverResult {
                    id,
                    detached: result.unwrap_or(0),
                    error: error.as_deref(),
                };
                stream::send(send, Kind::TakeoverResult, &response.encode()).await?;
                continue;
            }
            _ = scope_closed(&mut active) => {
                restore_input_method(send, &mut active).await?;
                continue;
            }
            read = pty.read(&mut payload) => read,
        };
        match read {
            Ok(0) => break,
            // Linux reports EIO after the last slave descriptor closes.
            Err(error) if error.raw_os_error() == Some(erhu_tty::PTY_HANGUP) => break,
            Err(error) => return Err(error.into()),
            Ok(len) => {
                let (output, scopes) = filter.feed(&payload[..len]);
                for scope in scopes {
                    if let Some(receiver) =
                        input_methods.and_then(|registry| registry.claim(&scope))
                    {
                        restore_input_method(send, &mut active).await?;
                        send_input_method(send, true, scope).await?;
                        active = Some((scope, receiver));
                    }
                }
                for chunk in output.chunks(MAX_PAYLOAD) {
                    stream::send(send, Kind::Output, chunk).await?;
                }
                burst_bytes += len;
                if burst_bytes >= 64 * 1024 {
                    // Give the input relay and other connections a turn when PTY output stays ready.
                    tokio::task::yield_now().await;
                    burst_bytes = 0;
                }
            }
        }
    }
    let tail = filter.finish();
    if !tail.is_empty() {
        stream::send(send, Kind::Output, &tail).await?;
    }
    restore_input_method(send, &mut active).await
}

async fn scope_closed(active: &mut Option<(Scope, oneshot::Receiver<()>)>) {
    if let Some((_, receiver)) = active {
        let _ = receiver.await;
    } else {
        std::future::pending().await
    }
}

async fn restore_input_method(
    send: &mut SendStream,
    active: &mut Option<(Scope, oneshot::Receiver<()>)>,
) -> Result<()> {
    if let Some((scope, _)) = active.take() {
        send_input_method(send, false, scope).await?;
    }
    Ok(())
}

async fn send_input_method(send: &mut SendStream, ascii: bool, scope: Scope) -> Result<()> {
    stream::send(
        send,
        Kind::InputMethod,
        &InputMethod { ascii, scope }.encode(),
    )
    .await
}

async fn finish(send: &mut SendStream) -> Result<()> {
    send.finish()?;
    ensure!(
        timeout(Duration::from_secs(10), send.stopped())
            .await??
            .is_none(),
        "peer stopped reading before acknowledging the final frame"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clipboard_upload_returns_a_readable_png_path() {
        let png = b"\x89PNG\r\n\x1a\nimage bytes";
        assert_upload(None, "screenshot.png", png).await;
    }

    #[tokio::test]
    async fn clipboard_upload_preserves_regular_file_name_and_empty_contents() {
        assert_upload(Some("报表 draft.pdf"), "报表 draft.pdf", b"").await;
    }

    #[test]
    fn clipboard_upload_rejects_paths_and_control_characters() {
        for name in [
            b"".as_slice(),
            b".",
            b"..",
            b"/etc/passwd",
            b"a/b",
            b"a\nb",
            b"a\0b",
        ] {
            assert!(clipboard_file_name(name).is_err());
        }
    }

    async fn assert_upload(name: Option<&str>, expected_name: &str, contents: &[u8]) {
        let clipboard = ClipboardUploads::new().unwrap();
        let (client, server) = tokio::io::duplex(MAX_PAYLOAD);
        let (mut client_recv, mut client_send) = tokio::io::split(client);
        let (mut server_recv, mut server_send) = tokio::io::split(server);
        let (result, path) = tokio::join!(
            clipboard.receive(name.map(str::as_bytes), &mut server_send, &mut server_recv),
            async {
                wire::expect(&mut client_recv, wire::ACCEPT).await.unwrap();
                if !contents.is_empty() {
                    wire::write(&mut client_send, wire::DATA, contents)
                        .await
                        .unwrap();
                }
                wire::write(&mut client_send, wire::DONE, &[])
                    .await
                    .unwrap();
                let mut payload = [0; MAX_PAYLOAD];
                let (kind, bytes) = wire::read(&mut client_recv, &mut payload).await.unwrap();
                assert_eq!(kind, wire::DONE);
                PathBuf::from(std::str::from_utf8(bytes).unwrap())
            }
        );

        result.unwrap();
        assert!(path.is_absolute());
        assert_eq!(path.file_name().unwrap(), expected_name);
        assert_eq!(std::fs::read(path).unwrap(), contents);
    }
}

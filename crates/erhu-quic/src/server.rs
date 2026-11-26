use std::net::SocketAddr;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::{Attach, InputMethod, Kind, MAX_PAYLOAD, Size, TOKEN_LEN};
use erhu_tty::{TerminalIo, spawn_pty};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use subtle::ConstantTimeEq;
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::{
    TERMINAL_TYPE,
    files::{broker::Hub, runtime::Socket},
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
                connections.spawn(async move {
                    let connection = timeout(Duration::from_secs(10), incoming).await??;
                    handle(connection, &token, &executable, hub, running, &input_methods).await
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
    let registration = match hub.register(status_socket.clone(), request.client, connection) {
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

    let detached = {
        // Keep the writer alive across a graceful detach. Cancelling a partial
        // frame and then writing Exit would corrupt the stream.
        let ime = (kind == Kind::AttachWithInputMethod).then_some(input_methods);
        let outbound = send_output(&mut send, &pty, ime);
        tokio::pin!(outbound);
        tokio::select! {
            inbound = receive_input(&mut recv, &pty) => {
                inbound?;
                // Kill only the attach client. Zellij owns the pane processes.
                if child.try_wait()?.is_none() {
                    child.kill().await?;
                }
                timeout(Duration::from_secs(10), &mut outbound).await??;
                true
            }
            result = &mut outbound => {
                result?;
                false
            }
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

async fn receive_input(recv: &mut RecvStream, pty: &TerminalIo) -> Result<()> {
    let mut payload = [0; MAX_PAYLOAD];
    loop {
        match stream::receive(recv, &mut payload).await? {
            (Kind::Input, bytes) => pty.write_all(bytes).await?,
            (Kind::Resize, bytes) => {
                let size = Size::decode(bytes)?;
                pty.resize(size.cols, size.rows)?;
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
) -> Result<()> {
    let mut payload = [0; MAX_PAYLOAD];
    let mut filter = MarkerFilter::default();
    let mut active = None::<(Scope, oneshot::Receiver<()>)>;
    loop {
        let read = tokio::select! {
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

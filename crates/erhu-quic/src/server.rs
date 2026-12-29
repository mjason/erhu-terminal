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
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::{
    files::{
        broker::{Hub, Registration},
        clipboard::ClipboardUploads,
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
    let runtime_dir = crate::files::runtime::directory()?;
    let clipboard = Arc::new(ClipboardUploads::new(&runtime_dir)?);
    let hub = Hub::default();
    if let Err(error) = hub.load_resume_state(&runtime_dir) {
        eprintln!("erhu resume state restore: {error:#}");
    }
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
    if let Err(error) = hub.save_resume_state(&runtime_dir) {
        eprintln!("erhu resume state save: {error:#}");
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
    if kind == Kind::Workspace {
        if let Some((auth, body)) = bytes.split_first_chunk::<TOKEN_LEN>()
            && bool::from(token.ct_eq(auth))
        {
            if let Err(error) =
                crate::workspace::handle(&hub, &connection, body, &mut send, &mut recv).await
            {
                wire::error(&mut send, &error).await;
            }
        } else {
            stream::send(&mut send, Kind::Error, b"workspace rejected").await?;
        }
        let _ = finish(&mut send).await;
        let _ = timeout(Duration::from_secs(5), connection.closed()).await;
        return Ok(());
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
            if let Err(error) = clipboard.receive(name, &mut send, &mut recv).await {
                wire::error(&mut send, &error).await;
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
    let handshake = match kind {
        Kind::Resume => {
            erhu_protocol::decode_resume(bytes).map(|(mask, id, request)| (mask, Some(id), request))
        }
        Kind::AttachWithCapabilities => erhu_protocol::decode_capabilities(bytes)
            .and_then(|(mask, body)| Ok((mask, None, Attach::decode(body)?))),
        Kind::Attach => Attach::decode(bytes).map(|req| (0, None, req)),
        Kind::AttachWithInputMethod => {
            Attach::decode(bytes).map(|req| (erhu_protocol::SPC_IME, None, req))
        }
        _ => Err(std::io::Error::other("unexpected attach frame")),
    };
    let (mask, resume, request) = match handshake {
        Ok((mask, resume, request)) if bool::from(token.ct_eq(request.token)) => {
            (mask, resume, request)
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
    let registration = match hub
        .register(
            status_socket.clone(),
            &request,
            connection.clone(),
            mask,
            resume,
        )
        .await
    {
        Ok(registration) => registration,
        Err(error) => {
            stream::send(&mut send, Kind::Error, error.to_string().as_bytes()).await?;
            return finish(&mut send).await;
        }
    };
    let mut command = sessions::remote_command(executable);
    let bridge_name = status.path().file_name().context("missing bridge name")?;
    command
        .args(["attach", request.session])
        .env(
            "TERM_PROGRAM",
            erhu_protocol::preview_origin::TERMINAL_PROGRAM,
        )
        .env("TERM_PROGRAM_VERSION", bridge_name)
        .env(crate::session_status::SOCKET_ENV, status_socket);
    let listener = if mask & erhu_protocol::NATIVE_STATUS != 0 {
        match tokio::net::UnixListener::bind(status.path().join("native")) {
            Ok(listener) => {
                let program = if mask & erhu_protocol::EXTERNAL_STATUS != 0 {
                    erhu_protocol::native_status::EXTERNAL_PROGRAM
                } else {
                    erhu_protocol::native_status::PROGRAM
                };
                command.env("TERM_PROGRAM", program);
                Some(listener)
            }
            Err(error) => {
                eprintln!("erhu native status unavailable: {error}");
                None
            }
        }
    } else {
        None
    };
    let (pty, mut child) = match spawn_pty(command, request.size.cols, request.size.rows) {
        Ok(terminal) => terminal,
        Err(error) => {
            eprintln!("erhu spawn attach: {error}");
            stream::send(&mut send, Kind::Error, b"could not start attach").await?;
            return finish(&mut send).await;
        }
    };
    let native = if let Some(listener) = listener {
        match crate::native_status::Channel::negotiate(listener, &connection).await {
            Ok(channel) => Some(channel),
            Err(error) => {
                eprintln!("erhu native status fallback: {error:#}");
                None
            }
        }
    } else {
        None
    };
    if matches!(kind, Kind::AttachWithCapabilities | Kind::Resume) {
        let mut enabled = mask & erhu_protocol::SPC_IME;
        if let Some(channel) = &native {
            if channel.external_status() {
                enabled |= erhu_protocol::EXTERNAL_STATUS;
            }
            enabled |= erhu_protocol::NATIVE_STATUS
                | (mask
                    & (erhu_protocol::NATIVE_SPC
                        | erhu_protocol::NATIVE_METRICS
                        | erhu_protocol::TAB_ACTIONS
                        | erhu_protocol::TASK_INPUT));
        }
        if registration.resume_id.is_some() {
            enabled |= erhu_protocol::SESSION_RESUME;
        }
        let mut payload = enabled.to_be_bytes().to_vec();
        if let Some(id) = registration.resume_id {
            payload.extend(id);
        }
        payload.extend_from_slice(registration.id.as_bytes());
        stream::send(&mut send, Kind::ReadyWithCapabilities, &payload).await?;
    } else {
        stream::send(&mut send, Kind::Ready, registration.id.as_bytes()).await?;
    }

    let outcome = {
        // Keep the writer alive across a graceful detach. Cancelling a partial
        // frame and then writing Exit would corrupt the stream.
        let ime = (mask & erhu_protocol::SPC_IME != 0).then_some(input_methods);
        let (replies, receive_replies) = mpsc::channel(1);
        let outbound = send_output(&mut send, &pty, ime, receive_replies);
        tokio::pin!(outbound);
        async {
            tokio::select! {
                status = async {
                    if let Some(native) = native { native.run(&registration, mask).await } else { std::future::pending().await }
                } => status.and_then(|()| anyhow::bail!("status channel closed")),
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
            (Kind::Detach, []) => {
                registration.disable_resume();
                return Ok(());
            }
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

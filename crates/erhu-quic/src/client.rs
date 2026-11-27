use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::{Attach, InputMethod, Kind, MAX_PAYLOAD, Size, Takeover, TakeoverResult};
use erhu_tty::{LocalTerminal, TerminalIo};
use quinn::{Endpoint, RecvStream, SendStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::{SessionList, files, read_token, stream, tls};

pub struct Remote {
    pub host: String,
    pub port: u16,
    pub ca: PathBuf,
    pub token_file: PathBuf,
}

pub struct Connect {
    pub remote: Remote,
    pub session: String,
    pub name: Option<String>,
    pub files: files::ClientOptions,
    pub input_method_hook: Option<PathBuf>,
    pub takeover: bool,
}

pub async fn connect(config: Connect) -> Result<i32> {
    let token = read_token(&config.remote.token_file)?;
    let (_endpoint, connection) = connect_endpoint(&config.remote).await?;
    let (mut send, mut recv) = connection.open_bi().await?;
    stream::prioritize_interactive(&send)?;
    let mut terminal = LocalTerminal::open().context("open local terminal")?;
    let mut resize = signal(SignalKind::window_change())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let request = Attach {
        token: &token,
        size: size(&terminal.io)?,
        session: &config.session,
        client: config.name.as_deref(),
    };
    let mut input_method = crate::input_method::Hook::new(config.input_method_hook);
    stream::send(&mut send, input_method.attach_kind(), &request.encode()?).await?;
    let mut payload = [0; MAX_PAYLOAD];
    match timeout(
        Duration::from_secs(15),
        stream::receive(&mut recv, &mut payload),
    )
    .await??
    {
        (Kind::Ready, id) => {
            eprintln!("Erhu connected as {}", std::str::from_utf8(id)?);
            terminal.enter_raw_mode()?;
        }
        (Kind::Error, message) => bail!("{}", String::from_utf8_lossy(message)),
        _ => bail!("expected attach response"),
    }
    if config.takeover {
        let request = Takeover {
            id: 1,
            size: size(&terminal.io)?,
        };
        stream::send(&mut send, Kind::Takeover, &request.encode()).await?;
    }

    let mut file_tasks = JoinSet::new();
    file_tasks.spawn(async move { files::listen(&connection, config.files).await });
    let result = async {
        let output = receive_output(&mut recv, &terminal.io, &mut input_method);
        tokio::pin!(output);
        tokio::select! {
            result = send_input(&mut send, &terminal.io, &mut resize) => {
                result?;
                timeout(Duration::from_secs(15), &mut output).await?
            }
            result = &mut output => result,
            _ = terminate.recv() => Ok(143),
            _ = interrupt.recv() => Ok(130),
            _ = hangup.recv() => Ok(129),
        }
    }
    .await;
    input_method.restore().await;
    result
}

pub async fn list_sessions(config: Remote) -> Result<SessionList> {
    let token = read_token(&config.token_file)?;
    let (_endpoint, connection) = connect_endpoint(&config).await?;
    let (mut send, mut recv) = connection.open_bi().await?;
    stream::send(&mut send, Kind::ListSessions, &token).await?;
    send.finish()?;

    let mut payload = [0; MAX_PAYLOAD];
    let (kind, bytes) = timeout(Duration::from_secs(15), async {
        let frame = stream::receive(&mut recv, &mut payload).await?;
        ensure!(
            recv.read(&mut [0]).await?.is_none(),
            "unexpected session list data"
        );
        Ok::<_, anyhow::Error>(frame)
    })
    .await??;
    // Keep the connection alive long enough to acknowledge the response and FIN.
    let _ = timeout(Duration::from_secs(1), connection.closed()).await;
    match (kind, bytes) {
        (Kind::SessionList, bytes) => Ok(serde_json::from_slice(bytes)?),
        (Kind::Error, message) => bail!("{}", String::from_utf8_lossy(message)),
        _ => bail!("expected session list response"),
    }
}

async fn connect_endpoint(config: &Remote) -> Result<(Endpoint, quinn::Connection)> {
    let tls = tls::client(&config.ca)?;
    let addresses = tokio::net::lookup_host((config.host.as_str(), config.port)).await?;
    let mut last_error = None;
    for remote in addresses {
        match dial(remote, &config.host, tls.clone()).await {
            Ok(pair) => return Ok(pair),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("host resolved to no addresses")))
}

async fn dial(
    remote: SocketAddr,
    host: &str,
    tls: quinn::ClientConfig,
) -> Result<(Endpoint, quinn::Connection)> {
    let bind = if remote.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let mut endpoint = Endpoint::client(bind.parse()?)?;
    endpoint.set_default_client_config(tls);
    let connection = timeout(Duration::from_secs(5), endpoint.connect(remote, host)?)
        .await
        .with_context(|| format!("connect to {remote}"))??;
    Ok((endpoint, connection))
}

async fn send_input(
    send: &mut SendStream,
    terminal: &TerminalIo,
    resize: &mut tokio::signal::unix::Signal,
) -> Result<()> {
    let mut payload = [0; MAX_PAYLOAD];
    loop {
        tokio::select! {
            event = resize.recv() => {
                if event.is_none() {
                    bail!("window size signal stream closed");
                }
                let size = size(terminal)?;
                stream::send(send, Kind::Resize, &size.encode()).await?;
            }
            len = terminal.read(&mut payload) => {
                let len = len?;
                if len == 0 {
                    stream::send(send, Kind::Detach, &[]).await?;
                    send.finish()?;
                    return Ok(());
                }
                stream::send(send, Kind::Input, &payload[..len]).await?;
            }
        }
    }
}

async fn receive_output(
    recv: &mut RecvStream,
    terminal: &TerminalIo,
    input_method: &mut crate::input_method::Hook,
) -> Result<i32> {
    let mut payload = [0; MAX_PAYLOAD];
    loop {
        match stream::receive(recv, &mut payload).await? {
            (Kind::Output, bytes) => terminal.write_all(bytes).await?,
            (Kind::InputMethod, bytes) => input_method.handle(InputMethod::decode(bytes)?).await,
            (Kind::TakeoverResult, bytes) => {
                if let Some(error) = TakeoverResult::decode(bytes)?.error {
                    eprintln!("\rerhu takeover: {error}\r");
                }
            }
            (Kind::Exit, &[a, b, c, d]) => return Ok(i32::from_be_bytes([a, b, c, d])),
            (Kind::Error, message) => bail!("{}", String::from_utf8_lossy(message)),
            _ => bail!("unexpected server frame"),
        }
    }
}

fn size(terminal: &TerminalIo) -> Result<Size> {
    let (cols, rows) = terminal.size()?;
    Ok(Size { cols, rows })
}

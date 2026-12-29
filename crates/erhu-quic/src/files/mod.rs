pub(crate) mod broker;
pub(crate) mod clipboard;
pub(crate) mod preview;
pub(crate) mod runtime;
pub(crate) mod tree;
pub(crate) mod wire;

use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use quinn::{Connection, RecvStream, SendStream};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::task::JoinSet;
use tokio::time::timeout;

pub use runtime::{directory as runtime_directory, install_commands, socket_path};
pub(crate) use tree::{names, open_directory, relative, rename_exclusive, stage_copy};
pub use wire::Action;

#[derive(Default)]
pub struct ClientOptions {
    pub receive_dir: Option<PathBuf>,
    pub upload: Option<PathBuf>,
    pub open_preview: bool,
}

pub struct ShellRequest {
    pub action: Action,
    pub path: PathBuf,
    pub session: String,
    pub pane: Option<u32>,
    pub target: Option<String>,
    pub socket: PathBuf,
    pub overwrite: bool,
}

pub struct WebRequest {
    pub command: String,
    pub arg: Option<String>,
    pub out_path: Option<PathBuf>,
    pub session: String,
    pub pane: Option<u32>,
    pub target: Option<String>,
    pub socket: PathBuf,
}

pub enum WebOutput {
    Screenshot(PathBuf),
    Bytes(Vec<u8>),
}

pub async fn web_request(command: WebRequest) -> Result<WebOutput> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    const WEB_LIMIT: usize = 16 * 1024 * 1024;
    let origin = match (command.socket.parent(), command.pane) {
        (Some(runtime), Some(pane)) => {
            erhu_protocol::preview_origin::path(runtime, &command.session, pane)
                .and_then(|path| erhu_protocol::preview_origin::claim(&path))
                .unwrap_or_else(|_| Some(erhu_protocol::preview_origin::Origin::Ambiguous))
        }
        _ => None,
    };
    let mut body = serde_json::Map::new();
    body.insert(
        "cmd".into(),
        serde_json::Value::String(command.command.clone()),
    );
    body.insert("session".into(), serde_json::json!(&command.session));
    body.insert("pane".into(), serde_json::json!(command.pane));
    if let Some(arg) = command.arg {
        let key = match command.command.as_str() {
            "dom" => "selector",
            "eval" => "script",
            "open" => "target",
            _ => "arg",
        };
        body.insert(key.into(), serde_json::Value::String(arg));
    }
    let payload = serde_json::to_vec(&serde_json::Value::Object(body))?;
    ensure!(payload.len() <= 64 * 1024, "web query exceeds 64 KiB");
    let mut socket = UnixStream::connect(&command.socket)
        .await
        .with_context(|| format!("connect to Erhu service at {}", command.socket.display()))?;
    wire::send_json(
        &mut socket,
        wire::REQUEST,
        &wire::Request {
            session: command.session,
            target: command.target,
            origin,
            offer: wire::Offer {
                action: Action::Web,
                name: command.command.as_bytes().to_vec(),
            },
        },
    )
    .await?;
    let (mut input, mut output) = socket.into_split();
    timeout(
        Duration::from_secs(30),
        wire::expect(&mut input, wire::ACCEPT),
    )
    .await
    .context("wait for client web preview")??;
    for chunk in payload.chunks(erhu_protocol::MAX_PAYLOAD) {
        wire::write(&mut output, wire::DATA, chunk).await?;
    }
    wire::write(&mut output, wire::DONE, &[]).await?;
    let mut response = Vec::new();
    let mut buffer = [0; erhu_protocol::MAX_PAYLOAD];
    timeout(Duration::from_secs(30), async {
        loop {
            let (kind, bytes) = wire::read(&mut input, &mut buffer).await?;
            match kind {
                wire::DATA => {
                    ensure!(
                        response.len() + bytes.len() <= WEB_LIMIT,
                        "web response exceeds 16 MiB"
                    );
                    response.extend_from_slice(bytes);
                }
                wire::DONE => break,
                _ => bail!("unexpected web response frame {kind}"),
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("wait for web preview response")??;

    if command.command == "screenshot" {
        let dest = match command.out_path {
            Some(path) => std::path::absolute(path)?,
            None => {
                let dir = runtime::directory()?;
                let shots = dir.join("web-screenshots");
                std::fs::create_dir_all(&shots)?;
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis();
                shots.join(format!("shot-{stamp}-{}.png", std::process::id()))
            }
        };
        let parent = dest.parent().context("invalid screenshot output path")?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        tmp.write_all(&response)?;
        tmp.persist(&dest)?;
        Ok(WebOutput::Screenshot(dest))
    } else {
        Ok(WebOutput::Bytes(response))
    }
}

pub async fn request(mut command: ShellRequest) -> Result<()> {
    // Consume the pane submission even with --to so a later command cannot reuse it.
    let origin = match (command.socket.parent(), command.pane) {
        (Some(runtime), Some(pane)) => {
            erhu_protocol::preview_origin::path(runtime, &command.session, pane)
                .and_then(|path| erhu_protocol::preview_origin::claim(&path))
                .unwrap_or_else(|_| Some(erhu_protocol::preview_origin::Origin::Ambiguous))
        }
        _ => None,
    };
    if matches!(command.action, Action::Preview) && command.path.is_dir() {
        command.path.push("index.html");
    }
    let site = if matches!(command.action, Action::Preview) {
        Some(
            preview::open_site(&command.path)
                .with_context(|| format!("open preview {}", command.path.display()))?,
        )
    } else {
        None
    };
    let name = command
        .path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("root"))
        .as_bytes()
        .to_vec();
    let mut socket = UnixStream::connect(&command.socket)
        .await
        .with_context(|| format!("connect to Erhu service at {}", command.socket.display()))?;
    wire::send_json(
        &mut socket,
        wire::REQUEST,
        &wire::Request {
            session: command.session,
            target: command.target,
            origin,
            offer: wire::Offer {
                action: command.action,
                name,
            },
        },
    )
    .await?;
    let (mut input, mut output) = socket.into_split();
    let upload_name = timeout(Duration::from_secs(120), async {
        if matches!(command.action, Action::Put) {
            let source: wire::UploadSource = wire::receive_json(&mut input, wire::ACCEPT).await?;
            return Ok::<_, anyhow::Error>(Some(source.name));
        }
        wire::expect(&mut input, wire::ACCEPT).await?;
        Ok(None)
    })
    .await
    .context("wait for the receiving client")??;
    let result = async {
        match command.action {
            Action::Get => {
                tree::send(&mut output, &command.path).await?;
                wire::expect(&mut input, wire::DONE).await?;
                println!("Downloaded {}", command.path.display());
            }
            Action::Put => {
                let name = tree::name(upload_name.as_deref().expect("upload accepted"))?;
                let destination = if command.path.is_dir() {
                    command.path.join(name)
                } else {
                    command.path.clone()
                };
                tree::receive(&mut input, &destination, command.overwrite).await?;
                wire::write(&mut output, wire::DONE, &[]).await?;
                println!("Uploaded to {}", destination.display());
            }
            Action::Preview => {
                let root = site.as_ref().context("preview directory unavailable")?;
                println!("Preview sent to client. Keep this command running to serve the page.");
                if let Err(error) = preview::serve(&mut input, &mut output, root).await
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_none_or(|error| error.kind() != std::io::ErrorKind::UnexpectedEof)
                {
                    return Err(error);
                }
            }
            Action::Web => bail!("use erhu-web for web preview queries"),
        }
        Ok(())
    }
    .await;
    if let Err(error) = &result {
        wire::error(&mut output, error).await;
    }
    result
}

pub(crate) async fn listen(connection: &Connection, mut options: ClientOptions) {
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            stream = connection.accept_bi(), if jobs.len() < 8 => {
                let Ok((mut send, mut recv)) = stream else { break };
                // Read each offer independently so an active preview does not block transfers.
                // Only the first upload offer can take the explicitly selected local path.
                let offer = timeout(Duration::from_secs(5), wire::receive_json::<wire::Offer>(&mut recv, wire::OFFER)).await;
                match offer {
                    Ok(Ok(offer)) => {
                        let path = match offer.action {
                            Action::Get => options.receive_dir.clone(),
                            Action::Put => options.upload.take(),
                            Action::Preview | Action::Web => None,
                        };
                        jobs.spawn(run_client_offer(send, recv, offer, path, options.open_preview));
                    }
                    Ok(Err(error)) => wire::error(&mut send, &error).await,
                    Err(_) => {}
                }
            }
            _ = jobs.join_next(), if !jobs.is_empty() => {}
            _ = connection.closed() => break,
        }
    }
}

async fn run_client_offer(
    mut send: SendStream,
    mut recv: RecvStream,
    offer: wire::Offer,
    path: Option<PathBuf>,
    open_preview: bool,
) {
    if matches!(offer.action, Action::Preview) && open_preview {
        let result = async {
            tree::name(&offer.name)?;
            wire::write(&mut send, wire::ACCEPT, &[]).await?;
            preview::client(send, recv, offer.name).await
        }
        .await;
        if let Err(error) = result {
            eprintln!("\r\nErhu preview: {error:#}\r");
        }
        return;
    }
    let result = async {
        match offer.action {
            Action::Get => {
                let directory = path.context("client must opt in with --receive-dir")?;
                let destination = directory.join(tree::name(&offer.name)?);
                ensure!(
                    !destination.exists(),
                    "{} already exists",
                    destination.display()
                );
                wire::write(&mut send, wire::ACCEPT, &[]).await?;
                tree::receive(&mut recv, &destination, false).await?;
                wire::write(&mut send, wire::DONE, &[]).await?;
                eprintln!("\r\nErhu downloaded {}\r", destination.display());
            }
            Action::Put => {
                let source = path.context("client must select a source with --upload")?;
                let name = source.file_name().context("select a named upload source")?;
                wire::send_json(
                    &mut send,
                    wire::ACCEPT,
                    &wire::UploadSource {
                        name: name.as_bytes().to_vec(),
                    },
                )
                .await?;
                tree::send(&mut send, &source).await?;
                wire::expect(&mut recv, wire::DONE).await?;
                eprintln!("\r\nErhu uploaded {}\r", source.display());
            }
            Action::Preview => bail!("client must opt in with --open-preview"),
            Action::Web => bail!("CLI client does not host a web preview"),
        }
        Ok(())
    }
    .await;
    if let Err(error) = &result {
        wire::error(&mut send, error).await;
        eprintln!("\r\nErhu file command: {error:#}\r");
    }
    let _ = send.shutdown().await;
}

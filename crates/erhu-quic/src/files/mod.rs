pub(crate) mod broker;
pub(crate) mod clipboard;
mod preview;
pub(crate) mod runtime;
mod tree;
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

pub use runtime::{install_commands, socket_path};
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

pub async fn request(mut command: ShellRequest) -> Result<()> {
    let origin = if matches!(command.action, Action::Preview) {
        match (command.socket.parent(), command.pane) {
            (Some(runtime), Some(pane)) => {
                erhu_protocol::preview_origin::path(runtime, &command.session, pane)
                    .and_then(|path| erhu_protocol::preview_origin::claim(&path))
                    .unwrap_or_else(|_| Some(erhu_protocol::preview_origin::Origin::Ambiguous))
            }
            _ => None,
        }
    } else {
        None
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
                            Action::Preview => None,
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

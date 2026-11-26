use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, percent_encode};
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{tree, wire};

#[derive(Deserialize, Serialize)]
struct Fetch {
    #[serde(with = "wire::byte_string")]
    path: Vec<u8>,
    head: bool,
}

#[derive(Deserialize, Serialize)]
struct Resource {
    status: u16,
    mime: String,
    size: u64,
}

pub async fn serve(
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    root: &std::fs::File,
) -> Result<()> {
    loop {
        let fetch: Fetch = wire::receive_json(input, wire::FETCH).await?;
        let found = tree::relative(&fetch.path)
            .and_then(|path| open_beneath(root, path).map(|file| (file, mime(path))));
        match found {
            Ok((file, mime)) => {
                let size = file.metadata()?.len();
                wire::send_json(
                    output,
                    wire::RESOURCE,
                    &Resource {
                        status: 200,
                        mime: mime.to_owned(),
                        size,
                    },
                )
                .await?;
                if !fetch.head {
                    tree::send_bytes(output, &mut File::from_std(file), size).await?;
                }
            }
            Err(_) => {
                wire::send_json(
                    output,
                    wire::RESOURCE,
                    &Resource {
                        status: 404,
                        mime: "text/plain".to_owned(),
                        size: 0,
                    },
                )
                .await?;
            }
        }
    }
}

pub fn open_site(entry: &Path) -> Result<std::fs::File> {
    let directory = entry
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let root = tree::open_anchor(directory)?;
    let name = entry
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("missing HTML file name"))?;
    open_beneath(&root, Path::new(name))?;
    Ok(root)
}

fn open_beneath(root: &std::fs::File, path: &Path) -> Result<std::fs::File> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;
    let mut directory = root.try_clone()?;
    let mut parts = path.iter().peekable();
    while let Some(part) = parts.next() {
        let flags = if parts.peek().is_some() {
            tree::directory_handle_flags() | OFlag::O_NOFOLLOW
        } else {
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC
        };
        directory = openat(&directory, part, flags, Mode::empty())?.into();
    }
    ensure!(
        directory.metadata()?.is_file(),
        "preview resource is not a file"
    );
    Ok(directory)
}

fn mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

struct Proxy {
    authority: String,
    key: String,
    index: Vec<u8>,
    stream: Mutex<(SendStream, RecvStream)>,
}

pub async fn client(send: SendStream, recv: RecvStream, entry: Vec<u8>) -> Result<()> {
    tree::name(&entry)?;
    let mut secret = [0; 16];
    getrandom::fill(&mut secret).map_err(|error| anyhow::anyhow!("{error}"))?;
    use std::fmt::Write as _;
    let mut key = String::new();
    for byte in secret {
        write!(key, "{byte:02x}")?;
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let authority = listener.local_addr()?.to_string();
    let url = format!("http://{authority}/_erhu_{key}");
    let stopped = send.stopped();
    let proxy = Arc::new(Proxy {
        authority,
        key,
        index: entry,
        stream: Mutex::new((send, recv)),
    });
    eprintln!("\r\nErhu preview: {url}\r");
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    match tokio::process::Command::new(opener)
        .arg(&url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            tokio::spawn(async move {
                match child.wait().await {
                    Ok(status) if status.success() => {}
                    _ => eprintln!("\r\nErhu could not open the browser. Preview: {url}\r"),
                }
            });
        }
        Err(error) => eprintln!("\r\nErhu preview: {error}\r"),
    }
    let mut requests = JoinSet::new();
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            _ = &mut stopped => return Ok(()),
            stream = listener.accept(), if requests.len() < 16 => {
                let (socket, _) = stream?;
                let proxy = proxy.clone();
                requests.spawn(async move {
                    if let Err(error) = proxy.request(socket).await
                        && !error.is::<std::io::Error>()
                    {
                        eprintln!("\r\nErhu preview: {error:#}\r");
                    }
                });
            }
            _ = requests.join_next(), if !requests.is_empty() => {}
        }
    }
}

impl Proxy {
    async fn request(&self, mut socket: TcpStream) -> Result<()> {
        let header = timeout(Duration::from_secs(5), read_http(&mut socket)).await??;
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut request = httparse::Request::new(&mut headers);
        let parsed = request.parse(&header)?;
        ensure!(parsed.is_complete(), "incomplete preview request");
        let (Some(method), Some(path)) = (request.method, request.path) else {
            return reply(&mut socket, 400).await;
        };
        let host_matches = request.headers.iter().any(|header| {
            header.name.eq_ignore_ascii_case("host") && header.value == self.authority.as_bytes()
        });
        if !host_matches {
            return reply(&mut socket, 403).await;
        }
        if method != "GET" && method != "HEAD" {
            return reply(&mut socket, 405).await;
        }
        let cookie = format!("erhu_{}=1", self.key);
        if path.strip_prefix("/_erhu_") == Some(self.key.as_str()) {
            let index = percent_encode(&self.index, NON_ALPHANUMERIC);
            socket.write_all(format!(
                "HTTP/1.1 302 Found\r\nLocation: /{index}\r\nSet-Cookie: {cookie}; HttpOnly; SameSite=Strict; Path=/\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ).as_bytes()).await?;
            return Ok(());
        }
        let authenticated = request
            .headers
            .iter()
            .filter(|header| header.name.eq_ignore_ascii_case("cookie"))
            .filter_map(|header| std::str::from_utf8(header.value).ok())
            .any(|value| value.split(';').any(|part| part.trim() == cookie));
        if !authenticated {
            return reply(&mut socket, 403).await;
        }
        let path = path.split('?').next().unwrap_or(path);
        let Some(path) = path.strip_prefix('/') else {
            return reply(&mut socket, 400).await;
        };
        let path = if path.is_empty() {
            self.index.clone()
        } else {
            percent_decode_str(path).collect()
        };
        if tree::relative(&path).is_err() {
            return reply(&mut socket, 404).await;
        }
        let head = method == "HEAD";
        let mut guard = self.stream.lock().await;
        let (send, recv) = &mut *guard;
        wire::send_json(send, wire::FETCH, &Fetch { path, head }).await?;
        let resource: Resource = wire::receive_json(recv, wire::RESOURCE).await?;
        let mime = if resource
            .mime
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "/+-.".contains(ch))
        {
            resource.mime.as_str()
        } else {
            "application/octet-stream"
        };
        let status = if resource.status == 200 {
            "200 OK"
        } else {
            "404 Not Found"
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
            resource.size
        );
        let mut browser_connected = write_http(&mut socket, response.as_bytes()).await;
        if !head {
            // Drain this response even if the browser cancels, so the next response stays aligned.
            let mut remaining = resource.size;
            let mut buffer = [0; erhu_protocol::MAX_PAYLOAD];
            while remaining != 0 {
                let (kind, bytes) = wire::read(recv, &mut buffer).await?;
                ensure!(
                    kind == wire::DATA && !bytes.is_empty() && bytes.len() as u64 <= remaining,
                    "invalid preview data"
                );
                if browser_connected {
                    browser_connected = write_http(&mut socket, bytes).await;
                }
                remaining -= bytes.len() as u64;
            }
        }
        Ok(())
    }
}

async fn write_http(socket: &mut TcpStream, bytes: &[u8]) -> bool {
    matches!(
        timeout(Duration::from_secs(5), socket.write_all(bytes)).await,
        Ok(Ok(()))
    )
}

async fn read_http(socket: &mut TcpStream) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 2048];
    while !bytes.windows(4).any(|end| end == b"\r\n\r\n") {
        let len = socket.read(&mut buffer).await?;
        ensure!(len > 0, "preview connection closed before request");
        bytes.extend_from_slice(&buffer[..len]);
        ensure!(bytes.len() <= 8192, "preview headers too large");
    }
    Ok(bytes)
}

async fn reply(socket: &mut TcpStream, code: u16) -> Result<()> {
    let reason = match code {
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Bad Request",
    };
    socket
        .write_all(
            format!("HTTP/1.1 {code} {reason}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    Ok(())
}

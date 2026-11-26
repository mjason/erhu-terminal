use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use erhu_protocol::{INPUT_METHOD_MARKER, INPUT_METHOD_SCOPE_LEN, InputMethod, Kind};
use tokio::sync::oneshot;

pub(crate) const SIGNAL: u8 = 25;
const PREFIX: &[u8] = INPUT_METHOD_MARKER.as_bytes();
const TERMINATOR: &[u8] = b"\x1b\\";
pub(crate) type Scope = [u8; INPUT_METHOD_SCOPE_LEN];

struct Registration {
    sender: oneshot::Sender<()>,
    receiver: Option<oneshot::Receiver<()>>,
    created: Instant,
}

#[derive(Default)]
pub(crate) struct Registry(Mutex<HashMap<Scope, Registration>>);

impl Registry {
    pub(crate) fn update(&self, event: InputMethod) -> Result<()> {
        let mut scopes = self.0.lock().unwrap();
        if event.ascii {
            scopes.retain(|_, entry| {
                !entry.sender.is_closed()
                    && (entry.receiver.is_none()
                        || entry.created.elapsed() < Duration::from_secs(60))
            });
            ensure!(scopes.len() < 1024, "too many input method scopes");
            let (sender, receiver) = oneshot::channel();
            scopes.entry(event.scope).or_insert(Registration {
                sender,
                receiver: Some(receiver),
                created: Instant::now(),
            });
        } else if let Some(entry) = scopes.remove(&event.scope) {
            let _ = entry.sender.send(());
        }
        Ok(())
    }

    pub(crate) fn claim(&self, scope: &Scope) -> Option<oneshot::Receiver<()>> {
        self.0.lock().unwrap().get_mut(scope)?.receiver.take()
    }
}

/// Called by the bundled SPC plugin on the server, using the same private socket as file commands.
pub async fn signal(ascii: bool, scope: &str) -> Result<()> {
    use crate::files::{socket_path, wire};
    let scope = scope.as_bytes();
    ensure!(
        scope.len() == INPUT_METHOD_SCOPE_LEN,
        "invalid input method scope length"
    );
    let event = InputMethod::decode(&[&[u8::from(ascii)], scope].concat())?;
    tokio::time::timeout(Duration::from_secs(1), async {
        let mut socket = tokio::net::UnixStream::connect(socket_path()?).await?;
        wire::write(&mut socket, SIGNAL, &event.encode()).await?;
        wire::expect(&mut socket, wire::DONE).await
    })
    .await?
}

pub(crate) struct Hook {
    path: Option<PathBuf>,
    active: Option<Scope>,
}

impl Hook {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self { path, active: None }
    }

    pub(crate) fn attach_kind(&self) -> Kind {
        if self.path.is_some() {
            Kind::AttachWithInputMethod
        } else {
            Kind::Attach
        }
    }

    pub(crate) async fn handle(&mut self, event: InputMethod) {
        if event.ascii && self.active != Some(event.scope) {
            self.restore().await;
            self.active = Some(event.scope);
            self.run("ascii", event.scope).await;
        } else if !event.ascii && self.active == Some(event.scope) {
            self.restore().await;
        }
    }

    pub(crate) async fn restore(&mut self) {
        if let Some(scope) = self.active.take() {
            self.run("restore", scope).await;
        }
    }

    async fn run(&self, mode: &str, scope: Scope) {
        if let Some(path) = &self.path {
            let mut command = tokio::process::Command::new(path);
            command
                .arg(mode)
                .arg(std::str::from_utf8(&scope).expect("validated scope"))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            let _ = tokio::time::timeout(Duration::from_secs(2), command.status()).await;
        }
    }
}

/// OSC 8 is preserved by Zellij's popup renderer and delivered only to its owning PTY.
/// Strip our internal links, leaving ordinary hyperlinks and other terminal bytes intact.
#[derive(Default)]
pub(crate) struct MarkerFilter {
    pending: Vec<u8>,
}

impl MarkerFilter {
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> (Vec<u8>, Vec<Scope>) {
        self.pending.extend_from_slice(bytes);
        let mut remaining = self.pending.as_slice();
        let mut output = Vec::with_capacity(remaining.len());
        let mut scopes = Vec::new();
        while let Some(index) = remaining.iter().position(|&byte| byte == 0x1b) {
            output.extend_from_slice(&remaining[..index]);
            remaining = &remaining[index..];
            if PREFIX.starts_with(remaining) {
                break;
            }
            if remaining.starts_with(PREFIX) {
                let body = &remaining[PREFIX.len()..];
                let count = body.len().min(INPUT_METHOD_SCOPE_LEN);
                if body[..count].iter().all(u8::is_ascii_hexdigit) {
                    if body.len() < INPUT_METHOD_SCOPE_LEN {
                        break;
                    }
                    let suffix = &body[INPUT_METHOD_SCOPE_LEN..];
                    if suffix.starts_with(TERMINATOR) {
                        scopes.push(body[..INPUT_METHOD_SCOPE_LEN].try_into().unwrap());
                        remaining = &suffix[TERMINATOR.len()..];
                        continue;
                    }
                    if TERMINATOR.starts_with(suffix) {
                        break;
                    }
                }
            }
            output.push(remaining[0]);
            remaining = &remaining[1..];
        }
        if !remaining.starts_with(b"\x1b") {
            output.extend_from_slice(remaining);
            remaining = &[];
        }
        let consumed = self.pending.len() - remaining.len();
        self.pending.drain(..consumed);
        (output, scopes)
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_filter_handles_every_split_and_preserves_other_links() {
        let scope = *b"1234567890abcdef1234567890abcdef";
        let before = b"one\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\";
        let after = b"\x1b[1m two";
        let input = [before.as_slice(), PREFIX, &scope, TERMINATOR, after].concat();
        for split in 0..=input.len() {
            let mut filter = MarkerFilter::default();
            let (mut output, mut scopes) = filter.feed(&input[..split]);
            let (tail, tail_scopes) = filter.feed(&input[split..]);
            output.extend(tail);
            output.extend(filter.finish());
            scopes.extend(tail_scopes);
            assert_eq!(output, [before.as_slice(), after].concat());
            assert_eq!(scopes, [scope]);
        }
    }
}

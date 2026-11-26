use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tokio::time::timeout;

pub const SOCKET_ENV: &str = "ERHU_CLIENT_STATUS_SOCKET";

/// This listener lives inside the attached Zellij client process. Zellij
/// updates its own session environment each time that client attaches.
pub fn report(path: &Path) -> Result<()> {
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    std::thread::Builder::new()
        .name("erhu-session-status".to_owned())
        .spawn(move || {
            for connection in listener.incoming() {
                let Ok(mut connection) = connection else {
                    continue;
                };
                let _ = connection.set_write_timeout(Some(Duration::from_millis(250)));
                if let Ok(session) = std::env::var("ZELLIJ_SESSION_NAME") {
                    let _ = connection.write_all(session.as_bytes());
                }
            }
        })?;
    Ok(())
}

pub(crate) async fn current(path: &Path) -> Result<String> {
    timeout(Duration::from_millis(500), async {
        let mut session = String::new();
        UnixStream::connect(path)
            .await?
            .take(4096)
            .read_to_string(&mut session)
            .await?;
        Ok(session)
    })
    .await?
}

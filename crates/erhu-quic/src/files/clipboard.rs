use super::wire;
use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::MAX_PAYLOAD;
use std::sync::Arc;
use std::time::Duration;
use tokio::{io::AsyncWriteExt, sync::Semaphore};

const MAX_CLIPBOARD_BYTES: usize = 20 * 1024 * 1024;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

pub(crate) struct ClipboardUploads {
    directory: tempfile::TempDir,
    slots: Arc<Semaphore>,
}

impl ClipboardUploads {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            directory: tempfile::Builder::new()
                .prefix("clipboard-")
                .tempdir_in(crate::files::runtime::directory()?)?,
            slots: Arc::new(Semaphore::new(128)),
        })
    }

    pub(crate) async fn receive(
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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

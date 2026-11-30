use super::wire;
use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::MAX_PAYLOAD;
use std::time::Duration;
use std::{fs, path::Path, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

const MAX_CLIPBOARD_BYTES: usize = 20 * 1024 * 1024;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

const IDLE: Duration = Duration::from_secs(25);
const RETENTION: Duration = Duration::from_secs(3600);
const STORAGE_UNIT: usize = 128 * 1024;
const STORAGE_UNITS: usize = 4096;

pub(crate) struct ClipboardUploads {
    directory: tempfile::TempDir,
    slots: Semaphore,
    storage: Arc<Semaphore>,
}

impl ClipboardUploads {
    // The service already owns the exclusive runtime socket lock. All clipboard
    // directories from previous service instances can now be reclaimed.
    pub(crate) fn new(runtime: &Path) -> Result<Self> {
        for entry in fs::read_dir(runtime)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(suffix) = name.as_encoded_bytes().strip_prefix(b"clipboard-")
                && suffix.len() == 6
                && suffix.iter().all(u8::is_ascii_alphanumeric)
                && entry.file_type()?.is_dir()
            {
                fs::remove_dir_all(entry.path()).context("remove previous clipboard uploads")?;
            }
        }
        Ok(Self {
            directory: tempfile::Builder::new()
                .prefix("clipboard-")
                .rand_bytes(6)
                .tempdir_in(runtime)?,
            slots: Semaphore::new(16),
            storage: Arc::new(Semaphore::new(STORAGE_UNITS)),
        })
    }

    pub(crate) async fn receive(
        &self,
        name: Option<&[u8]>,
        send: &mut (impl tokio::io::AsyncWrite + Unpin),
        recv: &mut (impl tokio::io::AsyncRead + Unpin),
    ) -> Result<()> {
        let _slot = self
            .slots
            .try_acquire()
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
        // Even an empty file consumes a unit to bound retained directory entries.
        let mut reservation = self
            .storage
            .clone()
            .try_acquire_owned()
            .context("clipboard storage quota exceeded")?;
        timeout(IDLE, wire::write(send, wire::ACCEPT, &[])).await??;
        self.receive_data(recv, &mut file, screenshot, &mut reservation)
            .await?;
        file.flush().await?;
        drop(file);
        let remote_path = path.to_str().context("clipboard path is not UTF-8")?;
        timeout(IDLE, wire::write(send, wire::DONE, remote_path.as_bytes())).await??;
        tokio::spawn(async move {
            // Codex loads the file on submit, which may be later than the paste.
            tokio::time::sleep(RETENTION).await;
            drop(staging);
            drop(reservation);
        });
        Ok(())
    }

    async fn receive_data(
        &self,
        recv: &mut (impl AsyncRead + Unpin),
        file: &mut (impl AsyncWrite + Unpin),
        screenshot: bool,
        reservation: &mut OwnedSemaphorePermit,
    ) -> Result<()> {
        let mut buffer = [0; MAX_PAYLOAD];
        let mut size = 0;
        loop {
            match timeout(IDLE, wire::read(recv, &mut buffer))
                .await
                .context("clipboard upload idle timeout")??
            {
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
                    let units = size.div_ceil(STORAGE_UNIT);
                    if units > reservation.num_permits() {
                        reservation.merge(
                            self.storage
                                .clone()
                                .try_acquire_many_owned((units - reservation.num_permits()) as u32)
                                .context("clipboard storage quota exceeded")?,
                        );
                    }
                    file.write_all(bytes).await?;
                }
                (wire::DONE, []) if !screenshot || size > PNG_SIGNATURE.len() => break,
                _ => bail!("unexpected clipboard upload frame"),
            }
        }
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

    #[test]
    fn startup_reclaims_orphans_only() {
        let runtime = tempfile::tempdir().unwrap();
        let orphan = runtime.path().join("clipboard-a1B2c3");
        fs::create_dir(&orphan).unwrap();
        fs::write(orphan.join("partial"), b"data").unwrap();
        let unrelated = runtime.path().join("clipboard-manual.backup");
        // Keep a differently named directory and a matching symlink intact.
        fs::create_dir(&unrelated).unwrap();
        let link = runtime.path().join("clipboard-AbCdEf");
        std::os::unix::fs::symlink(&unrelated, &link).unwrap();
        let _uploads = ClipboardUploads::new(runtime.path()).unwrap();
        assert!(!orphan.exists());
        assert!(unrelated.is_dir());
        assert!(link.is_symlink());
    }

    #[tokio::test(start_paused = true)]
    async fn upload_timer_resets_after_data_but_expires_on_incomplete_frame() {
        let runtime = tempfile::tempdir().unwrap();
        let clipboard = ClipboardUploads::new(runtime.path()).unwrap();
        let mut reservation = clipboard.storage.clone().try_acquire_owned().unwrap();
        let (mut client, mut server) = tokio::io::duplex(64);
        let mut sink = tokio::io::sink();
        let (result, ()) = tokio::join!(
            clipboard.receive_data(&mut server, &mut sink, false, &mut reservation),
            async {
                tokio::time::sleep(Duration::from_secs(20)).await;
                wire::write(&mut client, wire::DATA, b"x").await.unwrap();
                tokio::time::sleep(Duration::from_secs(20)).await;
                wire::write(&mut client, wire::DONE, &[]).await.unwrap();
            }
        );
        result.unwrap();
        client.write_all(&[wire::DATA, 0]).await.unwrap();
        let error = clipboard
            .receive_data(&mut server, &mut sink, false, &mut reservation)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("idle timeout"));
    }

    #[tokio::test]
    async fn retained_files_release_slots_and_failed_uploads_release_storage() {
        let runtime = tempfile::tempdir().unwrap();
        let mut clipboard = ClipboardUploads::new(runtime.path()).unwrap();
        clipboard.slots = Semaphore::new(1);
        clipboard.storage = Arc::new(Semaphore::new(2));
        let mut frames = Vec::new();
        wire::write(&mut frames, wire::DONE, &[]).await.unwrap();
        let mut sink = tokio::io::sink();
        clipboard
            .receive(Some(b"empty"), &mut sink, &mut frames.as_slice())
            .await
            .unwrap();
        assert_eq!(clipboard.slots.available_permits(), 1);
        assert_eq!(clipboard.storage.available_permits(), 1);

        frames.clear();
        let bytes = vec![0; STORAGE_UNIT + 1];
        for chunk in bytes.chunks(MAX_PAYLOAD) {
            wire::write(&mut frames, wire::DATA, chunk).await.unwrap();
        }
        let error = clipboard
            .receive(Some(b"large"), &mut sink, &mut frames.as_slice())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("quota exceeded"));
        assert_eq!(clipboard.storage.available_permits(), 1);
        assert_eq!(clipboard.slots.available_permits(), 1);
        assert_eq!(fs::read_dir(clipboard.directory.path()).unwrap().count(), 1);
    }

    async fn assert_upload(name: Option<&str>, expected_name: &str, contents: &[u8]) {
        let runtime = tempfile::tempdir().unwrap();
        let clipboard = ClipboardUploads::new(runtime.path()).unwrap();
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

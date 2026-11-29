use std::fs::{self, DirBuilder, File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use nix::fcntl::{Flock, FlockArg};
use nix::unistd::geteuid;
use tokio::net::UnixListener;

pub fn directory() -> Result<PathBuf> {
    let uid = geteuid().as_raw();
    let mut hash = DefaultHasher::new();
    std::env::var_os("ZELLIJ_SOCKET_DIR").hash(&mut hash);
    let path = std::env::temp_dir().join(format!("erhu-{uid}-{:x}", hash.finish()));
    match DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let info = fs::symlink_metadata(&path)?;
    ensure!(
        info.is_dir() && info.uid() == uid && info.permissions().mode() & 0o077 == 0,
        "invalid Erhu runtime directory {}",
        path.display()
    );
    Ok(path)
}

pub fn socket_path() -> Result<PathBuf> {
    Ok(directory()?.join("files.sock"))
}

pub struct Socket {
    pub listener: UnixListener,
    path: PathBuf,
    _lock: Flock<File>,
}

impl Socket {
    pub fn bind() -> Result<Self> {
        let path = socket_path()?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path.with_extension("lock"))?;
        let lock = Flock::lock(lock, FlockArg::LockExclusiveNonblock)
            .map_err(|(_, error)| error)
            .context("another Erhu service owns the file-command socket")?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        let listener =
            UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
        Ok(Self {
            listener,
            path,
            _lock: lock,
        })
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn install_commands(executable: &Path) -> Result<PathBuf> {
    let mut hash = DefaultHasher::new();
    executable.hash(&mut hash);
    let bin = directory()?.join(format!("bin-{:x}", hash.finish()));
    fs::create_dir_all(&bin)?;
    match fs::remove_file(bin.join("erhu-codex")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let executable = executable
        .to_str()
        .context("Erhu executable path is not UTF-8")?;
    let quoted = format!("'{}'", executable.replace('\'', "'\\''"));
    for (name, action) in [
        ("erhu-get", "get"),
        ("erhu-put", "put"),
        ("erhu-wv", "preview"),
    ] {
        use std::io::Write;
        let mut script = tempfile::NamedTempFile::new_in(&bin)?;
        writeln!(script, "#!/bin/sh\nexec {quoted} __file {action} \"$@\"")?;
        script
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
        script.persist(bin.join(name))?;
    }
    Ok(bin)
}

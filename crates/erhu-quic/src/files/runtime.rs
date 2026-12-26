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
    let path = erhu_protocol::native_status::runtime_directory(uid);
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

pub fn normalize_executable(executable: &Path) -> PathBuf {
    if let Some(raw) = executable.to_str()
        && let Some(live) = raw.strip_suffix(" (deleted)")
    {
        let candidate = Path::new(live);
        if candidate.is_file() {
            return candidate.to_path_buf();
        }
    }
    executable.to_path_buf()
}

pub fn install_commands(executable: &Path) -> Result<PathBuf> {
    let executable = normalize_executable(executable);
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
    for (name, args) in [
        ("erhu-get", "__file get"),
        ("erhu-put", "__file put"),
        ("erhu-wv", "__file preview"),
        ("erhu-web", "__web"),
    ] {
        use std::io::Write;
        let mut script = tempfile::NamedTempFile::new_in(&bin)?;
        writeln!(script, "#!/bin/sh\nexec {quoted} {args} \"$@\"")?;
        script
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
        script.persist(bin.join(name))?;
    }
    Ok(bin)
}

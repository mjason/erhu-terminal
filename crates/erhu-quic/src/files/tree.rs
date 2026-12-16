use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::MAX_PAYLOAD;
use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat, readlinkat, renameat};
use nix::sys::stat::{Mode, SFlag, fstatat, mkdirat};
use nix::unistd::{UnlinkatFlags, geteuid, symlinkat, unlinkat};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::wire;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum Node {
    Directory,
    File {
        size: u64,
    },
    Symlink {
        #[serde(with = "wire::byte_string")]
        target: Vec<u8>,
    },
}

#[derive(Serialize, Deserialize)]
struct Entry {
    #[serde(with = "wire::byte_string")]
    path: Vec<u8>,
    #[serde(flatten)]
    node: Node,
}

pub fn relative(bytes: &[u8]) -> Result<&Path> {
    ensure!(
        !bytes.contains(&0)
            && bytes
                .split(|&byte| byte == b'/')
                .all(|part| !part.is_empty() && part != b"." && part != b".."),
        "invalid relative file path"
    );
    Ok(Path::new(OsStr::from_bytes(bytes)))
}

pub fn name(bytes: &[u8]) -> Result<&OsStr> {
    ensure!(!bytes.contains(&b'/'), "invalid download name");
    Ok(relative(bytes)?.as_os_str())
}

pub async fn send(out: &mut (impl AsyncWrite + Unpin), source: &Path) -> Result<()> {
    let (parent, leaf) = match source.file_name() {
        Some(leaf) => (parent_path(source), leaf),
        None => (source, OsStr::new(".")),
    };
    let parent = Arc::new(open_anchor(parent)?);
    let mut pending = vec![(parent, leaf.to_os_string(), PathBuf::new())];
    while let Some((parent, leaf, path)) = pending.pop() {
        let meta = fstatat(&*parent, leaf.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW)
            .with_context(|| format!("read {}", source.join(&path).display()))?;
        let (node, file) = match SFlag::from_bits_truncate(meta.st_mode) & SFlag::S_IFMT {
            SFlag::S_IFDIR => {
                let directory = Arc::new(open_directory(&*parent, &leaf)?);
                for child in names(&directory)? {
                    let relative = path.join(&child);
                    pending.push((directory.clone(), child, relative));
                }
                (Node::Directory, None)
            }
            SFlag::S_IFLNK => {
                let target = readlinkat(&*parent, leaf.as_os_str())?.into_vec();
                (Node::Symlink { target }, None)
            }
            SFlag::S_IFREG => {
                let file: File = openat(
                    &*parent,
                    leaf.as_os_str(),
                    OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )?
                .into();
                let metadata = file.metadata()?;
                ensure!(metadata.is_file(), "source is no longer a regular file");
                (
                    Node::File {
                        size: metadata.len(),
                    },
                    Some(file),
                )
            }
            _ => bail!(
                "cannot transfer special file {}",
                source.join(&path).display()
            ),
        };
        let entry = Entry {
            path: path.as_os_str().as_bytes().to_vec(),
            node,
        };
        wire::send_json(out, wire::ENTRY, &entry).await?;
        if let (Node::File { size }, Some(file)) = (entry.node, file) {
            send_bytes(out, &mut tokio::fs::File::from_std(file), size).await?;
        }
    }
    wire::write(out, wire::DONE, &[]).await
}

fn parent_path(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(super) fn directory_handle_flags() -> OFlag {
    #[cfg(target_os = "linux")]
    let access = OFlag::O_PATH;
    #[cfg(target_os = "macos")]
    let access = OFlag::O_SEARCH;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let access = OFlag::O_RDONLY;
    access | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC
}

pub(super) fn open_anchor(path: &Path) -> Result<File> {
    Ok(open(path, directory_handle_flags(), Mode::empty())?.into())
}

pub(crate) fn open_directory(parent: impl AsFd, leaf: &OsStr) -> Result<File> {
    Ok(openat(
        parent,
        leaf,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

pub(crate) fn names(directory: &File) -> Result<Vec<OsString>> {
    let mut dir = Dir::from_fd(directory.try_clone()?.into())?;
    let mut names = Vec::new();
    for entry in dir.iter() {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(OsString::from_vec(name.to_vec()));
        }
    }
    Ok(names)
}

pub async fn send_bytes(
    out: &mut (impl AsyncWrite + Unpin),
    input: &mut (impl AsyncRead + Unpin),
    size: u64,
) -> Result<()> {
    let mut input = input.take(size);
    let mut buffer = [0; MAX_PAYLOAD];
    while input.limit() != 0 {
        let n = input.read(&mut buffer).await?;
        ensure!(n != 0, "source ended before the advertised size");
        wire::write(out, wire::DATA, &buffer[..n]).await?;
    }
    Ok(())
}

pub async fn write_bytes(
    input: &mut (impl AsyncRead + Unpin),
    out: &mut (impl AsyncWrite + Unpin),
    mut size: u64,
) -> Result<()> {
    let mut buffer = [0; MAX_PAYLOAD];
    while size != 0 {
        let (kind, bytes) = wire::read(input, &mut buffer).await?;
        ensure!(
            kind == wire::DATA && !bytes.is_empty() && bytes.len() as u64 <= size,
            "invalid file data frame"
        );
        out.write_all(bytes).await?;
        size -= bytes.len() as u64;
    }
    Ok(())
}

pub async fn receive(
    input: &mut (impl AsyncRead + Unpin),
    destination: &Path,
    overwrite: bool,
) -> Result<()> {
    let name = destination
        .file_name()
        .context("upload target must have a file name")?;
    let stage = Staging::new(open_anchor(parent_path(destination))?)?;
    let mut root_is_dir = None;
    let mut buffer = [0; MAX_PAYLOAD];
    loop {
        let (kind, payload) = wire::read(input, &mut buffer).await?;
        if kind == wire::DONE && payload.is_empty() {
            break;
        }
        ensure!(kind == wire::ENTRY, "expected file entry");
        let entry: Entry = serde_json::from_slice(payload)?;
        let relative = if entry.path.is_empty() {
            ensure!(root_is_dir.is_none(), "duplicate root entry");
            root_is_dir = Some(matches!(entry.node, Node::Directory));
            PathBuf::from("payload")
        } else {
            ensure!(
                root_is_dir == Some(true),
                "file entry has no directory parent"
            );
            Path::new("payload").join(relative(&entry.path)?)
        };
        let mut directory = stage.directory.try_clone()?;
        for part in parent_path(&relative).iter() {
            if part != "." {
                directory = open_directory(&directory, part)?;
            }
        }
        let target = relative.file_name().expect("relative entry has a name");
        match entry.node {
            Node::Directory => mkdirat(&directory, target, Mode::from_bits_truncate(0o777))?,
            Node::Symlink { target: link } => {
                symlinkat(OsStr::from_bytes(&link), &directory, target)?;
            }
            Node::File { size } => {
                let fd = openat(
                    &directory,
                    target,
                    OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
                    Mode::from_bits_truncate(0o666),
                )?;
                let mut file = tokio::fs::File::from_std(fd.into());
                write_bytes(input, &mut file, size).await?;
                file.sync_all().await?;
            }
        }
    }
    let directory = root_is_dir.context("empty file transfer")?;
    if overwrite && !directory {
        renameat(&stage.directory, "payload", &stage.parent, name)?;
    } else {
        install_without_overwrite(&stage.directory, &stage.parent, name)
            .with_context(|| format!("install {}", destination.display()))?;
    }
    Ok(())
}

struct Staging {
    parent: File,
    directory: File,
    name: String,
}

impl Staging {
    fn new(parent: File) -> Result<Self> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("{error}"))?;
        use std::fmt::Write as _;
        let mut name = ".erhu-transfer-".to_owned();
        for byte in random {
            write!(name, "{byte:02x}")?;
        }
        mkdirat(&parent, name.as_str(), Mode::S_IRWXU)?;
        let directory = match open_directory(&parent, OsStr::new(&name)) {
            Ok(directory) => directory,
            Err(error) => {
                let _ = unlinkat(&parent, name.as_str(), UnlinkatFlags::RemoveDir);
                return Err(error);
            }
        };
        let meta = directory.metadata()?;
        ensure!(
            meta.uid() == geteuid().as_raw() && meta.mode() & 0o077 == 0,
            "staging directory must be private"
        );
        Ok(Self {
            parent,
            directory,
            name,
        })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Walk the held directory rather than resolving paths in the recipient's parent again.
        let _ = remove_entries(&self.directory);
        let _ = unlinkat(&self.parent, self.name.as_str(), UnlinkatFlags::RemoveDir);
    }
}

fn remove_entries(directory: &File) -> Result<()> {
    for leaf in names(directory)? {
        match unlinkat(directory, leaf.as_os_str(), UnlinkatFlags::NoRemoveDir) {
            Ok(()) => {}
            Err(Errno::EISDIR | Errno::EPERM) => {
                let child = open_directory(directory, &leaf)?;
                remove_entries(&child)?;
                unlinkat(directory, leaf.as_os_str(), UnlinkatFlags::RemoveDir)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn stage_copy(
    parent: File,
    name: &OsStr,
    build: impl FnOnce(&File, &OsStr) -> Result<()>,
) -> Result<()> {
    let stage = Staging::new(parent)?;
    build(&stage.directory, OsStr::new("payload"))?;
    install_without_overwrite(&stage.directory, &stage.parent, name)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_exclusive(
    source: &File,
    old: &OsStr,
    destination: &File,
    name: &OsStr,
) -> Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};
    renameat_with(source, old, destination, name, RenameFlags::NOREPLACE)?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn rename_exclusive(_: &File, _: &OsStr, _: &File, _: &OsStr) -> Result<()> {
    bail!("当前平台不支持安全移动")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn install_without_overwrite(source: &File, destination: &File, name: &OsStr) -> Result<()> {
    rename_exclusive(source, OsStr::new("payload"), destination, name)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn install_without_overwrite(source: &File, destination: &File, name: &OsStr) -> Result<()> {
    Ok(nix::unistd::linkat(
        source,
        "payload",
        destination,
        name,
        AtFlags::empty(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn incoming_link_cannot_be_used_as_a_directory_and_staging_is_removed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside)?;
        let mut frames = Vec::new();
        for (path, node) in [
            (b"".to_vec(), Node::Directory),
            (
                b"link".to_vec(),
                Node::Symlink {
                    target: outside.as_os_str().as_bytes().to_vec(),
                },
            ),
            (b"link/leak".to_vec(), Node::File { size: 0 }),
        ] {
            wire::send_json(&mut frames, wire::ENTRY, &Entry { path, node }).await?;
        }
        let target = temp.path().join("target");
        assert!(
            receive(&mut frames.as_slice(), &target, false)
                .await
                .is_err()
        );
        assert!(!target.exists());
        assert!(!outside.join("leak").exists());
        assert_eq!(std::fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }
}

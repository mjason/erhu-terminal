use super::Request;
use crate::files::{self, names, open_directory};
use anyhow::{Context, Result, bail, ensure};
use nix::{
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat, readlinkat},
    sys::stat::{Mode, SFlag, fstatat, mkdirat},
    unistd::{UnlinkatFlags, symlinkat, unlinkat},
};
use std::{
    ffi::OsStr,
    fs::File,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

type Identity = (u64, u64);

fn identity(dir: &File) -> Result<Identity> {
    let meta = dir.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

// Hold each parent by descriptor. Check the source inode too, since alternate
// spellings on case-insensitive volumes can bypass a lexical prefix check.
fn parent_at<'a>(
    root: &Path,
    path: &'a str,
    forbidden: Option<Identity>,
) -> Result<(File, &'a OsStr)> {
    let relative = files::relative(path.as_bytes())?;
    ensure!(
        relative.iter().all(|n| !n.eq_ignore_ascii_case(".git")),
        "不能操作 .git"
    );
    let mut parent = File::open("/")?;
    for component in root
        .strip_prefix("/")?
        .iter()
        .chain(relative.parent().context("无效路径")?.iter())
    {
        parent = open_directory(&parent, component)?;
        if let Some(id) = forbidden {
            ensure!(identity(&parent)? != id, "不能将文件夹放入自身或子目录");
        }
    }
    Ok((parent, relative.file_name().context("无效路径")?))
}

fn kind(dir: &File, name: &OsStr) -> nix::Result<SFlag> {
    let meta = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    Ok(SFlag::from_bits_truncate(meta.st_mode) & SFlag::S_IFMT)
}

fn new_file(parent: &File, name: &OsStr, mode: Mode) -> Result<File> {
    Ok(openat(
        parent,
        name,
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        mode,
    )?
    .into())
}

pub(super) fn apply(root: &Path, q: &Request) -> Result<()> {
    let directory = q.dir.context("未指定文件类型")?;
    let (parent, leaf) = parent_at(root, &q.path, None)?;
    if q.op == "create" {
        if directory {
            mkdirat(&parent, leaf, Mode::from_bits_truncate(0o777))?;
        } else {
            new_file(&parent, leaf, Mode::from_bits_truncate(0o666))?;
        }
        return Ok(());
    }
    let expected = if directory {
        SFlag::S_IFDIR
    } else {
        SFlag::S_IFREG
    };
    ensure!(kind(&parent, leaf)? == expected, "类型已变化，请刷新后重试");
    let device = parent.metadata()?.dev();
    let source = directory
        .then(|| open_directory(&parent, leaf))
        .transpose()?;
    if q.op == "delete" {
        if let Some(dir) = source {
            walk(&dir, device, 0, Walk::Check)?;
            walk(&dir, device, 0, Walk::Delete)?;
            unlinkat(&parent, leaf, UnlinkatFlags::RemoveDir)?;
        } else {
            unlinkat(&parent, leaf, UnlinkatFlags::NoRemoveDir)?;
        }
        return Ok(());
    }
    let (dest, name) = parent_at(
        root,
        &q.destination,
        source.as_ref().map(identity).transpose()?,
    )?;
    // Avoid staging a potentially large copy on known conflicts. The final
    // install still has to reject races atomically.
    match kind(&dest, name) {
        Ok(_) => bail!("目标已存在，请使用其他名称"),
        Err(Errno::ENOENT) => (),
        Err(error) => return Err(error.into()),
    }
    match q.op.as_str() {
        "move" => {
            if let Some(dir) = source {
                walk(&dir, device, 0, Walk::Check)?;
            }
            files::rename_exclusive(&parent, leaf, &dest, name)
        }
        "copy" => files::stage_copy(dest, name, |stage, payload| {
            if let Some(dir) = source {
                let target = new_directory(stage, payload, &dir)?;
                walk(&dir, device, 0, Walk::Copy(&target))
            } else {
                copy_file(&parent, leaf, stage, payload)
            }
        }),
        _ => bail!("未知操作"),
    }
}

fn new_directory(parent: &File, name: &OsStr, source: &File) -> Result<File> {
    let mode = (source.metadata()?.mode() & 0o777) | 0o700;
    mkdirat(parent, name, Mode::from_bits_truncate(mode as _))?;
    open_directory(parent, name)
}

fn copy_file(parent: &File, leaf: &OsStr, dest: &File, name: &OsStr) -> Result<()> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let mut input = File::from(openat(parent, leaf, flags, Mode::empty())?);
    let meta = input.metadata()?;
    ensure!(meta.is_file(), "只能复制普通文件");
    let mut output = new_file(
        dest,
        name,
        Mode::from_bits_truncate((meta.mode() & 0o777) as _),
    )?;
    std::io::copy(&mut input, &mut output)?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Walk<'a> {
    Check,
    Delete,
    Copy(&'a File),
}

fn walk(dir: &File, device: u64, depth: usize, action: Walk<'_>) -> Result<()> {
    ensure!(depth < 256, "目录层级过深");
    ensure!(dir.metadata()?.dev() == device, "不能跨文件系统遍历");
    for name in names(dir)? {
        let leaf = name.as_os_str();
        ensure!(
            !leaf.eq_ignore_ascii_case(".git"),
            "目录包含 .git，无法操作"
        );
        match (kind(dir, leaf)?, action) {
            (SFlag::S_IFDIR, _) => {
                let child = open_directory(dir, leaf)?;
                if let Walk::Copy(dest) = action {
                    let target = new_directory(dest, leaf, &child)?;
                    walk(&child, device, depth + 1, Walk::Copy(&target))?;
                } else {
                    walk(&child, device, depth + 1, action)?;
                    if matches!(action, Walk::Delete) {
                        unlinkat(dir, leaf, UnlinkatFlags::RemoveDir)?;
                    }
                }
            }
            (_, Walk::Check) => (),
            (_, Walk::Delete) => unlinkat(dir, leaf, UnlinkatFlags::NoRemoveDir)?,
            (SFlag::S_IFREG, Walk::Copy(dest)) => copy_file(dir, leaf, dest, leaf)?,
            (SFlag::S_IFLNK, Walk::Copy(dest)) => {
                let link = readlinkat(dir, leaf)?;
                symlinkat(OsStr::from_bytes(link.as_bytes()), dest, leaf)?;
            }
            (_, Walk::Copy(_)) => bail!("目录包含不支持复制的特殊文件"),
        }
    }
    Ok(())
}

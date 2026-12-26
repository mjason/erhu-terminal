use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use quinn::{RecvStream, SendStream};
use serde_json::json;

use crate::files::wire;

pub async fn run(root: &Path, send: &mut SendStream, recv: &mut RecvStream) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        match linux::InotifyWatcher::open(root) {
            Ok(watcher) => return linux::run_watcher(watcher, send, recv).await,
            Err(_) => {
                // Fall back to lightweight stat polling when inotify instances are exhausted.
            }
        }
    }
    run_poll_fallback(root, send, recv).await
}

async fn run_poll_fallback(
    root: &Path,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Result<()> {
    wire::write(send, wire::ACCEPT, &[]).await?;
    let mut prev = snapshot_signature(root);
    let mut tick = tokio::time::interval(Duration::from_millis(1200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut client_buf = [0u8; 32];

    loop {
        tokio::select! {
            read = recv.read(&mut client_buf) => {
                match read {
                    Ok(None) | Ok(Some(0)) | Err(_) => break,
                    Ok(Some(_)) => {}
                }
            }
            _ = tick.tick() => {
                let root_owned = root.to_path_buf();
                let next = tokio::task::spawn_blocking(move || snapshot_signature(&root_owned)).await?;
                let files_changed = next.0 != prev.0;
                let git_changed = next.1 != prev.1;
                if files_changed || git_changed {
                    prev = next;
                    let body = serde_json::to_vec(&json!({
                        "files": files_changed,
                        "git": git_changed,
                        "overflow": true,
                        "paths": [],
                    }))?;
                    wire::write(send, wire::DATA, &body).await?;
                }
            }
        }
    }
    Ok(())
}

fn snapshot_signature(root: &Path) -> (u64, u64) {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let mut files_hash = DefaultHasher::new();
    let mut git_hash = DefaultHasher::new();

    if let Some(git_dir) = resolve_git_dir(root) {
        for rel in ["HEAD", "index", "packed-refs", "MERGE_HEAD", "REBASE_HEAD"] {
            let p = git_dir.join(rel);
            if let Ok(meta) = fs::metadata(&p) {
                rel.hash(&mut git_hash);
                meta.len().hash(&mut git_hash);
                if let Ok(modified) = meta.modified() {
                    modified.hash(&mut git_hash);
                }
            }
        }
        if let Ok(head) = fs::read_to_string(git_dir.join("HEAD")) {
            head.hash(&mut git_hash);
            if let Some(ref_path) = head.trim().strip_prefix("ref: ")
                && let Ok(ref_val) = fs::read_to_string(git_dir.join(ref_path.trim()))
            {
                ref_val.hash(&mut git_hash);
            }
        }
    }

    // Walk up to 2048 entries skipping heavy ignored directories.
    let mut visited = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 2048 {
                break;
            }
            let name = entry.file_name();
            if should_skip_dir(&name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            name.hash(&mut files_hash);
            meta.len().hash(&mut files_hash);
            if let Ok(modified) = meta.modified() {
                modified.hash(&mut files_hash);
            }
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
        if visited > 2048 {
            break;
        }
    }

    (files_hash.finish(), git_hash.finish())
}

fn should_skip_dir(name: &std::ffi::OsStr) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    s.eq_ignore_ascii_case(".git")
        || matches!(
            s,
            "node_modules"
                | "target"
                | ".next"
                | "dist"
                | "build"
                | ".venv"
                | "__pycache__"
                | ".cache"
                | ".turbo"
                | ".svelte-kit"
                | ".parcel-cache"
                | ".direnv"
                | "DerivedData"
        )
}

fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file() {
        let text = fs::read_to_string(&dot_git).ok()?;
        let raw = text.trim().strip_prefix("gitdir:")?.trim();
        let path = Path::new(raw);
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        if resolved.is_dir() {
            return Some(resolved);
        }
    }
    None
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{BTreeSet, HashMap};
    use std::ffi::{CStr, CString, OsStr};
    use std::fs;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result};
    use nix::libc;
    use quinn::{RecvStream, SendStream};
    use serde_json::json;
    use tokio::io::unix::AsyncFd;

    use super::{resolve_git_dir, should_skip_dir};
    use crate::files::wire;

    const MAX_WATCHES: usize = 4096;
    const MAX_PATHS_PER_BATCH: usize = 64;
    const DEBOUNCE: Duration = Duration::from_millis(75);
    const MAX_FLUSH_DELAY: Duration = Duration::from_millis(250);

    const WORKSPACE_MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MODIFY
        | libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_ATTRIB
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;

    const GIT_MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM;

    #[derive(Clone)]
    enum WatchKind {
        Workspace(PathBuf),
        Git,
    }

    pub(super) struct InotifyWatcher {
        fd: OwnedFd,
        state: WatchState,
    }

    struct WatchState {
        root: PathBuf,
        watches: HashMap<i32, WatchKind>,
        overflow: bool,
    }

    impl InotifyWatcher {
        pub(super) fn open(root: &Path) -> Result<Self> {
            let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if raw < 0 {
                return Err(io::Error::last_os_error()).context("创建 inotify 实例失败");
            }
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let mut state = WatchState {
                root: root.to_path_buf(),
                watches: HashMap::new(),
                overflow: false,
            };
            state.add_tree(fd.as_raw_fd(), root);
            state.add_shallow_git(fd.as_raw_fd(), root);
            Ok(Self { fd, state })
        }
    }

    impl WatchState {
        fn add_watch(&mut self, raw_fd: i32, dir: &Path, mask: u32, kind: WatchKind) {
            if self.watches.len() >= MAX_WATCHES {
                self.overflow = true;
                return;
            }
            let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
                return;
            };
            let wd = unsafe { libc::inotify_add_watch(raw_fd, cpath.as_ptr(), mask) };
            if wd >= 0 {
                self.watches.insert(wd, kind);
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOSPC) {
                    self.overflow = true;
                }
            }
        }

        fn add_tree(&mut self, raw_fd: i32, start: &Path) {
            let mut stack = vec![start.to_path_buf()];
            while let Some(dir) = stack.pop() {
                if self.watches.len() >= MAX_WATCHES {
                    self.overflow = true;
                    break;
                }
                self.add_watch(
                    raw_fd,
                    &dir,
                    WORKSPACE_MASK,
                    WatchKind::Workspace(dir.clone()),
                );
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if !ft.is_dir() {
                        continue;
                    }
                    let name = entry.file_name();
                    if should_skip_dir(&name) {
                        continue;
                    }
                    stack.push(entry.path());
                }
            }
        }

        fn add_shallow_git(&mut self, raw_fd: i32, root: &Path) {
            let Some(git_dir) = resolve_git_dir(root) else {
                return;
            };
            for sub in [
                git_dir.clone(),
                git_dir.join("refs"),
                git_dir.join("refs/heads"),
                git_dir.join("logs"),
            ] {
                if sub.is_dir() {
                    self.add_watch(raw_fd, &sub, GIT_MASK, WatchKind::Git);
                }
            }
        }

        fn drain_raw(&mut self, raw_fd: i32, batch: &mut Batch) -> io::Result<()> {
            let mut buf = [0u8; 8192];
            loop {
                let n = unsafe { libc::read(raw_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::WouldBlock {
                        return Ok(());
                    }
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if n == 0 {
                    return Ok(());
                }
                let bytes = &buf[..n as usize];
                let mut offset = 0usize;
                let hdr_size = std::mem::size_of::<libc::inotify_event>();
                while offset + hdr_size <= bytes.len() {
                    let ev = unsafe {
                        std::ptr::read_unaligned(
                            bytes.as_ptr().add(offset).cast::<libc::inotify_event>(),
                        )
                    };
                    let name_start = offset + hdr_size;
                    let name_end = (name_start + ev.len as usize).min(bytes.len());
                    offset = name_end;

                    if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                        batch.overflow = true;
                        batch.files = true;
                        batch.git = true;
                        continue;
                    }
                    if ev.mask & libc::IN_IGNORED != 0 {
                        self.watches.remove(&ev.wd);
                        continue;
                    }
                    let name = if name_start < name_end {
                        let slice = &bytes[name_start..name_end];
                        let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                        CStr::from_bytes_with_nul(&bytes[name_start..=name_start + nul])
                            .ok()
                            .map(|c| OsStr::from_bytes(c.to_bytes()))
                    } else {
                        None
                    };
                    let Some(kind) = self.watches.get(&ev.wd).cloned() else {
                        continue;
                    };
                    match kind {
                        WatchKind::Git => {
                            if let Some(name) = name
                                && is_interesting_git_entry(name)
                            {
                                batch.git = true;
                            }
                        }
                        WatchKind::Workspace(dir) => {
                            if let Some(name) = name {
                                if should_skip_dir(name) || is_noise_file(name) {
                                    continue;
                                }
                                let full = dir.join(name);
                                if ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
                                    && ev.mask & libc::IN_ISDIR != 0
                                {
                                    self.add_tree(raw_fd, &full);
                                }
                                if let Ok(rel) = full.strip_prefix(&self.root)
                                    && let Some(text) = rel.to_str()
                                {
                                    batch.record_path(text);
                                }
                            }
                            batch.files = true;
                        }
                    }
                }
            }
        }
    }

    #[derive(Default)]
    struct Batch {
        files: bool,
        git: bool,
        overflow: bool,
        paths: BTreeSet<String>,
        first_event: Option<Instant>,
    }

    impl Batch {
        fn is_empty(&self) -> bool {
            !self.files && !self.git && !self.overflow
        }

        fn record_path(&mut self, path: &str) {
            if self.paths.len() < MAX_PATHS_PER_BATCH {
                self.paths.insert(path.to_owned());
            } else {
                self.overflow = true;
            }
        }

        fn mark_time(&mut self, now: Instant) {
            if self.first_event.is_none() && !self.is_empty() {
                self.first_event = Some(now);
            }
        }

        fn take_json(&mut self) -> Vec<u8> {
            let paths: Vec<_> = std::mem::take(&mut self.paths).into_iter().collect();
            let payload = json!({
                "files": self.files,
                "git": self.git,
                "overflow": self.overflow,
                "paths": paths,
            });
            self.files = false;
            self.git = false;
            self.overflow = false;
            self.first_event = None;
            serde_json::to_vec(&payload).unwrap_or_default()
        }
    }

    pub(super) async fn run_watcher(
        watcher: InotifyWatcher,
        send: &mut SendStream,
        recv: &mut RecvStream,
    ) -> Result<()> {
        let InotifyWatcher { fd, mut state } = watcher;
        let initial_overflow = state.overflow;
        // The descriptor remains open and unchanged while owned by AsyncFd.
        let async_fd = unsafe { AsyncFd::register(fd) }.context("注册 inotify 异步监听失败")?;
        wire::write(send, wire::ACCEPT, &[]).await?;

        let mut batch = Batch {
            overflow: initial_overflow,
            ..Default::default()
        };
        if batch.overflow {
            let body = batch.take_json();
            wire::write(send, wire::DATA, &body).await?;
        }

        let mut client_buf = [0u8; 32];
        let mut flush_at: Option<tokio::time::Instant> = None;

        loop {
            tokio::select! {
                read = recv.read(&mut client_buf) => {
                    match read {
                        Ok(None) | Ok(Some(0)) | Err(_) => break,
                        Ok(Some(_)) => {}
                    }
                }
                guard = async_fd.readable() => {
                    let mut guard = guard?;
                    guard.clear_ready();
                    drop(guard);
                    state.drain_raw(async_fd.as_raw_fd(), &mut batch)?;
                    if !batch.is_empty() {
                        let now = Instant::now();
                        batch.mark_time(now);
                        let max_deadline = batch.first_event.unwrap_or(now) + MAX_FLUSH_DELAY;
                        let target = (now + DEBOUNCE).min(max_deadline);
                        flush_at = Some(tokio::time::Instant::from_std(target));
                    }
                }
                _ = async {
                    if let Some(deadline) = flush_at {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    flush_at = None;
                    if !batch.is_empty() {
                        let body = batch.take_json();
                        wire::write(send, wire::DATA, &body).await?;
                    }
                }
            }
        }
        Ok(())
    }

    fn is_noise_file(name: &OsStr) -> bool {
        let Some(s) = name.to_str() else {
            return false;
        };
        s.starts_with(".erhux-") || s.ends_with(".swp") || s.ends_with(".swx") || s.ends_with('~')
    }

    fn is_interesting_git_entry(name: &OsStr) -> bool {
        let Some(s) = name.to_str() else {
            return false;
        };
        if s.ends_with(".lock") {
            return false;
        }
        matches!(
            s,
            "HEAD" | "index" | "MERGE_HEAD" | "REBASE_HEAD" | "CHERRY_PICK_HEAD" | "packed-refs"
        ) || !s.starts_with('.')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_signature_detects_workspace_and_ignores_node_modules() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("node_modules"))?;
        let s1 = snapshot_signature(&root);
        fs::write(root.join("node_modules/ignored.js"), "x")?;
        let s2 = snapshot_signature(&root);
        assert_eq!(s1.0, s2.0);
        fs::write(root.join("hello.rs"), "fn main() {}")?;
        let s3 = snapshot_signature(&root);
        assert_ne!(s2.0, s3.0);
        Ok(())
    }
}

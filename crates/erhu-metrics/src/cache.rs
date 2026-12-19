use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};

use crate::{CpuSampler, Snapshot, sample_cpu};

const INTERVAL: Duration = Duration::from_secs(1);
const MAX_AGE: u64 = 4;

pub fn run_worker(server_pid: i32) -> Result<()> {
    ensure!(server_pid > 0, "invalid metrics owner PID");
    let dir = directory()?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .truncate(false)
        .open(dir.join("sampler.lock"))?;
    // SAFETY: lock owns a valid file descriptor. Dropping it releases the lock.
    if unsafe {
        libc::flock(
            std::os::fd::AsRawFd::as_raw_fd(&lock),
            libc::LOCK_EX | libc::LOCK_NB,
        )
    } != 0
    {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::WouldBlock {
            Ok(())
        } else {
            Err(error.into())
        };
    }
    if !is_alive(server_pid) {
        return Ok(());
    }
    let mut cpu = CpuSampler::default();
    let mut snapshot = Snapshot::default();
    #[cfg(target_os = "linux")]
    let gpu = crate::nvidia::start(INTERVAL).ok();
    #[cfg(target_os = "linux")]
    let mut last_gpu = None;
    while is_alive(server_pid) {
        let started = Instant::now();
        sample_cpu(&mut snapshot, &mut cpu);
        #[cfg(target_os = "linux")]
        if let Some(gpu) = &gpu {
            if let Some(latest) = gpu.try_iter().last() {
                last_gpu = Some(started);
                snapshot.gpus = latest;
            } else if last_gpu.is_some_and(|last| last.elapsed().as_secs() > MAX_AGE) {
                snapshot.gpus.clear();
            }
        }
        publish(&dir, &snapshot)?;
        thread::sleep(INTERVAL.saturating_sub(started.elapsed()));
    }
    Ok(())
}

fn is_alive(pid: i32) -> bool {
    // SAFETY: a positive PID and signal zero only check for a process.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn path() -> PathBuf {
    // Zellij mounts the Erhu distribution's temporary directory as /tmp in WASI.
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir()
        .join(format!("erhu-{uid}"))
        .join("metrics")
}

fn directory() -> Result<PathBuf> {
    let dir = path();
    let parent = dir.parent().expect("metrics path has a parent directory");
    for path in [parent, dir.as_path()] {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
            "unsafe metrics directory {}",
            path.display(),
        );
    }
    Ok(dir)
}

fn publish(dir: &Path, snapshot: &Snapshot) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    // The WASI status bar only reads the two bounded header lines.
    writeln!(file, "{}\n{}", now(), snapshot.summary())?;
    serde_json::to_writer(file.as_file_mut(), snapshot)?;
    file.persist(dir.join("snapshot"))?;
    Ok(())
}

fn open_snapshot() -> Option<fs::File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory().ok()?.join("snapshot"))
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

fn sample() -> Option<(u64, Snapshot)> {
    let mut text = String::new();
    open_snapshot()?
        .take(256 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    let mut parts = text.splitn(3, '\n');
    let sampled = parts.next()?;
    if !is_fresh(sampled) {
        return None;
    }
    parts.next()?;
    Some((
        sampled.parse().ok()?,
        serde_json::from_str(parts.next()?).ok()?,
    ))
}

pub fn read() -> Option<Snapshot> {
    sample().map(|(_, snapshot)| snapshot)
}

/// Re-serialize typed fields only. Never forward arbitrary cache contents.
pub fn status_detail(limit: usize) -> Option<Vec<u8>> {
    let (sampled, snapshot) = sample()?;
    encode_detail(sampled, snapshot, limit)
}

fn encode_detail(sampled: u64, snapshot: Snapshot, limit: usize) -> Option<Vec<u8>> {
    #[derive(serde::Serialize)]
    struct Detail {
        sampled: u64,
        #[serde(flatten)]
        snapshot: Snapshot,
    }
    let mut detail = Detail { sampled, snapshot };
    let mut bytes = serde_json::to_vec(&detail).ok()?;
    // Preserve totals and device details on very large hosts.
    if bytes.len() > limit {
        detail.snapshot.cores.clear();
        bytes = serde_json::to_vec(&detail).ok()?;
    }
    (bytes.len() <= limit).then_some(bytes)
}

/// The same bounded host summary displayed by the embedded status bar.
pub fn status_summary() -> Option<String> {
    let file = open_snapshot()?;
    let mut lines = BufReader::new(file.take(256)).lines();
    if !is_fresh(&lines.next()?.ok()?) {
        return None;
    }
    let summary = lines.next()?.ok()?;
    (!summary.is_empty()
        && summary
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '·' | '%' | '/' | '.')))
    .then_some(summary)
}

fn is_fresh(sampled: &str) -> bool {
    sampled
        .parse::<u64>()
        .ok()
        .and_then(|sampled| now().checked_sub(sampled))
        .is_some_and(|age| age <= MAX_AGE)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_detail_omits_only_cores_or_fails_closed() {
        let snapshot = || Snapshot {
            cpu: Some(42),
            cores: (0..4096).map(|id| (id, Some(75))).collect(),
            gpus: vec![crate::Gpu {
                name: "GB10".into(),
                utilization: Some(81),
                memory: None,
                unified_memory: true,
            }],
            ..Snapshot::default()
        };
        let bytes = encode_detail(123, snapshot(), 16384 - 4).unwrap();
        let detail: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(detail["sampled"], 123);
        assert_eq!(detail["cpu"], 42);
        assert_eq!(detail["cores"], serde_json::json!([]));
        assert_eq!(detail["gpus"][0]["utilization"], 81);
        assert!(encode_detail(123, snapshot(), bytes.len()).is_some());
        assert!(encode_detail(123, snapshot(), bytes.len() - 1).is_none());
    }
}

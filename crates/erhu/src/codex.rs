use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use erhu_quic::codex::{LocalCommand, local_request};

const HELP: &str = "Usage: erhu-codex [-C DIR]
       erhu-codex resume THREAD_ID
       erhu-codex server {start|stop|status}";

pub fn run(mut args: impl Iterator<Item = OsString>) -> Result<i32> {
    let first = args.next();
    let path = std::env::var_os("PATH");
    let find = || find_codex(path.as_deref());
    let command = match first.as_deref().and_then(OsStr::to_str) {
        Some("-h" | "--help") if args.next().is_none() => {
            println!("{HELP}");
            return Ok(0);
        }
        Some("server") => {
            let action = args.next();
            if args.next().is_some() {
                bail!("{HELP}");
            }
            match action.as_deref().and_then(OsStr::to_str) {
                Some("start") => LocalCommand::Start {
                    executable: find()?,
                    path,
                },
                Some("stop") => LocalCommand::Stop,
                Some("status") => LocalCommand::Status,
                _ => bail!("{HELP}"),
            }
        }
        Some("resume") => {
            let thread = args
                .next()
                .and_then(|id| id.into_string().ok())
                .filter(|id| !id.is_empty())
                .context("expected a Codex thread ID")?;
            if args.next().is_some() {
                bail!("{HELP}");
            }
            LocalCommand::Open {
                executable: find()?,
                path,
                cwd: std::env::current_dir()?,
                thread: Some(thread),
            }
        }
        None if first.is_none() => LocalCommand::Open {
            executable: find()?,
            path,
            cwd: std::env::current_dir()?,
            thread: None,
        },
        Some("-C" | "--cd") => {
            let cwd = args
                .next()
                .map(PathBuf::from)
                .context("expected a project directory")?;
            if args.next().is_some() {
                bail!("{HELP}");
            }
            LocalCommand::Open {
                executable: find()?,
                path,
                cwd: std::path::absolute(cwd)?,
                thread: None,
            }
        }
        _ => bail!("{HELP}"),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (reply, lease) = runtime.block_on(local_request(&command))?;
    if let LocalCommand::Open {
        executable,
        cwd,
        thread,
        ..
    } = command
    {
        let socket = reply.socket.context("missing Codex socket")?;
        let endpoint = format!(
            "unix://{}",
            socket.to_str().context("Codex socket path must be UTF-8")?
        );
        let mut native = std::process::Command::new(executable);
        match thread {
            Some(thread) => {
                native
                    .arg("resume")
                    .arg("--remote")
                    .arg(endpoint)
                    .arg("--")
                    .arg(thread);
            }
            None => {
                native.arg("--remote").arg(endpoint).arg("-C").arg(cwd);
            }
        }
        let status = native.status().context("launch the native Codex TUI")?;
        drop(lease);
        return Ok(status.code().unwrap_or(1));
    }
    if let Some(pid) = reply.pid {
        let version = reply
            .server_version
            .as_deref()
            .unwrap_or("version unavailable");
        println!(
            "Codex App Server running (PID {pid}, {} active controllers, {version})",
            reply.controllers
        );
    } else {
        println!("Codex App Server stopped");
    }
    Ok(0)
}

pub fn inspect() -> Result<i32> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (reply, _) = runtime.block_on(local_request(&LocalCommand::Inspect))?;
    serde_json::to_writer(std::io::stdout().lock(), &reply)?;
    Ok(0)
}

fn find_codex(path: Option<&OsStr>) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let candidates = std::env::var_os("ERHU_CODEX_BIN")
        .map(|path| vec![PathBuf::from(path)])
        .unwrap_or_else(|| {
            std::env::split_paths(path.unwrap_or_default())
                .map(|dir| dir.join("codex"))
                .collect()
        });
    for candidate in candidates {
        if let Ok(metadata) = candidate.metadata()
            && metadata.is_file()
            && metadata.permissions().mode() & 0o111 != 0
        {
            return Ok(std::path::absolute(candidate)?);
        }
    }
    bail!("Codex CLI not found; install it or set ERHU_CODEX_BIN")
}

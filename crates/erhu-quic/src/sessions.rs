use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use erhu_protocol::{MAIN_SESSION, REMOTE_CLIPBOARD_ENV, validate_name};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::{interval, timeout};

use crate::TERMINAL_TYPE;

pub type RunningSessions = fn() -> Result<Vec<String>>;

#[derive(Debug, Deserialize, Serialize)]
pub struct SessionList {
    pub default: String,
    pub sessions: Vec<String>,
}

pub async fn list(running: RunningSessions) -> Result<SessionList> {
    let mut sessions = tokio::task::spawn_blocking(running).await??;
    sessions.retain(|name| validate_name(name).is_ok());
    sessions.sort_unstable();
    sessions.dedup();
    Ok(SessionList {
        default: MAIN_SESSION.to_owned(),
        sessions,
    })
}

/// Both the detached main server and sessions created via a remote attach
/// need the same environment before their first pane starts.
pub(crate) fn remote_command(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    command
        .env("TERM", TERMINAL_TYPE)
        .env_remove("ZELLIJ")
        .env_remove("ZELLIJ_SESSION_NAME")
        .env_remove("ZELLIJ_PANE_ID");
    if std::env::var_os(REMOTE_CLIPBOARD_ENV).is_none() {
        command.env(REMOTE_CLIPBOARD_ENV, "1");
    }
    command
}

pub async fn ensure_main(executable: &Path, running: RunningSessions) -> Result<()> {
    if main_running(running).await? {
        return Ok(());
    }
    let mut command = remote_command(executable);
    command
        .args(["attach", "--create-background", MAIN_SESSION])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = timeout(Duration::from_secs(10), command.output())
        .await
        .context("start main session timed out")??;
    ensure!(
        output.status.success(),
        "start main session: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    timeout(Duration::from_secs(5), async {
        while !main_running(running).await? {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("main session did not become ready")?
}

async fn main_running(running: RunningSessions) -> Result<bool> {
    Ok(tokio::task::spawn_blocking(running)
        .await??
        .iter()
        .any(|name| name == MAIN_SESSION))
}

pub async fn monitor_main(executable: &Path, running: RunningSessions) {
    let mut health = interval(Duration::from_secs(2));
    health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        health.tick().await;
        if let Err(error) = ensure_main(executable, running).await {
            eprintln!("erhu main session: {error:#}");
        }
    }
}

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use zellij_tile::prelude::run_command;

pub const CONTEXT: &str = "erhu-codex-inspect";
pub const ACTION_CONTEXT: &str = "erhu-codex-action";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Start,
    Stop,
}

impl Lifecycle {
    pub fn key(self) -> char {
        match self {
            Self::Start => 's',
            Self::Stop => 'x',
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Start => "Start App Server",
            Self::Stop => "Stop App Server…",
        }
    }

    pub fn command(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
        }
    }
}

#[derive(Default)]
pub struct Overview {
    rows: Vec<Row>,
    pending: bool,
    running: Option<bool>,
    action_error: Option<String>,
}

pub struct Row {
    pub title: String,
    pub detail: String,
}

impl Overview {
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn action(&self) -> Option<Lifecycle> {
        if self.pending {
            None
        } else {
            self.running.map(|running| {
                if running {
                    Lifecycle::Stop
                } else {
                    Lifecycle::Start
                }
            })
        }
    }

    pub fn action_error(&self) -> Option<&str> {
        self.action_error.as_deref()
    }

    pub fn reload(&mut self) {
        self.action_error = None;
        self.refresh();
    }

    pub fn perform(&mut self, action: Lifecycle) {
        if self.action() != Some(action) {
            return;
        }
        let Ok(executable) = std::env::var("ERHU_EXECUTABLE") else {
            self.unavailable("Cannot locate the Erhu executable.");
            return;
        };
        self.pending = true;
        self.action_error = None;
        self.rows = vec![Row {
            title: match action {
                Lifecycle::Start => "Starting App Server…",
                Lifecycle::Stop => "Stopping App Server…",
            }
            .into(),
            detail: String::new(),
        }];
        run_command(
            &[&executable, "codex", "server", action.command()],
            BTreeMap::from([(ACTION_CONTEXT.into(), String::new())]),
        );
    }

    pub fn action_completed(&mut self, code: Option<i32>, stderr: &[u8]) {
        self.pending = false;
        if code != Some(0) {
            let stderr = String::from_utf8_lossy(stderr);
            let message = stderr.trim();
            self.action_error = Some(if message.is_empty() {
                "Unable to change the App Server state.".into()
            } else {
                plain(message)
            });
        }
        self.refresh();
    }

    pub fn refresh(&mut self) {
        if self.pending {
            return;
        }
        let executable = std::env::var("ERHU_EXECUTABLE").ok();
        if let Some(executable) = executable {
            self.pending = true;
            if self.rows.is_empty() {
                self.rows = vec![Row {
                    title: "Loading App Server status…".into(),
                    detail: String::new(),
                }];
            }
            run_command(
                &[&executable, "__codex-inspect"],
                BTreeMap::from([(CONTEXT.into(), String::new())]),
            );
        } else {
            self.unavailable("Cannot locate the Erhu executable.");
        }
    }

    pub fn update(&mut self, code: Option<i32>, stdout: &[u8], stderr: &[u8]) {
        self.pending = false;
        if code != Some(0) {
            let reason = String::from_utf8_lossy(stderr);
            let reason = reason.trim();
            self.unavailable(if reason.is_empty() {
                "Unable to query the local Erhu service."
            } else {
                reason
            });
            return;
        }
        match serde_json::from_slice::<Snapshot>(stdout) {
            Ok(snapshot) => {
                self.running = Some(snapshot.running);
                self.rows = snapshot.rows();
            }
            Err(_) => self.unavailable("Erhu returned an invalid status response."),
        }
    }

    fn unavailable(&mut self, detail: &str) {
        self.running = None;
        self.rows = vec![Row {
            title: "App Server status unavailable".into(),
            detail: plain(detail),
        }];
    }
}

#[derive(Deserialize)]
struct Snapshot {
    running: bool,
    pid: Option<u32>,
    server_version: Option<String>,
    controllers: usize,
    #[serde(default)]
    threads: Vec<Thread>,
    threads_error: Option<String>,
}

impl Snapshot {
    fn rows(self) -> Vec<Row> {
        if !self.running {
            return vec![Row {
                title: "App Server stopped".into(),
                detail: "Start the App Server here or open a conversation with erhu-codex.".into(),
            }];
        }
        let version = self
            .server_version
            .as_deref()
            .and_then(|version| version.split_whitespace().next())
            .unwrap_or("Version unavailable");
        let pid = self
            .pid
            .map_or_else(String::new, |pid| format!(" · PID {pid}"));
        let mut rows = vec![Row {
            title: format!("App Server running{pid}"),
            detail: format!(
                "{} · {} active controllers",
                plain(version),
                self.controllers
            ),
        }];
        if let Some(error) = self.threads_error {
            rows.push(Row {
                title: "Conversations unavailable".into(),
                detail: plain(&error),
            });
        } else if self.threads.is_empty() {
            rows.push(Row {
                title: "No recent conversations".into(),
                detail: "Saved conversations appear here.".into(),
            });
        } else {
            rows.extend(self.threads.into_iter().map(Thread::row));
        }
        rows
    }
}

#[derive(Deserialize)]
struct Thread {
    id: String,
    name: Option<String>,
    cwd: String,
    status: String,
}

impl Thread {
    fn row(self) -> Row {
        let project = Path::new(&self.cwd)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Conversation");
        let label = self
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(project);
        let status = match self.status.as_str() {
            "active" => "Active",
            "idle" => "Idle",
            "notLoaded" => "Saved",
            "systemError" => "Error",
            _ => "Unknown",
        };
        Row {
            title: format!("{status} · {}", plain(label)),
            detail: format!("{}   {}", plain(&self.cwd), plain(&self.id)),
        }
    }
}

fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

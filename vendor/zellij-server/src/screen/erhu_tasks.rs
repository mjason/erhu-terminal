//! Read-only snapshots for authenticated workbench clients. Queries go through the
//! normal screen queue, even with no attached terminal. No polling or file I/O in render.
use super::*;
use crate::attention::{now_ms, AttentionEvent};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::os::unix::fs::MetadataExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{timeout, Duration};

#[derive(Default)]
pub(super) struct Journal {
    enabled: bool,
    instance: String,
    entries: VecDeque<(u32, Value)>,
    started: HashMap<u32, u64>,
    working: std::collections::HashSet<u32>,
    command_cwds: HashMap<u32, String>,
}

fn tail(s: &str, length: usize) -> &str {
    &s[s.ceil_char_boundary(s.len().saturating_sub(length))..]
}

impl Screen {
    pub(super) fn start_erhu_inspector(&mut self) {
        let uid = unsafe { libc::geteuid() };
        let dir = erhu_protocol::native_status::runtime_directory(uid);
        if !std::fs::symlink_metadata(&dir)
            .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
        {
            return;
        }
        let instance = format!("{}-{}", std::process::id(), now_ms());
        let path = dir.join(format!("t-{instance}"));
        let Ok(listener) = std::os::unix::net::UnixListener::bind(&path) else {
            return;
        };
        if listener.set_nonblocking(true).is_err() {
            return;
        }
        self.erhu_tasks.instance = instance;
        self.erhu_tasks.enabled = true;
        let senders = self.bus.senders.clone();
        crate::global_async_runtime::get_tokio_runtime().spawn(async move {
            let Ok(listener) = tokio::net::UnixListener::from_std(listener) else {
                return;
            };
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = timeout(Duration::from_secs(2), async {
                    let mut data = Vec::new();
                    (&mut stream).take(2049).read_to_end(&mut data).await.ok()?;
                    let query = serde_json::from_slice(&data).ok()?;
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    senders
                        .send_to_screen(ScreenInstruction::ErhuInspect(query, tx))
                        .ok()?;
                    let result = rx.recv().await?;
                    stream
                        .write_all(&serde_json::to_vec(&result).ok()?)
                        .await
                        .ok()
                })
                .await;
            }
            let _ = std::fs::remove_file(path);
        });
    }

    fn erhu_output(&self, id: u32) -> String {
        self.tabs
            .values()
            .find_map(|tab| tab.get_pane_with_id(PaneId::Terminal(id)))
            .map(|pane| {
                tail(&pane.dump_screen(false, None), 4096)
                    .trim_end()
                    .to_owned()
            })
            .unwrap_or_default()
    }

    pub(super) fn record_commands(&mut self, events: &[AttentionEvent]) {
        use zellij_utils::{attention::AttentionStatus, data::PaneId::Terminal};
        if !self.erhu_tasks.enabled {
            return;
        }
        let mut counts = HashMap::<u32, usize>::new();
        for event in events {
            if let AttentionEvent::CommandFinished(Terminal(pane), _) = event {
                *counts.entry(*pane).or_default() += 1;
            }
        }
        let mut captures = HashMap::new();
        for (id, count) in counts {
            if let Some(pane) = self
                .tabs
                .values()
                .find_map(|t| t.get_pane_with_id(PaneId::Terminal(id)))
            {
                let mut outputs = pane.erhu_command_outputs(count.min(80));
                outputs.resize_with(count, String::new);
                captures.insert(id, outputs);
            }
        }
        for event in events {
            match event {
                AttentionEvent::StatusChanged(Terminal(pane), status) => {
                    if status.status == AttentionStatus::Working {
                        if self.erhu_tasks.working.insert(*pane) {
                            self.erhu_tasks.started.insert(*pane, status.since_ms);
                        }
                    } else {
                        self.erhu_tasks.working.remove(pane);
                    }
                }
                AttentionEvent::CommandStarted(Terminal(pane), _) => {
                    self.erhu_tasks.started.insert(*pane, now_ms());
                    self.erhu_tasks.command_cwds.remove(pane);
                    if let Some(cwd) = self.erhu_cwds.get(&PaneId::Terminal(*pane)) {
                        self.erhu_tasks.command_cwds.insert(*pane, cwd.clone());
                    }
                }
                AttentionEvent::CommandFinished(Terminal(pane), result) => {
                    let output = captures
                        .get_mut(pane)
                        .and_then(Vec::pop)
                        .unwrap_or_default();
                    let cmd = result
                        .command
                        .as_ref()
                        .map(|c| c.text.as_str())
                        .unwrap_or_default();
                    let entry = json!({
                        "command":cmd, "cwd":self.erhu_tasks.command_cwds.remove(pane), "output":tail(&output,65536).trim_matches('\n'), "duration":result.duration_ms,
                        "exitCode":result.exit_code, "ended":result.ended_ms, "error":result.err
                    });
                    self.erhu_tasks.entries.push_front((*pane, entry));
                    self.erhu_tasks.entries.truncate(80);
                    self.erhu_tasks.started.remove(pane);
                }
                _ => {}
            }
        }
    }

    // Check and enqueue on the screen thread. No client switch or newer OSC
    // status can slip between the generation check and this specific PTY write.
    pub(super) fn write_task_input(
        &mut self,
        client: ClientId,
        tab_id: u64,
        input: erhu_protocol::native_status::TaskInput,
    ) -> bool {
        use zellij_utils::attention::AttentionStatus;
        let Some(&key) = self.active_tab_ids.get(&client) else {
            return false;
        };
        let Some(tab) = self.tabs.get(&key) else {
            return false;
        };
        let pane = PaneId::Terminal(input.pane);
        if self.erhu_tasks.instance != input.instance
            || tab.erhu_status_id != tab_id
            || Self::attention_pane_ids(tab).len() != 1
            || self.erhu_cwds.get(&pane) != Some(&input.cwd)
            || self.erhu_process_names.get(&pane) != Some(&input.process)
            || input.text.is_empty()
            || input.text.len() > erhu_protocol::MAX_PAYLOAD
            || input
                .text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            return false;
        }
        let id = zellij_utils::data::PaneId::Terminal(input.pane);
        let visible = self.attention.visible_program_status(&id);
        let valid = match (input.generation, input.ended) {
            (Some(generation), None) => {
                matches!(
                    input.process.to_ascii_lowercase().as_str(),
                    "codex" | "codex-code-mode" | "claude" | "claude-code"
                ) && visible.is_some_and(|(state, record)| {
                    state == AttentionStatus::Done
                        && self
                            .attention
                            .task_stamp(&id, &record.id)
                            .and_then(|s| s.generation)
                            == Some(generation)
                })
            }
            (None, Some(ended)) => {
                !input.bracketed
                    && !visible.is_some_and(|(s, _)| s.is_counted())
                    && matches!(
                        input.process.to_ascii_lowercase().as_str(),
                        "bash" | "zsh" | "sh" | "ksh" | "dash" | "fish" | "nu" | "tcsh" | "csh"
                    )
                    && self.erhu_tasks.entries.iter().any(|(p, entry)| {
                        *p == input.pane
                            && entry["ended"] == ended
                            && entry["cwd"] == input.cwd
                            && entry["command"] == input.text
                    })
            }
            _ => false,
        };
        if !valid {
            return false;
        }
        let bytes = if input.bracketed {
            format!("\x1b[200~{}\x1b[201~\r", input.text)
        } else {
            format!("{}\r", input.text)
        };
        self.tabs.get_mut(&key).is_some_and(|tab| {
            tab.write_to_pane_id_without_preprocessing(bytes.into_bytes(), pane)
                .is_ok()
        })
    }

    pub(super) fn inspect_erhu_tasks(&mut self, query: Value) -> Value {
        let mut tasks = Vec::new();
        let activities = self.erhu_tab_activity();
        let mut tabs: Vec<_> = self.tabs.values().collect();
        tabs.sort_by_key(|tab| tab.position);
        for tab in tabs {
            let ids = Self::attention_pane_ids(tab);
            let Some(id) = ids.iter().max_by_key(|p| {
                self.attention
                    .visible_program_status(p)
                    .map(|(status, record)| (status, record.updated_ms))
            }) else {
                continue;
            };
            let zellij_utils::data::PaneId::Terminal(pane) = *id else {
                continue;
            };
            let p = PaneId::Terminal(pane);
            let record = self.attention.visible_program_status(id).map(|(_, r)| r);
            let stamp = record
                .as_ref()
                .and_then(|r| self.attention.task_stamp(id, &r.id));
            let updated = record.as_ref().map(|r| r.updated_ms).unwrap_or(0);
            let view = activities.get(&tab.id);
            let activated = self.erhu_tasks.started.get(&pane).copied();
            let working = view.is_some_and(|a| {
                a.state == erhu_protocol::native_status::TabActivityState::Working
            });
            let first = if working {
                Some(*self.erhu_tasks.started.entry(pane).or_insert(updated))
            } else {
                activated
            };
            let detail = query["id"].as_u64() == Some(tab.erhu_status_id);
            if query.get("id").is_some() && !detail {
                continue;
            }
            let mut value = json!({"tab":tab.erhu_status_id,"pane":pane, "title":tab.name, "session":self.session_name,
                "instance":self.erhu_tasks.instance,"cwd":self.erhu_cwds.get(&p), "process":self.erhu_process_names.get(&p),
                "activity":view, "updated":updated, "started":stamp.and_then(|s|s.started).or(first),
                "generation":stamp.and_then(|s|s.generation), "transition":stamp.map(|s|s.transition), "single":ids.len() == 1,
                "program": record.as_ref().and_then(|item|item.id.clone())});
            if detail {
                value["output"] = json!(self.erhu_output(pane));
                if query["blocks"] == true {
                    value["blocks"] = json!(self
                        .erhu_tasks
                        .entries
                        .iter()
                        .filter(|(i, _)| *i == pane)
                        .map(|(_, v)| v)
                        .collect::<Vec<_>>());
                }
            }
            tasks.push(value);
        }
        json!(tasks)
    }
}

// Per-attach channel between the QUIC bridge and the screen thread.
// Only the worker touches sockets. Slow clients retain one pending view.
use super::*;
use erhu_protocol::native_status::{
    self, LocalCommand, LocalEvent, TabAction, TabActivity, TabActivityState, View,
};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};
use zellij_utils::attention::AttentionStatus;
use zellij_utils::session_events::CliEvent;

#[derive(Debug, Clone)]
pub enum Request {
    Enable,
    Select(u32, u64),
    Tab(u32, u64, TabAction),
    TaskInput(u32, u64, native_status::TaskInput),
    Spc(u32, u64, u32, String),
    Closed,
}

pub(super) struct Binding {
    generation: u64,
    enabled: bool,
    external: bool,
    views: watch::Sender<Option<View>>,
    results: mpsc::Sender<LocalEvent>,
}

impl Screen {
    pub(super) fn register_erhu_status(&mut self, id: ClientId, env: &BTreeMap<String, String>) {
        let external = match env.get("TERM_PROGRAM").map(String::as_str) {
            Some(native_status::PROGRAM) => false,
            Some(native_status::EXTERNAL_PROGRAM) => !self.session_is_mirrored,
            _ => return,
        };
        let Some(name) = env.get("TERM_PROGRAM_VERSION") else {
            return;
        };
        if !name.strip_prefix("c-").is_some_and(|v| {
            !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_alphanumeric())
        }) {
            return;
        }
        let path = native_status::runtime_directory(unsafe { libc::geteuid() })
            .join(name)
            .join("native");
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let generation = NEXT.fetch_add(1, Ordering::Relaxed);
        let (views, mut rx) = watch::channel(None);
        let (results, mut replies) = mpsc::channel(16);
        let senders = self.bus.senders.clone();
        let dispatch =
            move |req| senders.send_to_screen(ScreenInstruction::ErhuStatus(id, generation, req));
        crate::global_async_runtime::get_tokio_runtime().spawn(async move {
            let run = async {
                let socket = tokio::net::UnixStream::connect(path).await?;
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                loop {
                    let event = tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() { break }
                            let Some(view) = rx.borrow_and_update().clone() else {continue};
                            LocalEvent::View(view)
                        }
                        reply = replies.recv() => {
                            let Some(reply) = reply else {break};
                            reply
                        }
                        line = lines.next_line() => {
                            let Some(line) = line? else {break};
                            dispatch(match serde_json::from_str(&line)? {
                                LocalCommand::Enable => Request::Enable,
                                LocalCommand::TaskInput { id, tab, input } => Request::TaskInput(id, tab, input),
                                LocalCommand::Spc { id, tab, pane, path } => Request::Spc(id, tab, pane, path),
                                LocalCommand::Tab { id, tab, action } => Request::Tab(id, tab, action),
                                LocalCommand::Select { id, tab } => Request::Select(id, tab),
                            })?;
                            continue;
                        }
                    };
                    let mut bytes = serde_json::to_vec(&event)?;
                    bytes.push(b'\n');
                    write.write_all(&bytes).await?;
                }
                Ok(())
            };
            let _: anyhow::Result<()> = run.await;
            let _ = dispatch(Request::Closed);
        });
        self.erhu_status_clients.insert(
            id,
            Binding {
                generation,
                enabled: false,
                external,
                views,
                results,
            },
        );
        if external {
            self.update_erhu_grid(id);
        }
    }

    pub(super) fn erhu_external_status(&self, id: ClientId) -> bool {
        self.erhu_status_clients
            .get(&id)
            .is_some_and(|b| b.external)
    }

    fn update_erhu_grid(&mut self, id: ClientId) {
        self.erhu_bars.remove(&id);
        if let Some(size) = self.erhu_grid_sizes.get(&id).copied() {
            self.set_client_size(id, size);
            if let Some(&tab) = self.active_tab_ids.get(&id) {
                let _ = self.recompute_tab_size(tab);
                if let Some(tab) = self.tabs.get_mut(&tab) {
                    tab.set_force_render();
                }
            }
        }
    }

    // Advertise SPC only for an active terminal in locked mode.
    fn erhu_spc_target(&self, client: ClientId) -> Option<u32> {
        let tab = self.tabs.get(self.active_tab_ids.get(&client)?)?;
        if self.erhu_menus.contains_key(&client) || tab.has_focused_popup_for_client(client) {
            return None;
        }
        let PaneId::Terminal(pane) = tab.get_active_pane_id(client)? else {
            return None;
        };
        let mode = self
            .mode_info
            .get(&client)
            .unwrap_or(&self.default_mode_info)
            .mode;
        (mode == InputMode::Locked).then_some(pane)
    }

    fn candidate_bar(&self, client: ClientId) -> Option<usize> {
        if self.session_is_mirrored {
            return None;
        }
        Some(self.tabs.get(self.active_tab_ids.get(&client)?)?.size.rows)
    }

    pub(super) fn erhu_reserved_bar(&self, client: ClientId) -> Option<usize> {
        self.erhu_status_clients
            .get(&client)
            .filter(|b| b.enabled)?;
        self.candidate_bar(client)
    }

    pub(super) fn erhu_tab_activity(&self) -> BTreeMap<usize, TabActivity> {
        self.tabs
            .values()
            .filter_map(|tab| {
                let (status, record) = Self::attention_pane_ids(tab)
                    .iter()
                    .filter_map(|pane| self.attention.visible_program_status(pane))
                    .filter(|(status, _)| status.is_counted())
                    .max_by_key(|(status, record)| (*status, record.updated_ms))?;
                let state = match status {
                    AttentionStatus::Working => TabActivityState::Working,
                    AttentionStatus::NeedsYou => TabActivityState::Blocked,
                    AttentionStatus::Done => TabActivityState::Done,
                    AttentionStatus::Failed => TabActivityState::Error,
                    _ => return None,
                };
                let message = record
                    .msg
                    .or(record.title)
                    .map(|text| {
                        text.chars()
                            .map(|c| if c.is_control() { ' ' } else { c })
                            .collect::<String>()
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(160)
                            .collect::<String>()
                    })
                    .filter(|text| !text.is_empty());
                let activity = TabActivity {
                    state,
                    app: record.app.map(|app| app.chars().take(32).collect()),
                    progress: record.progress,
                    kind: record.kind.map(|kind| kind.as_str().to_owned()),
                    message,
                };
                Some((tab.id, activity))
            })
            .collect()
    }

    pub(super) fn update_erhu_pane_status(&mut self, event: &CliEvent) {
        if let CliEvent::PaneCwdChanged { pane_id, cwd, .. } = event {
            let pane = PaneId::from(*pane_id);
            if cwd.starts_with('/')
                && cwd.chars().count() <= 4096
                && !cwd.chars().any(char::is_control)
            {
                self.erhu_cwds.insert(pane, cwd.clone());
            } else {
                self.erhu_cwds.remove(&pane);
            }
            if !self.erhu_status_clients.is_empty() {
                let _ = self.render(None);
            }
            return;
        }
        let CliEvent::PaneCommandChanged {
            pane_id, command, ..
        } = event
        else {
            return;
        };
        let pane = PaneId::from(*pane_id);
        let name = command
            .first()
            .and_then(|executable| executable.rsplit(['/', '\\']).next())
            .map(|name| name.trim_start_matches('-'))
            .filter(|name| !name.is_empty() && !name.chars().any(char::is_control));
        if let Some(name) = name {
            self.erhu_process_names
                .insert(pane, name.chars().take(64).collect());
        } else {
            self.erhu_process_names.remove(&pane);
        }
        if !self.erhu_status_clients.is_empty() {
            let _ = self.render(None);
        }
    }

    pub(super) fn update_erhu_views(&mut self) {
        if self.erhu_status_clients.is_empty() {
            return;
        }
        let pane_exists = |pane: &PaneId, _: &mut String| {
            self.tabs
                .values()
                .any(|tab| tab.get_pane_with_id(*pane).is_some())
        };
        self.erhu_process_names.retain(pane_exists);
        self.erhu_cwds.retain(pane_exists);
        let activities = self.erhu_tab_activity();
        for id in self.erhu_status_clients.keys().copied().collect::<Vec<_>>() {
            let Some(&active) = self.active_tab_ids.get(&id) else {
                continue;
            };
            let bar = self.candidate_bar(id);
            let spc_pane = self.erhu_spc_target(id);
            let binding = self.erhu_status_clients.get_mut(&id).unwrap();
            let Some(active) = self.tabs.get(&active).map(|t| t.erhu_status_id) else {
                continue;
            };
            let external_status = binding.external;
            let row = if external_status { None } else { bar };
            let focused_pane = |tab: &Tab| {
                tab.get_active_pane_id(id)
                    .filter(|pane| matches!(pane, PaneId::Terminal(_)))
                    .or_else(|| {
                        tab.get_tiled_pane_ids().into_iter().find(|pane| {
                            matches!(pane, PaneId::Terminal(_))
                                && tab
                                    .get_pane_with_id(*pane)
                                    .is_some_and(|pane| pane.selectable() && !pane.exited())
                        })
                    })
            };
            binding.views.send_if_modified(|prev| {
                if prev.as_ref().is_some_and(|v| {
                    v.bar_row == row
                        && v.spc_pane == spc_pane
                        && v.session == self.session_name
                        && v.active_tab_id == active
                        && v.tabs.len() == self.tabs.len()
                        && self.tabs.values().all(|t| {
                            v.tabs.get(t.position).is_some_and(|entry| {
                                entry.id == t.erhu_status_id
                                    && entry.title == t.name
                                    && entry.process_name.as_ref()
                                        == focused_pane(t)
                                            .and_then(|p| self.erhu_process_names.get(&p))
                                    && entry.cwd.as_ref()
                                        == focused_pane(t).and_then(|p| self.erhu_cwds.get(&p))
                                    && entry.activity.as_ref() == activities.get(&t.id)
                            })
                        })
                }) {
                    return false;
                }
                let mut tabs: Vec<_> = self.tabs.values().collect();
                tabs.sort_by_key(|t| t.position);
                *prev = Some(View {
                    can_move_tab: true,
                    session: self.session_name.clone(),
                    active_tab_id: active,
                    external_status,
                    bar_row: row,
                    spc_pane,
                    tabs: tabs
                        .into_iter()
                        .map(|t| native_status::Tab {
                            id: t.erhu_status_id,
                            title: t.name.clone(),
                            process_name: focused_pane(t)
                                .and_then(|p| self.erhu_process_names.get(&p))
                                .cloned(),
                            cwd: focused_pane(t)
                                .and_then(|p| self.erhu_cwds.get(&p))
                                .cloned(),
                            activity: activities.get(&t.id).cloned(),
                        })
                        .collect(),
                });
                true
            });
        }
    }

    pub(super) fn handle_erhu_status(
        &mut self,
        client: ClientId,
        generation: u64,
        request: Request,
    ) {
        let Some(binding) = self
            .erhu_status_clients
            .get_mut(&client)
            .filter(|b| b.generation == generation)
        else {
            return;
        };
        match request {
            Request::Enable => binding.enabled = true,
            Request::Closed => {
                self.erhu_status_clients.remove(&client);
                self.update_erhu_grid(client);
            }
            Request::Spc(id, tab, pane, path) => {
                let results = binding.results.clone();
                let active = self
                    .active_tab_ids
                    .get(&client)
                    .and_then(|id| self.tabs.get(id))
                    .map(|tab| tab.erhu_status_id);
                let status = if binding.enabled
                    && active == Some(tab)
                    && erhu_protocol::spc::is_leaf(&path)
                    && self.erhu_spc_target(client) == Some(pane)
                {
                    self.run_erhu_spc(client, &path);
                    "ok"
                } else {
                    "failed"
                };
                if results
                    .try_send(LocalEvent::Result {
                        id,
                        status: status.into(),
                    })
                    .is_err()
                {
                    self.handle_erhu_status(client, generation, Request::Closed);
                    return;
                }
            }
            Request::TaskInput(id, tab, input) => {
                let results = binding.results.clone();
                let accepted = binding.enabled
                    && self.erhu_spc_target(client) == Some(input.pane)
                    && self.write_task_input(client, tab, input);
                let status = if accepted { "ok" } else { "failed" };
                if results
                    .try_send(LocalEvent::Result {
                        id,
                        status: status.into(),
                    })
                    .is_err()
                {
                    self.handle_erhu_status(client, generation, Request::Closed);
                    return;
                }
            }
            Request::Tab(id, tab, action) => {
                let results = binding.results.clone();
                let status = if !binding.enabled {
                    "failed"
                } else if let Some((key, source)) = self
                    .tabs
                    .iter()
                    .find(|(_, t)| t.erhu_status_id == tab)
                    .map(|(key, t)| (*key, t.position))
                {
                    match action {
                        TabAction::Move { anchor, after } => {
                            if let Some(pos) = self
                                .tabs
                                .values()
                                .find(|t| t.erhu_status_id == anchor)
                                .map(|t| t.position)
                            {
                                let index = native_status::insertion_index(source, pos, after);
                                if self.move_tab_to_position(key, index) {
                                    "ok"
                                } else {
                                    "failed"
                                }
                            } else {
                                "tab_not_found"
                            }
                        }
                        TabAction::Rename(name) => {
                            if let Some(tab) = self.tabs.get_mut(&key) {
                                tab.name = clean_string_from_control_and_linebreak(&name);
                            }
                            self.log_and_report_session_state().non_fatal();
                            "ok"
                        }
                        TabAction::Close => {
                            if self.close_tab_by_id(key).is_ok() {
                                "ok"
                            } else {
                                "failed"
                            }
                        }
                    }
                } else {
                    "tab_not_found"
                };
                if results
                    .try_send(LocalEvent::Result {
                        id,
                        status: status.into(),
                    })
                    .is_err()
                {
                    self.handle_erhu_status(client, generation, Request::Closed);
                    return;
                }
                self.update_erhu_views();
            }
            Request::Select(id, tab) => {
                let results = binding.results.clone();
                let status = if self.erhu_reserved_bar(client).is_none() {
                    "failed"
                } else if let Some(pos) = self
                    .tabs
                    .values()
                    .find(|t| t.erhu_status_id == tab)
                    .map(|t| t.position)
                {
                    if self.switch_active_tab(pos, None, true, client).is_ok() {
                        "ok"
                    } else {
                        "failed"
                    }
                } else {
                    "tab_not_found"
                };
                if results
                    .try_send(LocalEvent::Result {
                        id,
                        status: status.into(),
                    })
                    .is_err()
                {
                    self.handle_erhu_status(client, generation, Request::Closed);
                    return;
                }
            }
        }
        let _ = self.render(None);
    }
}

use super::*;
use ::erhu_spc::{sizes::WIDTH, tab_strip, Effect, Session, SpaceMenu};
use std::fmt::Write;
use zellij_utils::{
    data::{BareKey, ConnectToSession, Direction, Mouse, Resize},
    input::command::RunCommandAction,
};

#[derive(Default)]
pub(super) struct Bar {
    row: usize,
    text: String,
    hits: Vec<(usize, usize, usize)>,
}

pub(super) struct Menu {
    ui: SpaceMenu,
    requested_sessions: bool,
    origin: (usize, usize),
    scope: tokio::sync::oneshot::Receiver<String>,
    _close: tokio::sync::oneshot::Sender<()>,
}

impl Screen {
    fn open_menu(&mut self, id: ClientId, path: &str) {
        let (ready, scope) = tokio::sync::oneshot::channel();
        let (close, closed) = tokio::sync::oneshot::channel();
        let senders = self.bus.senders.clone();
        // Register before emitting the marker. Dropping the menu also restores
        // the IME when the client disconnects during registration.
        if self.erhu_preview_bridges.borrow().contains_key(&id) {
            crate::global_async_runtime::get_tokio_runtime().spawn(async move {
                let Ok(exe) = std::env::current_exe() else {
                    return;
                };
                let token = uuid::Uuid::new_v4().simple().to_string();
                let signal = |state: &str| {
                    let mut cmd = tokio::process::Command::new(&exe);
                    cmd.args(["__input-method", state, &token]);
                    cmd
                };
                if signal("ascii").status().await.is_ok_and(|s| s.success()) {
                    if ready.send(token.clone()).is_ok() {
                        let _ = senders.send_to_screen(ScreenInstruction::Render);
                        let _ = closed.await;
                    }
                    let _ = signal("restore").status().await;
                }
            });
        }
        self.erhu_menus.insert(
            id,
            Menu {
                ui: SpaceMenu::new(path),
                requested_sessions: false,
                origin: (0, 0),
                scope,
                _close: close,
            },
        );
        self.report_popup_state(id);
        self.refresh_menu(id);
    }
    fn refresh_menu(&mut self, id: ClientId) {
        let Some(&active) = self.active_tab_ids.get(&id) else {
            return;
        };
        let mut tabs = self.collect_tab_list(id).unwrap_or_default();
        for t in &mut tabs {
            t.active = t.tab_id == active;
        }
        let Some(menu) = self.erhu_menus.get_mut(&id) else {
            return;
        };
        menu.ui.tabs = tabs;
        if let Some(tab) = self.tabs.get(&active) {
            menu.ui.panes = tab.pane_infos();
        }
        if !menu.ui.wants_sessions() {
            menu.requested_sessions = false;
            return;
        }
        if !menu.requested_sessions {
            menu.requested_sessions = true;
            let name = self.session_name.clone();
            let senders = self.bus.senders.clone();
            crate::global_async_runtime::get_tokio_runtime().spawn_blocking(move || {
                let (mut live, mut saved) = crate::background_jobs::scan_session_list_default_dirs(
                    &name,
                    &[],
                    &BTreeMap::new(),
                );
                // Socket registration precedes the first metadata snapshot. Keep
                // new sessions visible during that window, just like erhu ls.
                if let Ok(sessions) = zellij_utils::sessions::get_sessions() {
                    for (session, _) in sessions {
                        saved.remove(&session);
                        live.entry(session.clone())
                            .or_insert_with(|| SessionInfo::new(session));
                    }
                }
                let _ = senders
                    .send_to_screen(ScreenInstruction::UpdateSessionInfos(live, saved, None));
            });
        }
        {
            let running = self.peer_sessions_cache.keys().map(|name| Session {
                name: name.clone(),
                current: *name == self.session_name,
                running: true,
            });
            let saved = self
                .resurrectable_sessions_cache
                .keys()
                .filter(|name| !self.peer_sessions_cache.contains_key(*name))
                .map(|name| Session {
                    name: name.clone(),
                    current: false,
                    running: false,
                });
            menu.ui.sessions(running.chain(saved).collect());
        }
    }
    pub(super) fn refresh_session_menus(&mut self) -> Result<()> {
        let ids: Vec<_> = self
            .erhu_menus
            .iter()
            .filter_map(|(&id, m)| m.ui.wants_sessions().then_some(id))
            .collect();
        if !ids.is_empty() {
            for id in ids {
                self.refresh_menu(id);
                if let Some(tab) = self
                    .active_tab_ids
                    .get(&id)
                    .and_then(|t| self.tabs.get_mut(t))
                {
                    tab.set_force_render();
                }
            }
            self.render(None)?;
        }
        Ok(())
    }

    pub(super) fn erhu_key(&mut self, id: ClientId, key: &KeyWithModifier) -> bool {
        let ctrl_d = *key == KeyWithModifier::new(BareKey::Char('d')).with_ctrl_modifier();
        if let Some(menu) = self.erhu_menus.get_mut(&id) {
            if ctrl_d {
                menu.ui.effect = Some(Effect::Close);
            } else if key.has_no_modifiers() {
                if key.bare_key == BareKey::Char('r') && menu.ui.wants_sessions() {
                    menu.requested_sessions = false;
                }
                menu.ui.key(key.bare_key.clone());
            }
            self.menu_effect(id);
            true
        } else if ctrl_d {
            self.open_menu(id, "");
            true
        } else {
            false
        }
    }
    pub(super) fn erhu_mouse(&mut self, id: ClientId, event: &MouseEvent) -> bool {
        let y = event.position.line();
        let x = event.position.column();
        if let Some(menu) = self.erhu_menus.get_mut(&id) {
            if event.event_type == MouseEventType::Press {
                let (top, left) = menu.origin;
                if event.wheel_up {
                    menu.ui.mouse(Mouse::ScrollUp(1));
                } else if event.wheel_down {
                    menu.ui.mouse(Mouse::ScrollDown(1));
                } else if event.left {
                    if y < top as isize || x < left {
                        menu.ui.effect = Some(Effect::Close);
                    } else {
                        menu.ui.mouse(Mouse::LeftClick(y - top as isize, x - left));
                    }
                }
                self.menu_effect(id);
                let _ = self.render(None);
            }
            return true;
        }
        let Some(bar) = self.erhu_bars.get(&id).filter(|b| b.row as isize == y) else {
            return false;
        };
        if event.event_type == MouseEventType::Press && event.left {
            if let Some(&(_, _, pos)) = bar
                .hits
                .iter()
                .find(|&&(start, end, _)| (start..end).contains(&x))
            {
                let _ = self.switch_active_tab(pos, None, true, id);
                let _ = self.render(None);
            }
        }
        true
    }
    fn menu_effect(&mut self, id: ClientId) {
        let effect = self
            .erhu_menus
            .get_mut(&id)
            .and_then(|m| m.ui.effect.take());
        if let Some(tab) = self
            .active_tab_ids
            .get(&id)
            .and_then(|t| self.tabs.get_mut(t))
        {
            tab.set_force_render();
        }
        let Some(effect) = effect else {
            self.refresh_menu(id);
            return;
        };
        self.erhu_menus.remove(&id);
        self.report_popup_state(id);
        match effect {
            Effect::Close => (),
            Effect::Tab(tab) => {
                if let Some(t) = self.tabs.get(&tab) {
                    let _ = self.switch_active_tab(t.position, None, true, id);
                }
            }
            Effect::Pane(pane) => {
                let _ = self.focus_pane_with_id(PaneId::Terminal(pane), false, false, id);
            }
            Effect::Switch(name) => self.switch_session_erhu(id, Some(name)),
            Effect::Remove(target) => {
                crate::global_async_runtime::get_tokio_runtime().spawn_blocking(move || {
                    if let Err(e) = target.remove() {
                        log::warn!("Session removal failed: {e}");
                    }
                });
            }
            Effect::Run(path) => self.run_erhu_spc(id, path),
        }
    }
    fn switch_session_erhu(&self, id: ClientId, name: Option<String>) {
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::SwitchSession(
                ConnectToSession {
                    name,
                    ..Default::default()
                },
                id,
                None,
            ));
    }
    pub(super) fn run_erhu_spc(&mut self, id: ClientId, path: &str) {
        let senders = self.bus.senders.clone();
        let action = match path {
            "p" | "t" | "es" | "em" => return self.open_menu(id, path),
            "en" => return self.switch_session_erhu(id, None),
            "ed" => {
                let _ = senders.send_to_server(ServerInstruction::DetachSession(vec![id], None));
                return;
            }
            "et" => {
                let _ = senders.send_to_server(ServerInstruction::DisconnectAllClientsExcept(
                    id,
                    zellij_utils::ipc::ExitReason::KickedByHost,
                ));
                return;
            }
            "s" | "v" => Action::NewPane {
                direction: Some(if path == "s" {
                    Direction::Down
                } else {
                    Direction::Right
                }),
                pane_name: None,
                start_suppressed: false,
            },
            "wmh" | "wmj" | "wmk" | "wml" => Action::MoveFocus {
                direction: match path {
                    "wmh" => Direction::Left,
                    "wmj" => Direction::Down,
                    "wmk" => Direction::Up,
                    _ => Direction::Right,
                },
            },
            "wrg" | "wrs" => Action::Resize {
                resize: if path == "wrg" {
                    Resize::Increase
                } else {
                    Resize::Decrease
                },
                direction: None,
            },
            "wf" => Action::ToggleFocusFullscreen,
            "wa" => Action::ToggleFloatingPanes,
            "wx" => Action::CloseFocus,
            "c" => Action::CloseTab,
            "/" => Action::SwitchToMode {
                input_mode: InputMode::EnterSearch,
            },
            "n" => Action::NewTab {
                tiled_layout: None,
                floating_layouts: vec![],
                swap_tiled_layouts: None,
                swap_floating_layouts: None,
                tab_name: None,
                should_change_focus_to_new_tab: true,
                cwd: None,
                initial_panes: None,
                first_pane_unblock_condition: None,
            },
            "m" => Action::NewFloatingPane {
                command: Some(RunCommandAction {
                    command: match std::env::current_exe() {
                        Ok(p) => p,
                        Err(_) => return,
                    },
                    args: vec!["stats".into()],
                    ..Default::default()
                }),
                pane_name: Some("Resource monitor".into()),
                coordinates: None,
                near_current_pane: false,
                no_focus: false,
                tab_id: None,
            },
            _ => return,
        };
        // route_action can wait for the screen thread to acknowledge a change.
        crate::global_async_runtime::get_tokio_runtime().spawn_blocking(move || {
            if let Err(e) = crate::route::route_action(
                action,
                id,
                None,
                None,
                senders,
                None,
                None,
                InputMode::Locked,
                None,
                false,
            ) {
                log::warn!("SPC action failed: {e}");
            }
        });
    }

    pub(super) fn draw_erhu(&mut self, out: &mut Output, dirty: bool) -> bool {
        let mut changed = false;
        for (&id, active) in &self.active_tab_ids {
            let Some(tab) = self.tabs.get(active) else {
                continue;
            };
            let Size { rows, cols } = tab.size;
            if rows == 0 || cols == 0 {
                continue;
            }
            let mut data = String::new();
            // An external bar owns no VT cells. Never clear or hit-test the last row.
            if !self.erhu_external_status(id)
                && self
                    .erhu_grid_sizes
                    .get(&id)
                    .is_some_and(|grid| grid.rows > rows)
            {
                let native = self.erhu_reserved_bar(id).is_some();
                let bar = self.erhu_bars.entry(id).or_default();
                let (text, hits) = if native {
                    Default::default()
                } else {
                    let mut tabs: Vec<_> = self
                        .tabs
                        .values()
                        .map(|t| (t.position, t.name.as_str()))
                        .collect();
                    tabs.sort_by_key(|t| t.0);
                    tab_strip(cols, &tabs, tab.position, &self.session_name)
                };
                if bar.row != rows || bar.text != text || dirty && !native {
                    let _ = write!(data, "\x1b[{};1H\x1b[0m\x1b[2K{text}", rows + 1);
                    *bar = Bar {
                        row: rows,
                        text,
                        hits,
                    };
                }
            } else {
                self.erhu_bars.remove(&id);
            }
            if let Some(menu) = self.erhu_menus.get_mut(&id) {
                let height = menu.ui.height().min(rows);
                let width = cols.min(WIDTH);
                let (top, left) = (rows - height, cols - width);
                menu.origin = (top, left);
                let mut frame = menu.ui.render(height, width);
                if let Ok(token) = menu.scope.try_recv() {
                    frame = frame.replacen(
                        " SPC ",
                        &format!(
                            "{}{token}\x1b\\ SPC \x1b]8;;\x1b\\",
                            erhu_protocol::INPUT_METHOD_MARKER
                        ),
                        1,
                    );
                }
                for (i, line) in frame.lines().enumerate() {
                    let _ = write!(data, "\x1b[{};{}H{line}", top + i + 1, left + 1);
                }
            }
            if !data.is_empty() {
                out.add_post_vte_instruction_to_client(id, &format!("\x1b7{data}\x1b[0m\x1b8"));
                changed = true;
            }
        }
        changed
    }
}

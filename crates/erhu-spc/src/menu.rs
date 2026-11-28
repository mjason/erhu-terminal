use std::collections::BTreeMap;

use erhu_protocol::MAIN_SESSION;
use zellij_tile::prelude::{
    actions::{Action, RunCommandAction},
    *,
};

use crate::codex::{self, Lifecycle};
use crate::descriptions::{Description, Descriptions};
use crate::input_method::InputMethod;
use crate::sizes::{WIDTH, height};
use crate::tui;

fn spc_key() -> KeyWithModifier {
    KeyWithModifier::new(BareKey::Char('d')).with_ctrl_modifier()
}

#[derive(Default)]
struct SpaceMenu {
    page: Page,
    selected: usize,
    tabs: Vec<TabInfo>,
    panes: PaneManifest,
    sessions: Vec<(String, bool)>,
    managed_sessions: Vec<Session>,
    pending_session: Option<Session>,
    session_status: Option<String>,
    codex_overview: codex::Overview,
    session_refresh_pending: bool,
    from_spc: bool,
    standalone: bool,
    descriptions: Descriptions,
    popup_height: usize,
    rendered: Option<(tui::Layout, Vec<Command>)>,
    input_method: InputMethod,
}

register_plugin!(SpaceMenu);

impl ZellijPlugin for SpaceMenu {
    fn load(&mut self, configuration: BTreeMap<String, String>) {
        self.from_spc = configuration
            .get("session_manager")
            .is_none_or(|v| v != "true");
        self.standalone = configuration.get("standalone").is_some_and(|v| v == "true");
        self.descriptions = Descriptions::from_configuration(configuration);
        if !self.from_spc {
            self.page = Page::ManageSessions;
            self.refresh_sessions();
            self.schedule_session_refresh();
        }
        self.popup_height = height(self.entries().len());
        subscribe(&[
            EventType::Key,
            EventType::Mouse,
            EventType::Timer,
            EventType::TabUpdate,
            EventType::PaneUpdate,
            EventType::RunCommandResult,
            EventType::BeforeClose,
        ]);
        if self.from_spc {
            self.input_method.open();
        }
    }

    fn update(&mut self, event: Event) -> bool {
        match event {
            Event::TabUpdate(tabs) => {
                self.tabs = tabs;
                let visible = matches!(self.page, Page::TabsList | Page::PanesList);
                if visible {
                    self.resize_popup();
                }
                visible
            }
            Event::PaneUpdate(panes) => {
                self.panes = panes;
                if self.page == Page::PanesList {
                    self.resize_popup();
                    true
                } else {
                    false
                }
            }
            Event::Key(key) if key == spc_key() => {
                self.close();
                false
            }
            Event::Key(key) if key.has_no_modifiers() => self.key(key.bare_key),
            Event::Mouse(mouse) => self.mouse(mouse),
            Event::Timer(_) => self.refresh_session_page(),
            Event::RunCommandResult(code, _, stderr, context)
                if context.contains_key(codex::ACTION_CONTEXT) =>
            {
                self.codex_overview.action_completed(code, &stderr);
                self.refresh_codex_page()
            }
            Event::RunCommandResult(code, stdout, stderr, context)
                if context.contains_key(codex::CONTEXT) =>
            {
                self.codex_overview.update(code, &stdout, &stderr);
                self.refresh_codex_page()
            }
            Event::RunCommandResult(code, _, _, context) => {
                self.input_method.register(code, &context)
            }
            Event::BeforeClose => {
                self.input_method.close();
                false
            }
            _ => false,
        }
    }

    fn render(&mut self, rows: usize, cols: usize) {
        if rows == 0 || cols == 0 {
            return;
        }
        let entries = self.entries();
        let selected = self.selected.min(entries.len().saturating_sub(1));
        let layout = tui::Layout::new(rows, cols, entries.len(), selected);
        let items: Vec<_> = entries
            .iter()
            .map(|entry| tui::Item {
                key: entry.key,
                label: &entry.label,
                description: self.descriptions.get(entry.description),
                group: matches!(entry.command, Command::Menu(_)),
                current: entry.current,
            })
            .collect();
        let output = match self.page {
            Page::Codex => {
                let detail = self.codex_overview.action_error().or_else(|| {
                    match entries.get(selected)?.command {
                        Command::SelectCodex(index) => self
                            .codex_overview
                            .rows()
                            .get(index)
                            .map(|row| row.detail.as_str()),
                        _ => None,
                    }
                });
                tui::render_with_help(
                    layout,
                    self.page.title(),
                    &items,
                    selected,
                    (
                        "↑↓ Move   Enter Select   r Refresh   ← Back",
                        "↑↓  Enter  r  ←",
                    ),
                    detail,
                )
            }
            Page::ConfirmCodexStop => tui::render_with_help(
                layout,
                self.page.title(),
                &items,
                selected,
                ("y Confirm   n / Esc Cancel", "y  n  Esc"),
                Some(self.descriptions.get(Description::StopCodex)),
            ),
            Page::ManageSessions => tui::render_with_help(
                layout,
                self.page.title(),
                &items,
                selected,
                (
                    "↑↓ Move  Enter Open  x Stop/Delete  r Refresh  Esc",
                    "↑↓  Enter  x  r  Esc",
                ),
                self.session_status.as_deref(),
            ),
            Page::ConfirmSessionAction => {
                let detail = self.pending_session.as_ref().map(Session::confirmation);
                tui::render_with_help(
                    layout,
                    self.page.title(),
                    &items,
                    selected,
                    ("y Confirm   n / Esc Cancel", "y  n  Esc"),
                    detail.as_deref(),
                )
            }
            _ => tui::render(
                layout,
                self.page.title(),
                self.page.parent().is_some(),
                &items,
                selected,
            ),
        };
        print!("{}", self.input_method.mark(output));
        self.rendered = Some((layout, entries.iter().map(|entry| entry.command).collect()));
    }
}

impl SpaceMenu {
    fn refresh_codex_page(&mut self) -> bool {
        if self.page != Page::Codex {
            return false;
        }
        self.rendered = None;
        self.resize_popup();
        true
    }

    fn resize_popup(&mut self) {
        let count = self.entries().len();
        self.selected = self.selected.min(count.saturating_sub(1));
        let height = height(count);
        if self.from_spc && height != self.popup_height {
            self.popup_height = height;
            set_popup_size(WIDTH, height);
        }
    }

    fn mouse(&mut self, mouse: Mouse) -> bool {
        match mouse {
            Mouse::LeftClick(row, col) => {
                let command = self.rendered.as_ref().and_then(|(layout, commands)| {
                    commands
                        .get(layout.item_at(usize::try_from(row).ok()?, col)?)
                        .copied()
                });
                command.is_some_and(|command| self.activate(command))
            }
            Mouse::ScrollUp(lines) => {
                self.selected = self.selected.saturating_sub(lines);
                true
            }
            Mouse::ScrollDown(lines) => {
                let last = self.entries().len().saturating_sub(1);
                self.selected = self.selected.saturating_add(lines).min(last);
                true
            }
            _ => false,
        }
    }

    fn key(&mut self, key: BareKey) -> bool {
        match (self.page, key) {
            (Page::Codex, BareKey::Char('r')) => {
                self.codex_overview.reload();
                return self.refresh_codex_page();
            }
            (
                Page::ConfirmCodexStop,
                BareKey::Esc | BareKey::Backspace | BareKey::Left | BareKey::Char(' '),
            ) => {
                self.open(Page::Codex);
                return true;
            }
            (Page::ManageSessions, BareKey::Char('x') | BareKey::Delete) => {
                if let Some(session) = self.managed_sessions.get(self.selected).cloned() {
                    if session.name == MAIN_SESSION {
                        self.session_status = Some(
                            "main is managed by Erhu and cannot be stopped or deleted.".into(),
                        );
                        return true;
                    }
                    self.pending_session = Some(session);
                    self.open(Page::ConfirmSessionAction);
                    return true;
                }
                return false;
            }
            (Page::ManageSessions, BareKey::Char('r')) => {
                self.refresh_sessions();
                self.resize_popup();
                return true;
            }
            (
                Page::ConfirmSessionAction,
                BareKey::Esc | BareKey::Backspace | BareKey::Left | BareKey::Char(' '),
            ) => {
                return self.activate(Command::CancelSessionAction);
            }
            _ => {}
        }
        let entries = self.entries();
        self.selected = self.selected.min(entries.len().saturating_sub(1));
        if let BareKey::Char(key) = key
            && let Some(entry) = entries.iter().find(|entry| entry.key == Some(key))
        {
            return self.activate(entry.command);
        }
        let entry = match key {
            BareKey::Esc | BareKey::Char(' ') => {
                self.close();
                return false;
            }
            BareKey::Backspace | BareKey::Left => {
                if self.from_spc
                    && let Some(parent) = self.page.parent()
                {
                    self.open(parent);
                    return true;
                }
                return false;
            }
            BareKey::Char('j') | BareKey::Down => {
                self.selected = (self.selected + 1).min(entries.len().saturating_sub(1));
                return true;
            }
            BareKey::Char('k') | BareKey::Up => {
                self.selected = self.selected.saturating_sub(1);
                return true;
            }
            BareKey::Enter => entries.get(self.selected),
            _ => None,
        };
        entry.is_some_and(|entry| self.activate(entry.command))
    }

    fn activate(&mut self, command: Command) -> bool {
        match command {
            Command::Menu(page) => {
                self.open(page);
                true
            }
            Command::CodexLifecycle(action) => {
                self.page = Page::Codex;
                self.selected = 0;
                self.codex_overview.perform(action);
                self.refresh_codex_page()
            }
            Command::SelectCodex(index) => {
                self.selected = index;
                true
            }
            Command::FocusSession(index) => {
                self.input_method.close();
                if let Some((name, false)) = self.sessions.get(index) {
                    switch_session(Some(name));
                }
                close_self();
                false
            }
            Command::OpenManagedSession(index) => {
                self.input_method.close();
                if let Some(session) = self.managed_sessions.get(index)
                    && !session.current
                {
                    if self.standalone {
                        switch_session_and_close_current(&session.name, None, None);
                        return false;
                    }
                    switch_session(Some(&session.name));
                }
                self.close();
                false
            }
            Command::CancelSessionAction => {
                self.return_to_session_list();
                self.resize_popup();
                true
            }
            Command::ExecuteSessionAction => {
                let Some(session) = self.pending_session.clone() else {
                    return false;
                };
                let result = session.finish();
                self.return_to_session_list();
                match result {
                    Ok(()) if session.current => return false,
                    Ok(()) => {
                        self.managed_sessions
                            .retain(|entry| entry.name != session.name);
                    }
                    Err(error) => {
                        self.refresh_sessions();
                        self.session_status = Some(error);
                    }
                }
                self.resize_popup();
                true
            }
            command => {
                // A switch or detach can move the client away before Zellij unloads this popup.
                self.input_method.close();
                command.run(&self.tabs);
                close_self();
                false
            }
        }
    }

    fn open(&mut self, page: Page) {
        if page == Page::SessionsList {
            self.refresh_switch_list();
        }
        if page == Page::ManageSessions {
            self.refresh_sessions();
        }
        if page == Page::Codex {
            self.codex_overview.reload();
        }
        self.page = page;
        self.selected = 0;
        self.rendered = None;
        self.resize_popup();
        self.schedule_session_refresh();
    }

    fn schedule_session_refresh(&mut self) {
        if !self.session_refresh_pending
            && matches!(self.page, Page::SessionsList | Page::ManageSessions)
        {
            self.session_refresh_pending = true;
            set_timeout(1.0);
        }
    }

    fn refresh_session_page(&mut self) -> bool {
        self.session_refresh_pending = false;
        match self.page {
            Page::SessionsList => self.refresh_switch_list(),
            Page::ManageSessions => {
                // Keep feedback from the last action during a background refresh.
                let status = self.session_status.take();
                self.refresh_sessions();
                self.session_status = status.or(self.session_status.take());
            }
            _ => return false,
        }
        self.resize_popup();
        self.schedule_session_refresh();
        true
    }

    fn refresh_switch_list(&mut self) {
        if let Ok(snapshot) = get_session_list() {
            let sessions: Vec<_> = snapshot
                .live_sessions
                .into_iter()
                .map(|session| (session.name, session.is_current_session))
                .collect();
            if let Some((name, _)) = self.sessions.get(self.selected)
                && let Some(index) = sessions.iter().position(|(other, _)| other == name)
            {
                self.selected = index;
            }
            self.sessions = sessions;
            self.rendered = None;
        }
    }

    fn close(&mut self) {
        self.input_method.close();
        if self.standalone {
            quit_zellij();
        } else {
            close_self();
        }
    }

    fn refresh_sessions(&mut self) {
        self.rendered = None;
        match Session::list(self.standalone) {
            Ok(sessions) => {
                if let Some(selected) = self.managed_sessions.get(self.selected)
                    && let Some(index) = sessions
                        .iter()
                        .position(|session| session.name == selected.name)
                {
                    self.selected = index;
                }
                self.managed_sessions = sessions;
                self.session_status = None;
            }
            Err(error) => {
                self.managed_sessions.clear();
                self.session_status = Some(error);
            }
        }
    }

    fn return_to_session_list(&mut self) {
        self.selected = self
            .pending_session
            .take()
            .and_then(|pending| {
                self.managed_sessions
                    .iter()
                    .position(|session| session.name == pending.name)
            })
            .unwrap_or_default();
        self.page = Page::ManageSessions;
        self.rendered = None;
        self.schedule_session_refresh();
    }

    fn entries(&self) -> Vec<Entry> {
        use Command::*;
        use Page::*;

        match self.page {
            Root => vec![
                Entry::new(
                    's',
                    "Split below",
                    Description::SplitBelow,
                    Split(Direction::Down),
                ),
                Entry::new(
                    'v',
                    "Split right",
                    Description::SplitRight,
                    Split(Direction::Right),
                ),
                Entry::new('p', "Switch pane…", Description::PaneList, Menu(PanesList)),
                Entry::new('t', "Switch tab…", Description::TabList, Menu(TabsList)),
                Entry::new('n', "New tab", Description::NewTab, NewTab),
                Entry::new('w', "Pane tools", Description::Panes, Menu(Windows)),
                Entry::new('e', "Session", Description::Session, Menu(Session)),
                Entry::new('/', "Search scrollback", Description::Search, Search),
                Entry::new('c', "Codex", Description::Codex, Menu(Codex)),
                Entry::new('m', "Resource monitor", Description::Metrics, Metrics),
            ],
            Codex => {
                let mut entries: Vec<_> = self
                    .codex_overview
                    .rows()
                    .iter()
                    .enumerate()
                    .map(|(index, row)| Entry {
                        key: None,
                        label: row.title.clone(),
                        description: Description::Codex,
                        current: false,
                        command: SelectCodex(index),
                    })
                    .collect();
                if let Some(action) = self.codex_overview.action() {
                    let (description, command) = match action {
                        Lifecycle::Start => (Description::StartCodex, CodexLifecycle(action)),
                        Lifecycle::Stop => (Description::StopCodex, Menu(ConfirmCodexStop)),
                    };
                    entries.insert(
                        1,
                        Entry::new(action.key(), action.title(), description, command),
                    );
                }
                entries
            }
            ConfirmCodexStop => vec![
                Entry::new(
                    'n',
                    "Keep App Server running",
                    Description::Codex,
                    Menu(Codex),
                ),
                Entry::new(
                    'y',
                    "Stop App Server",
                    Description::StopCodex,
                    CodexLifecycle(Lifecycle::Stop),
                ),
            ],
            Windows => vec![
                Entry::new('m', "Move focus", Description::MoveFocus, Menu(PaneFocus)),
                Entry::new(
                    'r',
                    "Resize pane",
                    Description::ResizePane,
                    Menu(PaneResize),
                ),
                Entry::new(
                    'f',
                    "Toggle fullscreen",
                    Description::Fullscreen,
                    Fullscreen,
                ),
                Entry::new(
                    'a',
                    "Toggle floating panes",
                    Description::Floating,
                    Floating,
                ),
                Entry::new('x', "Close focused pane", Description::ClosePane, ClosePane),
            ],
            PaneFocus => vec![
                Entry::new(
                    'h',
                    "Focus left",
                    Description::FocusLeft,
                    MoveFocus(Direction::Left),
                ),
                Entry::new(
                    'j',
                    "Focus below",
                    Description::FocusBelow,
                    MoveFocus(Direction::Down),
                ),
                Entry::new(
                    'k',
                    "Focus above",
                    Description::FocusAbove,
                    MoveFocus(Direction::Up),
                ),
                Entry::new(
                    'l',
                    "Focus right",
                    Description::FocusRight,
                    MoveFocus(Direction::Right),
                ),
            ],
            PaneResize => vec![
                Entry::new(
                    'g',
                    "Grow pane",
                    Description::GrowPane,
                    ResizePane(Resize::Increase),
                ),
                Entry::new(
                    's',
                    "Shrink pane",
                    Description::ShrinkPane,
                    ResizePane(Resize::Decrease),
                ),
            ],
            Session => vec![
                Entry::new('n', "New session", Description::NewSession, NewSession),
                Entry::new(
                    's',
                    "Switch session…",
                    Description::SessionList,
                    Menu(SessionsList),
                ),
                Entry::new(
                    'm',
                    "Manage sessions…",
                    Description::ManageSessions,
                    Menu(ManageSessions),
                ),
                Entry::new('d', "Detach", Description::Detach, Detach),
                Entry::new('t', "Take over session", Description::Takeover, Takeover),
            ],
            SessionsList => self
                .sessions
                .iter()
                .enumerate()
                .map(|(index, (name, current))| {
                    Entry::live(
                        index,
                        name,
                        *current,
                        Description::FocusSession,
                        FocusSession(index),
                    )
                })
                .collect(),
            ManageSessions => self
                .managed_sessions
                .iter()
                .enumerate()
                .map(|(index, session)| {
                    let (status, description) = match (session.name.as_str(), session.running) {
                        (MAIN_SESSION, _) => ("Managed", Description::ProtectedSession),
                        (_, true) => ("Running", Description::StopSession),
                        (_, false) => ("Exited", Description::DeleteSession),
                    };
                    let mut entry = Entry::live(
                        index,
                        &format!("{status}  ·  {}", session.name),
                        session.current,
                        description,
                        OpenManagedSession(index),
                    );
                    entry.key = None;
                    entry
                })
                .collect(),
            ConfirmSessionAction => vec![
                Entry::new(
                    'n',
                    "Cancel",
                    Description::ManageSessions,
                    CancelSessionAction,
                ),
                Entry::new(
                    'y',
                    "Confirm",
                    Description::ManageSessions,
                    ExecuteSessionAction,
                ),
            ],
            TabsList => self
                .tabs
                .iter()
                .enumerate()
                .map(|(index, tab)| {
                    Entry::live(
                        index,
                        &tab.name,
                        tab.active,
                        Description::FocusTab,
                        FocusTab(tab.tab_id),
                    )
                })
                .collect(),
            PanesList => self
                .tabs
                .iter()
                .find(|tab| tab.active)
                .and_then(|tab| self.panes.panes.get(&tab.position))
                .into_iter()
                .flatten()
                .filter(|pane| !pane.is_plugin && !pane.is_suppressed)
                .enumerate()
                .map(|(index, pane)| {
                    Entry::live(
                        index,
                        &pane.title,
                        pane.is_focused,
                        Description::FocusPane,
                        FocusPane(PaneId::Terminal(pane.id)),
                    )
                })
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Root,
    Windows,
    Codex,
    ConfirmCodexStop,
    Session,
    SessionsList,
    ManageSessions,
    ConfirmSessionAction,
    TabsList,
    PanesList,
    PaneFocus,
    PaneResize,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Root => "Commands",
            Self::Windows => "Pane tools",
            Self::Codex => "Codex",
            Self::ConfirmCodexStop => "Confirm App Server stop",
            Self::Session => "Session",
            Self::SessionsList => "Switch session",
            Self::ManageSessions => "Manage sessions",
            Self::ConfirmSessionAction => "Confirm session action",
            Self::TabsList => "Switch tab",
            Self::PanesList => "Switch pane",
            Self::PaneFocus => "Panes / Move focus",
            Self::PaneResize => "Panes / Resize pane",
        }
    }

    fn parent(self) -> Option<Self> {
        match self {
            Self::Root => None,
            Self::Windows | Self::Session | Self::TabsList | Self::PanesList | Self::Codex => {
                Some(Self::Root)
            }
            Self::SessionsList | Self::ManageSessions => Some(Self::Session),
            Self::ConfirmSessionAction => Some(Self::ManageSessions),
            Self::ConfirmCodexStop => Some(Self::Codex),
            Self::PaneFocus | Self::PaneResize => Some(Self::Windows),
        }
    }
}

#[derive(Clone)]
struct Session {
    name: String,
    running: bool,
    current: bool,
}

impl Session {
    fn list(hide_current: bool) -> Result<Vec<Self>, String> {
        let snapshot = get_session_list()?;
        let mut running: Vec<_> = snapshot
            .live_sessions
            .into_iter()
            .filter(|session| !(hide_current && session.is_current_session))
            .map(|session| Self {
                name: session.name,
                current: session.is_current_session,
                running: true,
            })
            .collect();
        let mut exited: Vec<_> = snapshot
            .resurrectable_sessions
            .into_iter()
            .map(|(name, _)| Self {
                name,
                running: false,
                current: false,
            })
            .collect();
        running.sort_by(|a, b| a.name.cmp(&b.name));
        exited.sort_by(|a, b| a.name.cmp(&b.name));
        running.extend(exited);
        Ok(running)
    }

    fn confirmation(&self) -> String {
        if self.running {
            format!("Stop {} and end its running programs?", self.name)
        } else {
            format!("Permanently delete the saved session {}?", self.name)
        }
    }

    fn finish(&self) -> Result<(), String> {
        if !Self::list(false)?
            .iter()
            .any(|other| other.name == self.name && other.running == self.running)
        {
            return Err("Session state changed. Select the session again.".into());
        }
        if self.running {
            kill_sessions(&[&self.name])
        } else {
            delete_dead_session(&self.name)
        }
    }
}

struct Entry {
    key: Option<char>,
    label: String,
    description: Description,
    current: bool,
    command: Command,
}

impl Entry {
    fn new(key: char, label: &str, description: Description, command: Command) -> Self {
        Self {
            key: Some(key),
            label: label.to_owned(),
            description,
            current: false,
            command,
        }
    }

    fn live(
        index: usize,
        title: &str,
        active: bool,
        description: Description,
        command: Command,
    ) -> Self {
        let title: String = title
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        Self {
            key: u8::try_from(index)
                .ok()
                .filter(|index| *index < 9)
                .map(|index| char::from(b'1' + index)),
            label: title,
            description,
            current: active,
            command,
        }
    }
}

#[derive(Clone, Copy)]
enum Command {
    Menu(Page),
    SelectCodex(usize),
    CodexLifecycle(Lifecycle),
    Split(Direction),
    FocusPane(PaneId),
    MoveFocus(Direction),
    ResizePane(Resize),
    Fullscreen,
    Floating,
    ClosePane,
    NewTab,
    NewSession,
    FocusTab(usize),
    FocusSession(usize),
    OpenManagedSession(usize),
    CancelSessionAction,
    ExecuteSessionAction,
    Detach,
    Takeover,
    Search,
    Metrics,
}

impl Command {
    fn run(self, tabs: &[TabInfo]) {
        match self {
            Self::Menu(_)
            | Self::SelectCodex(_)
            | Self::CodexLifecycle(_)
            | Self::FocusSession(_)
            | Self::OpenManagedSession(_)
            | Self::CancelSessionAction
            | Self::ExecuteSessionAction => unreachable!("handled by the menu"),
            Self::Split(direction) => run_action(
                Action::NewPane {
                    direction: Some(direction),
                    pane_name: None,
                    start_suppressed: false,
                },
                BTreeMap::new(),
            ),
            Self::FocusPane(pane) => focus_pane_with_id(pane, false, false),
            Self::MoveFocus(direction) => move_focus(direction),
            Self::ResizePane(resize) => resize_focused_pane(resize),
            Self::Fullscreen => toggle_focus_fullscreen(),
            Self::Floating => toggle_floating_panes(None),
            Self::ClosePane => {
                if let Ok((_, pane)) = get_focused_pane_info() {
                    close_pane_with_id(pane);
                }
            }
            Self::NewTab => {
                new_tab(None::<&str>, None);
            }
            Self::NewSession => switch_session(None),
            Self::FocusTab(id) => {
                if let Some(tab) = tabs.iter().find(|tab| tab.tab_id == id) {
                    switch_tab_to(tab.position as u32 + 1);
                }
            }
            Self::Detach => detach(),
            Self::Takeover => disconnect_other_clients(),
            Self::Search => switch_to_input_mode(&InputMode::EnterSearch),
            Self::Metrics => {
                if let Some(executable) = std::env::var_os("ERHU_EXECUTABLE") {
                    run_action(
                        Action::NewFloatingPane {
                            command: Some(RunCommandAction {
                                command: executable.into(),
                                args: vec!["stats".into()],
                                ..Default::default()
                            }),
                            pane_name: Some("Resource monitor".into()),
                            coordinates: FloatingPaneCoordinates::new(
                                Some("10%".into()),
                                Some("10%".into()),
                                Some("80%".into()),
                                Some("80%".into()),
                                None,
                                None,
                            ),
                            near_current_pane: false,
                            no_focus: false,
                            tab_id: None,
                        },
                        BTreeMap::new(),
                    );
                }
            }
        }
    }
}

pub fn start() {
    main();
}

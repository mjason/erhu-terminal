use super::{Effect, Session};
use erhu_protocol::MAIN_SESSION;
use zellij_utils::data::{BareKey, Mouse, PaneInfo, TabInfo};

use crate::descriptions::{Description, Descriptions};
use crate::sizes::height;
use crate::tui;

#[derive(Default)]
pub struct SpaceMenu {
    page: Page,
    selected: usize,
    pub tabs: Vec<TabInfo>,
    pub panes: Vec<PaneInfo>,
    sessions: Vec<(String, bool)>,
    managed_sessions: Vec<Session>,
    pending_session: Option<Session>,
    session_status: Option<String>,
    pub effect: Option<Effect>,
    from_spc: bool,

    descriptions: Descriptions,

    rendered: Option<(tui::Layout, Vec<Command>)>,
}

impl SpaceMenu {
    pub fn new(panel: &str) -> Self {
        Self {
            page: Page::panel(panel).unwrap_or_default(),
            from_spc: true,
            ..Self::default()
        }
    }
    pub fn set_descriptions(&mut self, values: std::collections::BTreeMap<String, String>) {
        self.descriptions = Descriptions::from_configuration(values);
    }
    pub fn wants_sessions(&self) -> bool {
        matches!(self.page, Page::SessionsList | Page::ManageSessions)
    }
    pub fn sessions(&mut self, sessions: Vec<Session>) {
        self.sessions = sessions
            .iter()
            .filter(|s| s.running)
            .map(|s| (s.name.clone(), s.current))
            .collect();
        self.managed_sessions = sessions;
    }
    pub fn height(&self) -> usize {
        height(self.entries().len())
    }
    pub fn render(&mut self, rows: usize, cols: usize) -> String {
        if rows == 0 || cols == 0 {
            return String::new();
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
        self.rendered = Some((layout, entries.iter().map(|entry| entry.command).collect()));
        output
    }

    pub fn mouse(&mut self, mouse: Mouse) -> bool {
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

    pub fn key(&mut self, key: BareKey) -> bool {
        match (self.page, key) {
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
            Command::FocusSession(index) => {
                if let Some((name, false)) = self.sessions.get(index) {
                    self.effect = Some(Effect::Switch(name.clone()));
                } else {
                    self.close();
                }
                false
            }
            Command::OpenManagedSession(index) => {
                if let Some(session) = self.managed_sessions.get(index).filter(|s| !s.current) {
                    self.effect = Some(Effect::Switch(session.name.clone()));
                } else {
                    self.close();
                }
                false
            }
            Command::CancelSessionAction | Command::ExecuteSessionAction => {
                if let Some(target) = self.pending_session.take() {
                    self.selected = self
                        .managed_sessions
                        .iter()
                        .position(|s| s.name == target.name)
                        .unwrap_or_default();
                    if matches!(command, Command::ExecuteSessionAction) {
                        self.effect = Some(Effect::Remove(target));
                    }
                }
                self.page = Page::ManageSessions;
                true
            }
            Command::Run(path) => {
                self.effect = Some(Effect::Run(path));
                false
            }
            Command::FocusTab(id) => {
                self.effect = Some(Effect::Tab(id));
                false
            }
            Command::FocusPane(id) => {
                self.effect = Some(Effect::Pane(id));
                false
            }
        }
    }
    fn open(&mut self, page: Page) {
        self.page = page;
        self.selected = 0;
        self.rendered = None;
        self.session_status = None;
    }
    fn close(&mut self) {
        self.effect = Some(Effect::Close);
    }
    pub fn feedback(&mut self, status: String) {
        self.session_status = Some(status);
    }

    fn entries(&self) -> Vec<Entry> {
        use Command::*;
        use Page::*;

        match self.page {
            Root | Windows | PaneFocus | PaneResize | Session => {
                let prefix = match self.page {
                    Windows => "w",
                    PaneFocus => "wm",
                    PaneResize => "wr",
                    Session => "e",
                    _ => "",
                };
                erhu_protocol::spc::ITEMS
                    .iter()
                    .filter_map(|&(path, label)| {
                        let key = path.strip_prefix(prefix)?.as_bytes();
                        if key.len() != 1 {
                            return None;
                        }
                        let description = match path {
                            "s" => Description::SplitBelow,
                            "v" => Description::SplitRight,
                            "p" => Description::PaneList,
                            "t" => Description::TabList,
                            "n" => Description::NewTab,
                            "c" => Description::CloseTab,
                            "w" => Description::Panes,
                            "e" => Description::Session,
                            "/" => Description::Search,
                            "m" => Description::Metrics,
                            "wm" => Description::MoveFocus,
                            "wr" => Description::ResizePane,
                            "wf" => Description::Fullscreen,
                            "wa" => Description::Floating,
                            "wx" => Description::ClosePane,
                            "wmh" => Description::FocusLeft,
                            "wmj" => Description::FocusBelow,
                            "wmk" => Description::FocusAbove,
                            "wml" => Description::FocusRight,
                            "wrg" => Description::GrowPane,
                            "wrs" => Description::ShrinkPane,
                            "en" => Description::NewSession,
                            "es" => Description::SessionList,
                            "em" => Description::ManageSessions,
                            "ed" => Description::Detach,
                            "et" => Description::Takeover,
                            _ => return None,
                        };
                        let command = match path {
                            "w" => Menu(Windows),
                            "wm" => Menu(PaneFocus),
                            "wr" => Menu(PaneResize),
                            "e" => Menu(Session),
                            _ => Page::panel(path).map(Menu).unwrap_or(Run(path)),
                        };
                        Some(Entry::new(char::from(key[0]), label, description, command))
                    })
                    .collect()
            }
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
                .panes
                .iter()
                .filter(|pane| !pane.is_plugin && !pane.is_suppressed)
                .enumerate()
                .map(|(index, pane)| {
                    Entry::live(
                        index,
                        &pane.title,
                        pane.is_focused,
                        Description::FocusPane,
                        FocusPane(pane.id),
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
    fn panel(path: &str) -> Option<Self> {
        match path {
            "p" => Some(Self::PanesList),
            "t" => Some(Self::TabsList),
            "es" => Some(Self::SessionsList),
            "em" => Some(Self::ManageSessions),
            _ => None,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Root => "Commands",
            Self::Windows => "Pane tools",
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
            Self::Windows | Self::Session | Self::TabsList | Self::PanesList => Some(Self::Root),
            Self::SessionsList | Self::ManageSessions => Some(Self::Session),
            Self::ConfirmSessionAction => Some(Self::ManageSessions),
            Self::PaneFocus | Self::PaneResize => Some(Self::Windows),
        }
    }
}

impl Session {
    fn confirmation(&self) -> String {
        if self.running {
            format!("Stop {} and end its running programs?", self.name)
        } else {
            format!("Permanently delete the saved session {}?", self.name)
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
    Run(&'static str),
    FocusPane(u32),
    FocusTab(usize),
    FocusSession(usize),
    OpenManagedSession(usize),
    CancelSessionAction,
    ExecuteSessionAction,
}

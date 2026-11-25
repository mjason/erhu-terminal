use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use zellij_tile::prelude::{actions::Action, *};

const PLUGIN: &str = "zellij:erhu-spc";
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(400);

#[derive(Default)]
struct SpaceMenu {
    popup: bool,
    page: Page,
    selected: usize,
    tabs: Vec<TabInfo>,
    panes: PaneManifest,
    input_events: u64,
    pending_ctrl_d: Option<(Instant, u64)>,
}

register_plugin!(SpaceMenu);

impl ZellijPlugin for SpaceMenu {
    fn load(&mut self, configuration: BTreeMap<String, String>) {
        self.popup = configuration
            .get("popup")
            .is_some_and(|value| value == "true");
        if self.popup {
            subscribe(&[EventType::Key, EventType::TabUpdate, EventType::PaneUpdate]);
        } else {
            // Read this client's config after the launcher is registered.
            subscribe(&[EventType::Timer, EventType::InputReceived]);
            set_timeout(0.0);
        }
    }

    fn pipe(&mut self, message: PipeMessage) -> bool {
        if self.popup || message.source != PipeSource::Keybind {
            return false;
        }
        if message.name == "bind-space" {
            configure_client_bindings();
        } else if message.name == "ctrl-d" {
            self.ctrl_d();
        } else if message.name == "open" {
            open_space_menu();
        }
        false
    }

    fn update(&mut self, event: Event) -> bool {
        match event {
            Event::Timer(_) if !self.popup => {
                configure_client_bindings();
                false
            }
            Event::InputReceived => {
                self.input_events = self.input_events.wrapping_add(1);
                false
            }
            Event::TabUpdate(tabs) => {
                self.tabs = tabs;
                matches!(self.page, Page::TabsList | Page::PanesList)
            }
            Event::PaneUpdate(panes) => {
                self.panes = panes;
                self.page == Page::PanesList
            }
            Event::Key(key) if key.has_no_modifiers() => self.key(key.bare_key),
            _ => false,
        }
    }

    fn render(&mut self, rows: usize, cols: usize) {
        if rows == 0 || cols == 0 {
            return;
        }
        let entries = self.entries();
        let selected = self.selected.min(entries.len().saturating_sub(1));
        let visible = rows.saturating_sub(2);
        let start = selected.saturating_sub(visible.saturating_sub(1));
        let title = if entries.len() > visible && !entries.is_empty() {
            format!("{}  {}/{}", self.page.title(), selected + 1, entries.len())
        } else {
            self.page.title().to_owned()
        };
        print_text_with_coordinates(Text::from(title).color_all(1), 0, 0, Some(cols), None);
        for (offset, entry) in entries.iter().skip(start).take(visible).enumerate() {
            let key = entry.key.unwrap_or(' ');
            let mut text = Text::from(format!(" {key}  {}", entry.label));
            if start + offset == selected {
                text = text.selected();
            }
            print_text_with_coordinates(text, 0, offset + 1, Some(cols), None);
        }
        if rows > 1 {
            let hint = if entries.is_empty() && rows == 2 {
                "No entries · Esc close"
            } else if self.page.parent().is_some() {
                "j/k move · Enter · Backspace back · Esc"
            } else {
                "j/k move · Enter select · Esc close"
            };
            if entries.is_empty() && visible > 0 {
                print_text_with_coordinates(Text::from(" No entries"), 0, 1, Some(cols), None);
            }
            print_text_with_coordinates(Text::from(hint), 0, rows - 1, Some(cols), None);
        }
    }
}

fn configure_client_bindings() {
    // A URL-addressed pipe reaches every client instance of the launcher.
    // Address its ID to route it to the client that pressed Space.
    let space = KeyWithModifier::new(BareKey::Char(' '));
    // Recognize our binding and leave user overrides intact.
    let keybindings = read_config().keybindings;
    if keybindings.is_empty() {
        return;
    }
    let is_erhu_bind = keybindings.iter().any(|entry| {
        entry.mode == InputMode::Normal
            && entry.key == space
            && matches!(entry.actions.as_slice(), [action]
                if action.starts_with(r#"MessagePlugin "zellij:erhu-spc""#)
                    && action.contains(r#"name "bind-space""#))
    });
    let plugin_id = get_plugin_ids().plugin_id;
    let mut bindings = String::new();
    if is_erhu_bind {
        bindings.push_str(&format!(
            r#"normal {{ bind "Space" {{ MessagePluginId {plugin_id} {{ name "open"; }}; }}; }};"#
        ));
    }
    let ctrl_d = KeyWithModifier::new(BareKey::Char('d')).with_ctrl_modifier();
    for (mode, name) in [(InputMode::Locked, "locked"), (InputMode::Normal, "normal")] {
        let uses_default = keybindings.iter().any(|entry| {
            entry.mode == mode
                && entry.key == ctrl_d
                && matches!(entry.actions.as_slice(), [action]
                    if action.trim_end_matches(';').eq_ignore_ascii_case(r#"SwitchToMode "Normal""#))
        });
        if uses_default {
            bindings.push_str(&format!(
                r#"{name} {{ bind "Ctrl d" {{ MessagePluginId {plugin_id} {{ name "ctrl-d"; }}; }}; }};"#
            ));
        }
    }
    if !bindings.is_empty() {
        reconfigure(format!("keybinds {{ {bindings} }}"), false);
    }
}

fn open_space_menu() {
    open_plugin_popup_with_options(
        PLUGIN,
        BTreeMap::from([("popup".to_owned(), "true".to_owned())]),
        0,
        0,
        44,
        12,
        PopupOptions::default()
            .corner(PopupCorner::BottomLeft)
            .capture_all_keys(true)
            .outside_click(OutsideClick::Close),
    );
}

impl SpaceMenu {
    fn ctrl_d(&mut self) {
        let now = Instant::now();
        let repeated = self
            .pending_ctrl_d
            .take()
            .is_some_and(|(first, next_input)| {
                self.input_events == next_input && now.duration_since(first) <= DOUBLE_TAP_WINDOW
            });
        if repeated {
            open_space_menu();
        } else {
            switch_to_input_mode(&InputMode::Normal);
            // The mode switch itself and the next key each emit InputReceived.
            self.pending_ctrl_d = Some((now, self.input_events.wrapping_add(2)));
        }
    }

    fn key(&mut self, key: BareKey) -> bool {
        let entries = self.entries();
        self.selected = self.selected.min(entries.len().saturating_sub(1));
        let entry = match key {
            BareKey::Esc | BareKey::Char(' ') => {
                close_self();
                return false;
            }
            BareKey::Backspace | BareKey::Left => {
                if let Some(parent) = self.page.parent() {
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
            BareKey::Char(key) => entries.iter().find(|entry| entry.key == Some(key)),
            _ => None,
        };
        match entry.map(|entry| entry.command) {
            Some(Command::Menu(page)) => {
                self.open(page);
                true
            }
            Some(command) => {
                command.run();
                close_self();
                false
            }
            None => false,
        }
    }

    fn open(&mut self, page: Page) {
        self.page = page;
        self.selected = 0;
    }

    fn entries(&self) -> Vec<Entry> {
        use Command::*;
        use Page::*;

        match self.page {
            Root => vec![
                Entry::new('w', "Windows / panes", Menu(Windows)),
                Entry::new('t', "Tabs", Menu(Tabs)),
                Entry::new('s', "Session", Menu(Session)),
            ],
            Windows => vec![
                Entry::new('s', "Split below", Split(Direction::Down)),
                Entry::new('v', "Split right", Split(Direction::Right)),
                Entry::new('w', "Switch pane…", Menu(PanesList)),
                Entry::new('f', "Toggle fullscreen", Fullscreen),
                Entry::new('x', "Close focused pane", ClosePane),
            ],
            Tabs => vec![
                Entry::new('n', "New tab", NewTab),
                Entry::new('t', "Switch tab…", Menu(TabsList)),
            ],
            Session => vec![Entry::new('d', "Detach", Detach)],
            TabsList => self
                .tabs
                .iter()
                .enumerate()
                .map(|(index, tab)| {
                    Entry::live(
                        index,
                        &tab.name,
                        tab.active,
                        FocusTab(tab.position as u32 + 1),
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
    Tabs,
    Session,
    TabsList,
    PanesList,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Root => "SPC",
            Self::Windows => "SPC w  Windows",
            Self::Tabs => "SPC t  Tabs",
            Self::Session => "SPC s  Session",
            Self::TabsList => "SPC t t  Switch tab",
            Self::PanesList => "SPC w w  Switch pane",
        }
    }

    fn parent(self) -> Option<Self> {
        match self {
            Self::Root => None,
            Self::Windows | Self::Tabs | Self::Session => Some(Self::Root),
            Self::TabsList => Some(Self::Tabs),
            Self::PanesList => Some(Self::Windows),
        }
    }
}

struct Entry {
    key: Option<char>,
    label: String,
    command: Command,
}

impl Entry {
    fn new(key: char, label: &str, command: Command) -> Self {
        Self {
            key: Some(key),
            label: label.to_owned(),
            command,
        }
    }

    fn live(index: usize, title: &str, active: bool, command: Command) -> Self {
        let title: String = title
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let marker = if active { " [current]" } else { "" };
        Self {
            key: u8::try_from(index)
                .ok()
                .filter(|index| *index < 9)
                .map(|index| char::from(b'1' + index)),
            label: format!("{title}{marker}"),
            command,
        }
    }
}

#[derive(Clone, Copy)]
enum Command {
    Menu(Page),
    Split(Direction),
    FocusPane(PaneId),
    Fullscreen,
    ClosePane,
    NewTab,
    FocusTab(u32),
    Detach,
}

impl Command {
    fn run(self) {
        match self {
            Self::Menu(_) => unreachable!("submenu handled by the menu"),
            Self::Split(direction) => run_action(
                Action::NewPane {
                    direction: Some(direction),
                    pane_name: None,
                    start_suppressed: false,
                },
                BTreeMap::new(),
            ),
            Self::FocusPane(pane) => focus_pane_with_id(pane, false, false),
            Self::Fullscreen => toggle_focus_fullscreen(),
            Self::ClosePane => {
                if let Ok((_, pane)) = get_focused_pane_info() {
                    close_pane_with_id(pane);
                }
            }
            Self::NewTab => {
                new_tab(None::<&str>, None);
            }
            Self::FocusTab(index) => switch_tab_to(index),
            Self::Detach => detach(),
        }
    }
}

pub fn start() {
    main();
}

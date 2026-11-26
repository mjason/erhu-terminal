use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use zellij_tile::prelude::{actions::Action, *};

use crate::descriptions::{Description, Descriptions};
use crate::tui;

const PLUGIN_ALIAS: &str = "erhu-spc";
const PLUGIN: &str = "zellij:erhu-spc";
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(400);

#[derive(Default)]
struct SpaceMenu {
    popup: bool,
    page: Page,
    selected: usize,
    tabs: Vec<TabInfo>,
    panes: PaneManifest,
    descriptions: Descriptions,
    popup_height: usize,
    rendered: Option<(tui::Layout, Vec<Command>)>,
    input_events: u64,
    pending_ctrl_d: Option<(Instant, u64)>,
}

register_plugin!(SpaceMenu);

impl ZellijPlugin for SpaceMenu {
    fn load(&mut self, configuration: BTreeMap<String, String>) {
        self.popup = configuration
            .get("popup")
            .is_some_and(|value| value == "true");
        self.descriptions = Descriptions::from_configuration(configuration);
        if self.popup {
            self.popup_height = tui::height(self.entries().len());
            subscribe(&[
                EventType::Key,
                EventType::Mouse,
                EventType::TabUpdate,
                EventType::PaneUpdate,
            ]);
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
            self.open_space_menu();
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
            Event::Key(key) if key.has_no_modifiers() => self.key(key.bare_key),
            Event::Mouse(mouse) => self.mouse(mouse),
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
        print!(
            "{}",
            tui::render(
                layout,
                self.page.title(),
                self.page.parent().is_some(),
                &items,
                selected
            )
        );
        self.rendered = Some((layout, entries.iter().map(|entry| entry.command).collect()));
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
                if [PLUGIN_ALIAS, PLUGIN].iter().any(|name| action.starts_with(&format!(r#"MessagePlugin "{name}""#)))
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

impl SpaceMenu {
    fn open_space_menu(&self) {
        let mut configuration = self.descriptions.configuration();
        configuration.insert("popup".to_owned(), "true".to_owned());
        open_plugin_popup_with_options(
            PLUGIN,
            configuration,
            0,
            0,
            tui::WIDTH,
            tui::height(self.entries().len()),
            PopupOptions::default()
                .corner(PopupCorner::BottomRight)
                .capture_all_keys(true)
                .outside_click(OutsideClick::Close),
        );
    }

    fn resize_popup(&mut self) {
        let count = self.entries().len();
        self.selected = self.selected.min(count.saturating_sub(1));
        let height = tui::height(count);
        if height != self.popup_height {
            self.popup_height = height;
            set_popup_size(tui::WIDTH, height);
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

    fn ctrl_d(&mut self) {
        let now = Instant::now();
        let repeated = self
            .pending_ctrl_d
            .take()
            .is_some_and(|(first, next_input)| {
                self.input_events == next_input && now.duration_since(first) <= DOUBLE_TAP_WINDOW
            });
        if repeated {
            self.open_space_menu();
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
        entry.is_some_and(|entry| self.activate(entry.command))
    }

    fn activate(&mut self, command: Command) -> bool {
        match command {
            Command::Menu(page) => {
                self.open(page);
                true
            }
            command => {
                command.run(&self.tabs);
                close_self();
                false
            }
        }
    }

    fn open(&mut self, page: Page) {
        self.page = page;
        self.selected = 0;
        self.rendered = None;
        self.resize_popup();
    }

    fn entries(&self) -> Vec<Entry> {
        use Command::*;
        use Page::*;

        match self.page {
            Root => vec![
                Entry::new('w', "Panes", Description::Panes, Menu(Windows)),
                Entry::new('t', "Tabs", Description::Tabs, Menu(Tabs)),
                Entry::new('s', "Session", Description::Session, Menu(Session)),
            ],
            Windows => vec![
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
                Entry::new('w', "Switch pane…", Description::PaneList, Menu(PanesList)),
                Entry::new(
                    'f',
                    "Toggle fullscreen",
                    Description::Fullscreen,
                    Fullscreen,
                ),
                Entry::new('x', "Close focused pane", Description::ClosePane, ClosePane),
            ],
            Tabs => vec![
                Entry::new('n', "New tab", Description::NewTab, NewTab),
                Entry::new('t', "Switch tab…", Description::TabList, Menu(TabsList)),
            ],
            Session => vec![Entry::new('d', "Detach", Description::Detach, Detach)],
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
    Tabs,
    Session,
    TabsList,
    PanesList,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Root => "Commands",
            Self::Windows => "Panes",
            Self::Tabs => "Tabs",
            Self::Session => "Session",
            Self::TabsList => "Tabs / Switch tab",
            Self::PanesList => "Panes / Switch pane",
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
    Split(Direction),
    FocusPane(PaneId),
    Fullscreen,
    ClosePane,
    NewTab,
    FocusTab(usize),
    Detach,
}

impl Command {
    fn run(self, tabs: &[TabInfo]) {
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
            Self::FocusTab(id) => {
                if let Some(tab) = tabs.iter().find(|tab| tab.tab_id == id) {
                    switch_tab_to(tab.position as u32 + 1);
                }
            }
            Self::Detach => detach(),
        }
    }
}

pub fn start() {
    main();
}

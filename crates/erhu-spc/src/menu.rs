use std::collections::BTreeMap;

use zellij_tile::prelude::{actions::Action, *};

use crate::descriptions::{Description, Descriptions};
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
    descriptions: Descriptions,
    popup_height: usize,
    rendered: Option<(tui::Layout, Vec<Command>)>,
}

register_plugin!(SpaceMenu);

impl ZellijPlugin for SpaceMenu {
    fn load(&mut self, configuration: BTreeMap<String, String>) {
        self.descriptions = Descriptions::from_configuration(configuration);
        self.popup_height = height(self.entries().len());
        subscribe(&[
            EventType::Key,
            EventType::Mouse,
            EventType::TabUpdate,
            EventType::PaneUpdate,
        ]);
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
                close_self();
                false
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

impl SpaceMenu {
    fn resize_popup(&mut self) {
        let count = self.entries().len();
        self.selected = self.selected.min(count.saturating_sub(1));
        let height = height(count);
        if height != self.popup_height {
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
        let entries = self.entries();
        self.selected = self.selected.min(entries.len().saturating_sub(1));
        if let BareKey::Char(key) = key
            && let Some(entry) = entries.iter().find(|entry| entry.key == Some(key))
        {
            return self.activate(entry.command);
        }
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
    Session,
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
            Self::Session => "Session",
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
            Self::PaneFocus | Self::PaneResize => Some(Self::Windows),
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
    MoveFocus(Direction),
    ResizePane(Resize),
    Fullscreen,
    Floating,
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

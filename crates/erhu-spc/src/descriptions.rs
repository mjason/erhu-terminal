use std::collections::BTreeMap;

const PREFIX: &str = "description.";

#[derive(Clone, Copy)]
pub enum Description {
    Panes,
    Session,
    SplitBelow,
    SplitRight,
    PaneList,
    MoveFocus,
    FocusLeft,
    FocusBelow,
    FocusAbove,
    FocusRight,
    ResizePane,
    GrowPane,
    ShrinkPane,
    Fullscreen,
    Floating,
    ClosePane,
    NewTab,
    TabList,
    SessionList,
    NewSession,
    FocusSession,
    ManageSessions,
    StopSession,
    DeleteSession,
    ProtectedSession,
    Takeover,
    Search,
    Codex,
    StartCodex,
    StopCodex,
    Metrics,
    Detach,
    FocusPane,
    FocusTab,
}

impl Description {
    fn text(self) -> (&'static str, &'static str) {
        match self {
            Self::Panes => (
                "panes",
                "Move focus, resize, float, or close panes in the current tab.",
            ),
            Self::Session => (
                "session",
                "Switch sessions, manage saved sessions, or detach.",
            ),
            Self::SplitBelow => (
                "split-below",
                "Open another terminal below the focused pane.",
            ),
            Self::SplitRight => (
                "split-right",
                "Open another terminal to the right of the focused pane.",
            ),
            Self::PaneList => ("pane-list", "Choose a terminal pane in the current tab."),
            Self::MoveFocus => ("move-focus", "Move focus to a neighboring pane."),
            Self::FocusLeft => ("focus-left", "Focus the pane to the left."),
            Self::FocusBelow => ("focus-below", "Focus the pane below."),
            Self::FocusAbove => ("focus-above", "Focus the pane above."),
            Self::FocusRight => ("focus-right", "Focus the pane to the right."),
            Self::ResizePane => ("resize-pane", "Adjust the size of the focused pane."),
            Self::GrowPane => ("grow-pane", "Increase the size of the focused pane."),
            Self::ShrinkPane => ("shrink-pane", "Decrease the size of the focused pane."),
            Self::Fullscreen => (
                "fullscreen",
                "Toggle between the focused pane and the full layout.",
            ),
            Self::Floating => (
                "floating",
                "Show or hide floating panes in the current tab.",
            ),
            Self::ClosePane => (
                "close-pane",
                "Close the focused pane and end the program running in it.",
            ),
            Self::NewTab => ("new-tab", "Start a new tab with a terminal and focus it."),
            Self::TabList => ("tab-list", "Choose a tab from the current session."),
            Self::SessionList => ("session-list", "Choose a running Erhu session."),
            Self::NewSession => (
                "new-session",
                "Create and switch to a session with a generated name.",
            ),
            Self::FocusSession => (
                "focus-session",
                "Switch this client to the selected session.",
            ),
            Self::ManageSessions => (
                "manage-sessions",
                "Open the session manager to switch, stop, or delete saved sessions.",
            ),
            Self::StopSession => (
                "stop-session",
                "Enter connects. Press x or Delete to stop the session and its programs.",
            ),
            Self::DeleteSession => (
                "delete-session",
                "Enter restores. Press x or Delete to remove the saved session.",
            ),
            Self::ProtectedSession => (
                "protected-session",
                "Erhu manages main. Enter connects to it.",
            ),
            Self::Takeover => (
                "takeover",
                "Disconnect all other clients from this session.",
            ),
            Self::Search => (
                "search",
                "Search this pane's output. Enter confirms, n/p jump, Esc exits.",
            ),
            Self::Codex => (
                "codex",
                "View App Server status and recent Codex conversations.",
            ),
            Self::StartCodex => ("codex-start", "Start the shared Codex App Server."),
            Self::StopCodex => (
                "codex-stop",
                "Stop the shared App Server and interrupt all running Codex turns.",
            ),
            Self::Metrics => (
                "metrics",
                "View CPU usage by logical core, system memory, and supported GPUs.",
            ),
            Self::Detach => (
                "detach",
                "Disconnect this client. The session and its programs keep running.",
            ),
            Self::FocusPane => ("focus-pane", "Move keyboard focus to this terminal pane."),
            Self::FocusTab => ("focus-tab", "Switch the workspace to this tab."),
        }
    }
}

#[derive(Default)]
pub struct Descriptions(BTreeMap<String, String>);

impl Descriptions {
    pub fn from_configuration(configuration: BTreeMap<String, String>) -> Self {
        Self(
            configuration
                .into_iter()
                .filter(|(key, _)| key.starts_with(PREFIX))
                .collect(),
        )
    }

    pub fn get(&self, description: Description) -> &str {
        let (key, fallback) = description.text();
        self.0
            .get(&format!("{PREFIX}{key}"))
            .map(String::as_str)
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(fallback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_only_descriptions_and_falls_back_to_english() {
        let descriptions = Descriptions::from_configuration(BTreeMap::from([
            ("description.panes".into(), "切换终端窗格".into()),
            ("description.tab-list".into(), "  ".into()),
            ("tabs".into(), "ignored".into()),
        ]));
        assert_eq!(descriptions.get(Description::Panes), "切换终端窗格");
        assert_eq!(
            descriptions.get(Description::TabList),
            Description::TabList.text().1
        );
        assert!(!descriptions.0.contains_key("tabs"));
    }

    #[test]
    fn each_command_has_a_distinct_description_key() {
        let descriptions = [
            Description::Panes,
            Description::Session,
            Description::SplitBelow,
            Description::SplitRight,
            Description::PaneList,
            Description::MoveFocus,
            Description::FocusLeft,
            Description::FocusBelow,
            Description::FocusAbove,
            Description::FocusRight,
            Description::ResizePane,
            Description::GrowPane,
            Description::ShrinkPane,
            Description::Fullscreen,
            Description::Floating,
            Description::ClosePane,
            Description::NewTab,
            Description::TabList,
            Description::SessionList,
            Description::NewSession,
            Description::FocusSession,
            Description::ManageSessions,
            Description::StopSession,
            Description::DeleteSession,
            Description::ProtectedSession,
            Description::Takeover,
            Description::Search,
            Description::Codex,
            Description::StartCodex,
            Description::StopCodex,
            Description::Metrics,
            Description::Detach,
            Description::FocusPane,
            Description::FocusTab,
        ];
        let mut keys = std::collections::BTreeSet::new();
        for description in descriptions {
            let (key, text) = description.text();
            assert!(keys.insert(key));
            assert!(!text.is_empty());
        }
    }
}

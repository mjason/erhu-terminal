use std::collections::BTreeMap;

const PREFIX: &str = "description.";

#[derive(Clone, Copy)]
pub enum Description {
    Panes,
    Tabs,
    Session,
    SplitBelow,
    SplitRight,
    PaneList,
    Fullscreen,
    ClosePane,
    NewTab,
    TabList,
    Detach,
    FocusPane,
    FocusTab,
}

impl Description {
    fn text(self) -> (&'static str, &'static str) {
        match self {
            Self::Panes => (
                "panes",
                "Split the workspace, switch panes, or expand the focused pane.",
            ),
            Self::Tabs => ("tabs", "Open a new tab or switch among the session's tabs."),
            Self::Session => ("session", "Leave this session running in the background."),
            Self::SplitBelow => (
                "split-below",
                "Open another terminal below the focused pane.",
            ),
            Self::SplitRight => (
                "split-right",
                "Open another terminal to the right of the focused pane.",
            ),
            Self::PaneList => ("pane-list", "Choose a terminal pane in the current tab."),
            Self::Fullscreen => (
                "fullscreen",
                "Toggle between the focused pane and the full layout.",
            ),
            Self::ClosePane => (
                "close-pane",
                "Close the focused pane and end the program running in it.",
            ),
            Self::NewTab => ("new-tab", "Start a new tab with a terminal and focus it."),
            Self::TabList => ("tab-list", "Choose a tab from the current session."),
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

    pub fn configuration(&self) -> BTreeMap<String, String> {
        self.0.clone()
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
            ("description.tabs".into(), "  ".into()),
            ("tabs".into(), "ignored".into()),
        ]));
        assert_eq!(descriptions.get(Description::Panes), "切换终端窗格");
        assert_eq!(
            descriptions.get(Description::Tabs),
            Description::Tabs.text().1
        );
        assert!(!descriptions.configuration().contains_key("tabs"));
    }

    #[test]
    fn each_command_has_a_distinct_description_key() {
        let descriptions = [
            Description::Panes,
            Description::Tabs,
            Description::Session,
            Description::SplitBelow,
            Description::SplitRight,
            Description::PaneList,
            Description::Fullscreen,
            Description::ClosePane,
            Description::NewTab,
            Description::TabList,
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

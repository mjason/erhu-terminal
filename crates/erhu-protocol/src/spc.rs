//! The order and shortcut paths are shared by the terminal menu and native clients.
//! Only leaves may be dispatched. No part of a shortcut is sent to a PTY.
pub const ITEMS: &[(&str, &str)] = &[
    ("s", "Split below"),
    ("v", "Split right"),
    ("p", "Switch pane…"),
    ("t", "Switch tab…"),
    ("n", "New tab"),
    ("c", "Close tab"),
    ("w", "Pane tools"),
    ("e", "Session"),
    ("/", "Search scrollback"),
    ("m", "Resource monitor"),
    ("wm", "Move focus"),
    ("wr", "Resize pane"),
    ("wf", "Toggle fullscreen"),
    ("wa", "Toggle floating panes"),
    ("wx", "Close focused pane"),
    ("wmh", "Focus left"),
    ("wmj", "Focus below"),
    ("wmk", "Focus above"),
    ("wml", "Focus right"),
    ("wrg", "Grow pane"),
    ("wrs", "Shrink pane"),
    ("en", "New session"),
    ("es", "Switch session…"),
    ("em", "Manage sessions…"),
    ("ed", "Detach"),
    ("et", "Take over session"),
];

pub fn is_leaf(path: &str) -> bool {
    ITEMS.iter().any(|(key, _)| *key == path)
        && !ITEMS
            .iter()
            .any(|(key, _)| key.len() > path.len() && key.starts_with(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_paths_are_unique_and_reachable() {
        let mut keys = std::collections::HashSet::new();
        for &(path, _) in ITEMS {
            assert!(keys.insert(path));
            assert!(path.len() == 1 || keys.contains(&path[..path.len() - 1]));
            assert_eq!(is_leaf(path), !matches!(path, "w" | "e" | "wm" | "wr"));
        }
        for path in ["", "w\n", "unknown", "n\r", "wxn"] {
            assert!(!is_leaf(path));
        }
    }
}

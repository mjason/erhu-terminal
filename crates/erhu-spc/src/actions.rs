use std::collections::BTreeMap;
use zellij_tile::prelude::{
    actions::{Action, RunCommandAction},
    *,
};

// Executed with the invoking client as context, from either the popup or the launcher.
pub fn run(path: &str) {
    match path {
        "s" | "v" => run_action(
            Action::NewPane {
                direction: Some(if path == "s" {
                    Direction::Down
                } else {
                    Direction::Right
                }),
                pane_name: None,
                start_suppressed: false,
            },
            BTreeMap::new(),
        ),
        "wmh" => move_focus(Direction::Left),
        "wmj" => move_focus(Direction::Down),
        "wmk" => move_focus(Direction::Up),
        "wml" => move_focus(Direction::Right),
        "wrg" => resize_focused_pane(Resize::Increase),
        "wrs" => resize_focused_pane(Resize::Decrease),
        "wf" => toggle_focus_fullscreen(),
        "wa" => toggle_floating_panes(None),
        "wx" => {
            if let Ok((_, pane)) = get_focused_pane_info() {
                close_pane_with_id(pane);
            }
        }
        "n" => {
            new_tab(None::<&str>, None);
        }
        "c" => close_focused_tab(),
        "en" => switch_session(None),
        "ed" => detach(),
        "et" => disconnect_other_clients(),
        "/" => switch_to_input_mode(&InputMode::EnterSearch),
        "m" => {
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
        _ => {}
    }
}

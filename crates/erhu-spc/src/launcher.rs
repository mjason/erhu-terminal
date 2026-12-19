use std::collections::BTreeMap;

use zellij_tile::prelude::{actions::Action, *};

use crate::sizes::{MAX_ITEMS, WIDTH, height};

#[derive(Default)]
struct Launcher {
    configuration: BTreeMap<String, String>,
}

register_shared_plugin!(Launcher);

impl ZellijSharedPlugin for Launcher {
    fn load(&mut self, configuration: BTreeMap<String, String>) {
        self.configuration = configuration;
        subscribe(&[EventType::InitialKeybinds]);
    }

    fn update(&mut self, event: Event, context: EventContext) -> RenderResponse {
        if let Event::InitialKeybinds(bindings) = event
            && context.client_id.is_some()
        {
            configure_client_bindings(bindings);
        }
        RenderResponse::Nothing
    }

    fn pipe(&mut self, message: PipeMessage, context: EventContext) -> RenderResponse {
        if message.source == PipeSource::Keybind && context.client_id.is_some() {
            if message.name == "erhu-spc-open" {
                self.open_space_menu(None);
            } else if message.name == "native-spc"
                && let Some(path) = message.payload.as_deref()
                && erhu_protocol::spc::is_leaf(path)
            {
                match path {
                    "p" | "t" | "es" | "em" => self.open_space_menu(Some(path)),
                    _ => crate::actions::run(path),
                }
            }
        }
        RenderResponse::Nothing
    }
}

fn configure_client_bindings(keybindings: KeybindsVec) {
    // An ID-addressed pipe carries the client that pressed Ctrl-D.
    // Zellij omits pipe parameters from this event, so the trailing mode action marks our binding.
    let key = KeyWithModifier::new(BareKey::Char('d')).with_ctrl_modifier();
    let plugin_id = get_plugin_ids().plugin_id;
    let bindings: String = keybindings
        .into_iter()
        .filter(|(_, keys)| {
            keys.iter().any(|(bound_key, actions)| {
                *bound_key == key
                    && matches!(
                        actions.as_slice(),
                        [
                            Action::KeybindPipe { .. },
                            Action::SwitchToMode {
                                input_mode: InputMode::Locked,
                            }
                        ]
                    )
            })
        })
        .map(|(mode, _)| {
            let mode = format!("{mode:?}").to_ascii_lowercase();
            format!(
                r#"{mode} {{ bind "Ctrl d" {{ MessagePluginId {plugin_id} {{ name "erhu-spc-open"; }}; }}; }};"#
            )
        })
        .collect();
    if !bindings.is_empty() {
        reconfigure(format!("keybinds {{ {bindings} }}"), false);
    }
}

impl Launcher {
    fn open_space_menu(&self, panel: Option<&str>) {
        let mut config = self.configuration.clone();
        if let Some(panel) = panel {
            config.insert("native_spc_panel".into(), panel.into());
        }
        open_plugin_popup_with_options(
            "zellij:erhu-spc-menu",
            config,
            0,
            0,
            WIDTH,
            height(MAX_ITEMS),
            PopupOptions::default()
                .corner(PopupCorner::BottomRight)
                .capture_all_keys(true)
                .outside_click(OutsideClick::Close),
        );
    }
}

pub fn start() {
    main();
}

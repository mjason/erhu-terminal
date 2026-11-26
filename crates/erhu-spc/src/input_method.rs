use std::collections::BTreeMap;
use std::fmt::Write;

use erhu_protocol::{INPUT_METHOD_MARKER, INPUT_METHOD_SCOPE_LEN};
use zellij_tile::prelude::*;

const OPEN: &str = "erhu-input-method-open";

#[derive(Default)]
pub struct InputMethod {
    scope: Option<String>,
    registered: bool,
}

impl InputMethod {
    pub fn open(&mut self) {
        let mut random = [0; INPUT_METHOD_SCOPE_LEN / 2];
        if getrandom::fill(&mut random).is_err() {
            return;
        }
        let mut scope = String::with_capacity(INPUT_METHOD_SCOPE_LEN);
        for byte in random {
            let _ = write!(scope, "{byte:02x}");
        }
        notify(
            "ascii",
            &scope,
            BTreeMap::from([(OPEN.into(), String::new())]),
        );
        self.scope = Some(scope);
    }

    pub fn register(&mut self, exit_code: Option<i32>, context: &BTreeMap<String, String>) -> bool {
        if context.contains_key(OPEN) && self.scope.is_some() {
            self.registered = exit_code == Some(0);
            if !self.registered {
                self.scope = None;
            }
            return self.registered;
        }
        false
    }

    pub fn mark(&self, output: String) -> String {
        // The OSC 8 link lives in this client's popup only; the QUIC bridge strips it.
        if self.registered
            && let Some(scope) = &self.scope
        {
            output.replacen(
                " SPC ",
                &format!("{INPUT_METHOD_MARKER}{scope}\x1b\\ SPC \x1b]8;;\x1b\\"),
                1,
            )
        } else {
            output
        }
    }

    pub fn close(&mut self) {
        if let Some(scope) = self.scope.take() {
            notify("restore", &scope, BTreeMap::new());
        }
        self.registered = false;
    }
}

fn notify(state: &str, scope: &str, context: BTreeMap<String, String>) {
    let executable = format!("/proc/{}/exe", get_plugin_ids().zellij_pid);
    run_command(&[&executable, "__input-method", state, scope], context);
}

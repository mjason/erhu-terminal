use super::*;
use std::{collections::VecDeque, sync::OnceLock};

struct Saved {
    root: PathBuf,
    expires: u64,
    value: Value,
}
static STATE: OnceLock<Mutex<VecDeque<Saved>>> = OnceLock::new();
const DAY: u64 = 86400 * 1000;

// Scoped to this authenticated service process. Never write voice drafts to disk.
pub(super) fn save(root: &Path, v: &Value) -> Result<Value> {
    let mut value = v.clone();
    ensure!(
        v["project"] == root.to_str().context("Invalid project")? && v["layout"].is_object(),
        "Project mismatch"
    );
    ensure!(
        serde_json::to_vec(v)?.len() <= 256 * 1024,
        "Handoff is too large"
    );
    let address = &v["address"];
    let rows: Value = serde_json::from_slice(&tasks::inspect("tasks", b"{}", None)?)?;
    ensure!(
        rows.as_array().is_some_and(|list| list
            .iter()
            .any(|row| row["instance"] == address["instance"]
                && row["session"] == address["session"]
                && row["tab"] == address["tab"])),
        "The terminal session changed"
    );
    let time = repository::now();
    value["time"] = json!(time);
    let mut state = STATE.get_or_init(Default::default).lock().unwrap();
    state.retain(|s| {
        s.expires > time && (s.root != root || s.value["address"]["session"] != address["session"])
    });
    state.push_front(Saved {
        root: root.into(),
        expires: time.saturating_add(DAY),
        value,
    });
    state.truncate(12);
    Ok(json!({"message":"OK"}))
}
pub(crate) fn list_handoffs(action: &str, data: &[u8], limit: Option<&Path>) -> Result<Vec<u8>> {
    let limit = limit.map(Path::canonicalize).transpose()?;
    let v: Value = serde_json::from_slice(data)?;
    let mut state = STATE.get_or_init(Default::default).lock().unwrap();
    let time = repository::now();
    state.retain(|s| {
        s.expires > time
            && !(action == "forgetHandoff"
                && s.value["time"] == v["time"]
                && s.value["project"] == v["project"])
    });
    let rows: Vec<_> = state
        .iter()
        .filter(|s| limit.as_ref().is_none_or(|p| s.root.starts_with(p)))
        .map(|s| &s.value)
        .collect();
    Ok(serde_json::to_vec(&rows)?)
}

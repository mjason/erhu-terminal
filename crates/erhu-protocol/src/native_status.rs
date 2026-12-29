use serde::{Deserialize, Serialize};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;

// CliAssets forwards terminal program and version to the exact Zellij client.
// Only pass a private bridge directory name across that boundary.
pub const EXTERNAL_PROGRAM: &str = "erhu-external-status-v1";
pub const PROGRAM: &str = "erhu-native-status-v1";
pub fn runtime_directory(uid: u32) -> PathBuf {
    let mut hash = DefaultHasher::new();
    std::env::var_os("ZELLIJ_SOCKET_DIR").hash(&mut hash);
    std::env::temp_dir().join(format!("erhu-{uid}-{:x}", hash.finish()))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Tab {
    pub id: u64,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<TabActivity>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TabActivity {
    pub state: TabActivityState,
    pub app: Option<String>,
    pub progress: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TabActivityState {
    Working,
    Blocked,
    Done,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct View {
    #[serde(default)]
    pub can_move_tab: bool,
    pub session: String,
    pub active_tab_id: u64,
    #[serde(default)]
    pub external_status: bool,
    pub bar_row: Option<usize>,
    #[serde(default)]
    pub spc_pane: Option<u32>,
    pub tabs: Vec<Tab>,
}

#[derive(Serialize, Deserialize)]
pub enum LocalEvent {
    View(View),
    Result { id: u32, status: String },
}

/// Only accepted on the native status channel for the attached terminal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskInput {
    pub instance: String,
    pub pane: u32,
    pub process: String,
    pub cwd: String,
    pub text: String,
    pub bracketed: bool,
    pub generation: Option<u64>,
    pub ended: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub enum LocalCommand {
    TaskInput {
        id: u32,
        tab: u64,
        input: TaskInput,
    },
    Enable,
    Tab {
        id: u32,
        tab: u64,
        action: TabAction,
    },
    Select {
        id: u32,
        tab: u64,
    },
    Spc {
        id: u32,
        tab: u64,
        pane: u32,
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TabAction {
    Move { anchor: u64, after: bool },
    Rename(String),
    Close,
}

/// Calculate the gap after removing the source, using positions at execution time.
pub fn insertion_index(source: usize, anchor: usize, after: bool) -> usize {
    if source == anchor {
        return source;
    }
    anchor - usize::from(source < anchor) + usize::from(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_preserve_every_other_pair() {
        for n in 2..12 {
            for source in 0..n {
                for anchor in 0..n {
                    for after in [false, true] {
                        let mut ids: Vec<_> = (0..n).collect();
                        ids.remove(source);
                        let index = insertion_index(source, anchor, after);
                        ids.insert(index, source);
                        if source == anchor {
                            assert_eq!(source, index);
                        } else {
                            assert_eq!(
                                ids.iter().position(|id| *id == anchor).unwrap()
                                    + usize::from(after),
                                index + usize::from(!after)
                            );
                        }
                        ids.remove(index);
                        assert!(ids.is_sorted());
                    }
                }
            }
        }
    }
}

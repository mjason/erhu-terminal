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

#[derive(Serialize, Deserialize)]
pub enum LocalCommand {
    Enable,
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

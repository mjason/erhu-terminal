use serde::{Deserialize, Serialize};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;

// CliAssets forwards terminal program and version to the exact Zellij client.
// Only pass a private bridge directory name across that boundary.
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
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub session: String,
    pub active_tab_id: u64,
    pub bar_row: Option<usize>,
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
    Select { id: u32, tab: u64 },
}

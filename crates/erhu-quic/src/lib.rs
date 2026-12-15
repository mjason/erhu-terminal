mod client;
pub mod files;
pub mod input_method;
mod native_status;
mod server;
pub mod session_status;
mod sessions;
mod stream;
mod tls;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use erhu_protocol::TOKEN_LEN;

const TERMINAL_TYPE: &str = "xterm-256color";

pub use client::{Connect, Remote, connect, list_sessions};
pub use erhu_protocol::MAIN_SESSION;
pub use server::{Service, serve};
pub use sessions::SessionList;

fn read_token(path: &Path) -> Result<[u8; TOKEN_LEN]> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read token file {}", path.display()))?;
    let text = text.trim();
    ensure!(
        text.len() == TOKEN_LEN * 2 && text.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "token file must contain 64 hexadecimal characters"
    );
    let mut token = [0; TOKEN_LEN];
    for (index, byte) in token.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)?;
    }
    Ok(token)
}

mod workspace;

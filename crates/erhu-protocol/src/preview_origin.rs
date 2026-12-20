use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const TERMINAL_PROGRAM: &str = "erhu-terminal-v1";
const MAX_AGE: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum Origin {
    Bridge(String),
    Local,
    Ambiguous,
}

pub fn bridge_name<'a>(program: &str, version: &'a str) -> Option<&'a str> {
    if matches!(
        program,
        TERMINAL_PROGRAM | crate::native_status::PROGRAM | crate::native_status::EXTERNAL_PROGRAM
    ) && version.strip_prefix("c-").is_some_and(|id| {
        !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
    }) {
        Some(version)
    } else {
        None
    }
}

pub fn path(runtime: &Path, session: &str, pane: u32) -> io::Result<PathBuf> {
    crate::validate_name(session)?;
    Ok(runtime.join(format!("preview-{session}-{pane}")))
}

fn open(path: &Path, create: bool) -> io::Result<Option<File>> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => {
            file.lock()?;
            Ok(Some(file))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn recent(file: &mut File) -> io::Result<Option<Origin>> {
    if !file
        .metadata()?
        .modified()?
        .elapsed()
        .is_ok_and(|age| age <= MAX_AGE)
    {
        return Ok(None);
    }
    let mut value = String::new();
    file.take(68).read_to_string(&mut value)?;
    Ok(match value.as_str() {
        "" => None,
        "-" => Some(Origin::Local),
        "?" => Some(Origin::Ambiguous),
        name => bridge_name(TERMINAL_PROGRAM, name).map(|name| Origin::Bridge(name.to_owned())),
    })
}

// Update before forwarding Enter. Distinct submissions still waiting to be
// claimed in a shared pane cannot be attributed to either client.
pub fn record(path: &Path, bridge: Option<String>) -> io::Result<()> {
    let Some(mut file) = open(path, bridge.is_some())? else {
        return Ok(());
    };
    let origin = bridge.map_or(Origin::Local, Origin::Bridge);
    let value = match recent(&mut file)? {
        Some(previous) if previous != origin => "?",
        _ => match &origin {
            Origin::Bridge(name) => name,
            Origin::Local => "-",
            Origin::Ambiguous => "?",
        },
    };
    file.rewind()?;
    file.set_len(0)?;
    file.write_all(value.as_bytes())
}

pub fn claim(path: &Path) -> io::Result<Option<Origin>> {
    let Some(mut file) = open(path, false)? else {
        return Ok(None);
    };
    let origin = recent(&mut file)?;
    file.set_len(0)?;
    Ok(origin)
}

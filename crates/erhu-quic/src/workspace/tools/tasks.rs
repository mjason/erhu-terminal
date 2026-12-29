use super::*;
use std::net::Shutdown;
use std::os::unix::{fs::FileTypeExt, net::UnixStream};

// The service shares its private runtime directory with its terminal sessions.
// Inspecting a task must not create another terminal client or change its size.
fn ask(path: &Path, request: &Value) -> Result<Vec<Value>> {
    let mut socket = UnixStream::connect(path)?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.set_write_timeout(Some(Duration::from_secs(1)))?;
    serde_json::to_writer(&mut socket, request)?;
    socket.shutdown(Shutdown::Write)?;
    let mut bytes = vec![];
    socket.take(8 << 20).read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(crate) fn inspect(op: &str, bytes: &[u8], limit: Option<&Path>) -> Result<Vec<u8>> {
    let dir = crate::files::runtime::directory()?;
    let v: Value = serde_json::from_slice(bytes)?;
    let mut rows = Vec::new();
    let detail = op != "tasks";
    let mut query = json!({});
    if detail {
        query["id"] = json!(v["tab"].as_u64().context("Missing tab ID")?);
        query["blocks"] = json!(op == "commandBlocks");
    }
    let limit = limit.map(Path::canonicalize).transpose()?;
    for entry in fs::read_dir(dir)?.flatten() {
        let file = entry.file_name();
        let Some(instance) = file.to_str().and_then(|name| name.strip_prefix("t-")) else {
            continue;
        };
        if !entry.file_type()?.is_socket() || (detail && v["instance"] != instance) {
            continue;
        }
        let result = match ask(&entry.path(), &query) {
            Ok(result) => result,
            Err(e) => {
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|x| x.kind() == std::io::ErrorKind::ConnectionRefused)
                {
                    let _ = fs::remove_file(entry.path());
                }
                continue;
            }
        };
        for mut row in result {
            let cwd = row["cwd"]
                .as_str()
                .and_then(|s| Path::new(s).canonicalize().ok());
            if let Some(allowed) = &limit
                && !cwd.as_ref().is_some_and(|p| p.starts_with(allowed))
            {
                continue;
            }
            if row["instance"] != instance
                || (detail && (row["tab"] != v["tab"] || row["session"] != v["session"]))
            {
                continue;
            }
            if detail {
                if let Some(path) = cwd {
                    if let Ok(data) = output(git(&path).args([
                        "status",
                        "--porcelain=v1",
                        "-z",
                        "--no-renames",
                        "--untracked-files=normal",
                    ])) {
                        row["changes"] = json!(data.iter().filter(|b| **b == 0).count());
                    }
                }
                return Ok(serde_json::to_vec(&row)?);
            }
            rows.push(row);
        }
    }
    ensure!(!detail, "Task no longer available");
    Ok(serde_json::to_vec(&rows)?)
}

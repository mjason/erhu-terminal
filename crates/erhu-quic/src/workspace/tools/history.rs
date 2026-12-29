use super::*;
use std::{
    env,
    io::{BufRead, BufReader},
    time::UNIX_EPOCH,
};

fn collect(path: &Path, depth: usize, files: &mut Vec<(u64, PathBuf)>) {
    if depth == 0 || files.len() > 20000 {
        return;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(t) = entry.file_type() else { continue };
        if t.is_dir() {
            collect(&entry.path(), depth - 1, files)
        } else if t.is_file() && entry.path().extension().is_some_and(|x| x == "jsonl") {
            let time = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|d| d.duration_since(UNIX_EPOCH).ok())
                .map(|v| v.as_secs())
                .unwrap_or(0);
            files.push((time, entry.path()));
            if files.len() >= 20000 {
                break;
            }
        }
    }
}

fn text(message: &Value) -> Option<String> {
    let contents = &message["content"];
    if let Some(s) = contents.as_str() {
        return Some(s.into());
    }
    Some(
        contents
            .as_array()?
            .iter()
            .filter_map(|part| match part["type"].as_str()? {
                "text" | "input_text" | "output_text" => part["text"].as_str(),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn valid_id(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

// Keep the first recorded directory authoritative. A later message cannot redirect
// a conversation into a different project. Skip tool results and hidden reasoning.
fn parse(
    root: &Path,
    path: &Path,
    codex: bool,
    query: &str,
    detail: bool,
    budget: &mut u64,
) -> Option<Value> {
    let file = fs::File::open(path).ok()?;
    let mut input = BufReader::new(file.take((*budget).min(64 << 20)));
    let mut buffer = Vec::new();
    let mut meta = None;
    let mut messages = std::collections::VecDeque::new();
    let mut size = 0;
    let mut summary = None;
    let mut matched = query.is_empty();
    let mut truncated = false;
    loop {
        buffer.clear();
        let n = input
            .by_ref()
            .take(2 << 20)
            .read_until(b'\n', &mut buffer)
            .ok()?;
        *budget = budget.saturating_sub(n as u64);
        if n == 0 {
            break;
        }
        if n == 2 << 20 && !buffer.ends_with(b"\n") {
            truncated = true;
            break;
        }
        let Ok(line) = serde_json::from_slice::<Value>(&buffer) else {
            continue;
        };
        let p = &line["payload"];
        if meta.is_none() {
            let (id, cwd) = if codex {
                if line["type"] != "session_meta" {
                    continue;
                }
                (p["id"].as_str()?, p["cwd"].as_str()?)
            } else {
                let (Some(id), Some(cwd)) = (line["sessionId"].as_str(), line["cwd"].as_str())
                else {
                    continue;
                };
                if line["isSidechain"] == true {
                    return None;
                }
                (id, cwd)
            };
            if !valid_id(id) || !Path::new(cwd).is_absolute() {
                return None;
            }
            let dir = Path::new(cwd).canonicalize().ok()?;
            if !dir.starts_with(root) || !dir.is_dir() {
                return None;
            }
            meta = Some(json!({"id":id,"cwd":dir,"provider":if codex{"Codex"}else{"Claude Code"}}));
        } else if codex && line["type"] == "session_meta" {
            break;
        } else if !codex
            && let Some(cwd) = line["cwd"].as_str()
            && !Path::new(cwd).canonicalize().ok()?.starts_with(root)
        {
            break;
        }
        let message = if codex && line["type"] == "response_item" && p["type"] == "message" {
            p
        } else if !codex {
            &line["message"]
        } else {
            continue;
        };
        let Some(role @ ("user" | "assistant")) = message["role"].as_str() else {
            continue;
        };
        let Some(raw) = text(message) else { continue };
        let raw = raw.trim();
        if raw.is_empty()
            || raw.starts_with("<environment_context>")
            || raw.starts_with("# AGENTS.md instructions")
            || raw.starts_with("<local-command-")
            || raw.starts_with("<system-reminder>")
        {
            continue;
        }
        if role == "user" && summary.is_none() {
            summary = Some(raw.chars().take(180).collect::<String>())
        }
        if !matched && raw.to_lowercase().contains(query) {
            matched = true
        }
        if !detail && matched && summary.is_some() {
            break;
        }
        if detail {
            let limited: String = raw.chars().take(16000).collect();
            truncated |= limited.len() < raw.len();
            size += limited.len();
            messages.push_back(json!({"role":role,"text":limited}));
            while size > 1024 * 1024 || messages.len() > 200 {
                size -= messages.pop_front()?["text"].as_str()?.len();
                truncated = true
            }
        }
    }
    if !matched {
        return None;
    }
    let mut result = meta?;
    result["title"] = json!(summary?);
    if detail {
        result["messages"] = json!(messages);
        result["truncated"] = json!(truncated || input.get_ref().limit() == 0);
    }
    Some(result)
}

pub(super) fn launch(cwd: &Path, v: &Value, name: &str, argv: &[&str]) -> Result<String> {
    let session = string(v, "session")?;
    ensure!(
        session.len() < 128
            && !session.starts_with('-')
            && !session.contains('/')
            && !session.chars().any(char::is_control),
        "Invalid session"
    );
    let mut command = Command::new(env::current_exe()?);
    command
        .current_dir(cwd)
        .env_remove("ZELLIJ")
        .env_remove("ZELLIJ_SESSION_NAME")
        .args(["-s", session, "action", "new-tab", "--cwd"])
        .arg(cwd)
        .args(["--name", name, "--"])
        .args(argv);
    let out = output(&mut command).context("Unable to start terminal tab")?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

fn files() -> Result<(PathBuf, Vec<(u64, PathBuf)>)> {
    let home = PathBuf::from(env::var_os("HOME").context("Missing home directory")?);
    let codex = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"))
        .join("sessions");
    let claude = env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"))
        .join("projects");
    let mut files = vec![];
    collect(&codex, 5, &mut files);
    collect(&claude, 2, &mut files);
    files.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    Ok((codex, files))
}

pub(super) fn run(root: &Path, action: &str, v: &Value) -> Result<Value> {
    let (codex, files) = files()?;
    let mut rows = vec![];
    let query = v["query"].as_str().unwrap_or_default().to_lowercase();
    let detail = action != "history";
    let mut budget = if detail { 128 << 20 } else { 48 << 20 };
    let mut limited = false;
    let mut seen = std::collections::HashSet::new();
    for (time, path) in files {
        let is_codex = path.starts_with(&codex);
        if detail
            && (!path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|x| x.ends_with(v["id"].as_str().unwrap_or_default()))
                || (v["provider"] == "Codex") != is_codex)
        {
            continue;
        }
        if budget == 0 || rows.len() >= 100 {
            limited = true;
            break;
        }
        let Some(mut item) = parse(root, &path, is_codex, &query, detail, &mut budget) else {
            continue;
        };
        item["modified"] = json!(time);
        if detail {
            if item["id"] != v["id"] || item["provider"] != v["provider"] {
                continue;
            }
            if action == "conversation" {
                return Ok(item);
            }
            let id = string(&item, "id")?;
            let cwd = Path::new(string(&item, "cwd")?);
            let args = if is_codex {
                ["codex", "resume", id]
            } else {
                ["claude", "--resume", id]
            };
            let session = string(v, "session")?;
            let provider = string(&item, "provider")?;
            let tabs = || -> Result<Vec<Value>> {
                let rows: Vec<Value> =
                    serde_json::from_slice(&tasks::inspect("tasks", b"{}", None)?)?;
                Ok(rows
                    .into_iter()
                    .filter(|row| row["session"] == session)
                    .collect())
            };
            let before = tabs()?;
            ensure!(!before.is_empty(), "Open this terminal session first");
            launch(cwd, v, provider, &args)?;
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(100));
                if let Some(row) = tabs()?.into_iter().find(|row| {
                    row["title"] == provider
                        && row["instance"] == before[0]["instance"]
                        && before.iter().all(|old| old["tab"] != row["tab"])
                }) {
                    return Ok(json!({"message":row["tab"].to_string()}));
                }
            }
            bail!("New terminal tab could not be confirmed")
        }
        if seen.insert((is_codex, string(&item, "id")?.to_owned())) {
            rows.push(item)
        }
    }
    ensure!(!detail, "Conversation unavailable in this project");
    Ok(json!({"items":rows,"limited":limited}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope_and_hidden_content() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let path = root.join("a.jsonl");
        let meta = json!({"type":"session_meta","payload":{"cwd":root,"id":"test-012345"}});
        let hidden = json!({"type":"response_item","payload":{"type":"reasoning","role":"assistant","content":"secret"}});
        let msg = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Please FIX the graph"}]}});
        fs::write(&path, format!("{meta}\n{hidden}\n{msg}\n"))?;
        let mut budget = 1 << 20;
        let record = parse(&root, &path, true, "fix", true, &mut budget).unwrap();
        assert_eq!(record["messages"].as_array().unwrap().len(), 1);
        assert!(parse(&root.join("nested"), &path, true, "fix", true, &mut budget).is_none());
        assert!(parse(&root, &path, true, "secret", true, &mut budget).is_none());
        let msg = json!({"cwd":root,"sessionId":"test-123456","message":{"role":"user","content":"First"}});
        fs::write(&path, format!("{msg}\n"))?;
        assert_eq!(
            parse(&root, &path, false, "first", true, &mut budget).unwrap()["provider"],
            "Claude Code"
        );
        Ok(())
    }
}

// Corroborate edits only within the chosen time window. An overlapping task,
// a session title or a file name in a conversation isn't attribution.
pub(super) fn annotate(root: &Path, review: &mut Value, from: u64, to: u64) {
    let Ok((codex, files)) = files() else { return };
    let Some(rows) = review["files"].as_array_mut() else {
        return;
    };
    let mut budget = 16u64 << 20;
    for (time, path) in files.into_iter().take(100) {
        if budget == 0 || time < from / 1000 {
            break;
        }
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let mut data = Vec::new();
        if file.take(budget).read_to_end(&mut data).is_err() {
            continue;
        }
        budget = budget.saturating_sub(data.len() as u64);
        apply_evidence(root, &data, path.starts_with(&codex), from, to, rows);
    }
}

fn apply_evidence(root: &Path, data: &[u8], codex: bool, from: u64, to: u64, rows: &mut [Value]) {
    let mut directory = None;
    for bytes in data
        .split(|b| *b == b'\n')
        .filter(|s| !s.is_empty() && s.len() < 2 << 20)
    {
        let Ok(line) = serde_json::from_slice::<Value>(bytes) else {
            continue;
        };
        let p = &line["payload"];
        if directory.is_none() {
            let cwd = if codex {
                if line["type"] != "session_meta" {
                    continue;
                }
                p["cwd"].as_str()
            } else {
                line["cwd"].as_str()
            };
            let Some(cwd) = cwd else { continue };
            let Ok(real) = Path::new(cwd).canonicalize() else {
                break;
            };
            if !real.starts_with(root) {
                break;
            }
            directory = Some(real);
        }
        let Some(dir) = directory.as_ref() else {
            continue;
        };
        let Some(time) = line["timestamp"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp_millis() as u64)
        else {
            continue;
        };
        if !(from..to).contains(&time) {
            continue;
        }
        let mut mark = |path: &str, source: &str, added: &str| {
            if added.trim().is_empty() {
                return;
            }
            let path = dir.join(path);
            let Ok(file) = path.strip_prefix(root) else {
                return;
            };
            let Some(rel) = file.to_str() else { return };
            let Some(row) = rows.iter_mut().find(|r| r["path"] == rel) else {
                return;
            };
            let patch = row["patch"].as_str().unwrap_or("");
            let plus: HashSet<_> = patch
                .lines()
                .skip_while(|l| !l.starts_with("@@ "))
                .filter_map(|l| l.strip_prefix('+'))
                .collect();
            if added
                .lines()
                .any(|l| l.trim().chars().count() >= 6 && plus.contains(l))
            {
                if !row["sources"].is_array() {
                    row["sources"] = json!([])
                }
                if let Some(sources) = row["sources"].as_array_mut()
                    && !sources.iter().any(|x| x == source)
                {
                    sources.push(json!(source))
                }
            }
        };
        if codex
            && line["type"] == "event_msg"
            && p["type"] == "patch_apply_end"
            && p["success"] == true
        {
            if let Some(changes) = p["changes"].as_object() {
                for (name, entry) in changes {
                    if let Some(text) = entry["content"].as_str() {
                        mark(name, "Codex", text)
                    }
                    if let Some(patch) = entry["unified_diff"].as_str() {
                        let additions = patch
                            .lines()
                            .filter_map(|l| l.strip_prefix('+'))
                            .collect::<Vec<_>>()
                            .join("\n");
                        mark(name, "Codex", &additions);
                    }
                }
            }
        } else if !codex && line["isSidechain"] != true && line["type"] == "user" {
            let result = &line["toolUseResult"];
            if let Some(name) = result["filePath"].as_str()
                && let Some(text) = result["newString"]
                    .as_str()
                    .or_else(|| result["content"].as_str())
            {
                mark(name, "Claude Code", text)
            }
        }
    }
}

#[test]
fn successful_matching_edits_only() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let mut rows = vec![json!({"path":"a.swift","patch":"@@ -1 +1 @@\n+let value = 12\n"})];
    let meta = json!({"type":"session_meta","payload":{"cwd":dir}});
    for (ok, time, text, marked) in [
        (false, 2000, "let value = 12", false),
        (true, 5000, "let value = 12", false),
        (true, 2000, "let value = 10", false),
        (true, 2000, "let value = 12", true),
    ] {
        let item = json!({"timestamp":"1970-01-01T00:00:03Z","type":"event_msg","payload":{"type":"patch_apply_end","success":ok,"changes":{"a.swift":{"content":text}}}});
        apply_evidence(
            &dir,
            format!("{meta}\n{item}").as_bytes(),
            true,
            time,
            7000,
            &mut rows,
        );
        assert_eq!(rows[0]["sources"].is_array(), marked);
    }
}

use super::*;
use std::{
    collections::{HashMap, VecDeque},
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

type Timelines = HashMap<PathBuf, VecDeque<Value>>;
static TIMELINES: OnceLock<Mutex<Timelines>> = OnceLock::new();

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(super) fn oid(s: &str) -> Result<&str> {
    ensure!(
        matches!(s.len(), 40 | 64) && s.bytes().all(|c| c.is_ascii_hexdigit()),
        "Invalid Git object"
    );
    Ok(s)
}

pub(super) fn line(command: &mut Command) -> Result<String> {
    Ok(String::from_utf8(output(command)?)?
        .trim_end_matches('\n')
        .to_owned())
}

pub(super) fn rev(root: &Path, refname: &str) -> Result<String> {
    line(git(root).args(["rev-parse", "--verify", "--end-of-options", refname]))
}

pub(super) fn branch_name(root: &Path, s: &str) -> Result<()> {
    ensure!(
        !s.starts_with('-') && !s.starts_with('@') && !s.is_empty() && s.len() < 180,
        "Invalid branch name"
    );
    output(git(root).args(["check-ref-format", &format!("refs/heads/{s}")]))?;
    Ok(())
}

// HEAD and the index alone cannot distinguish two branches at the same commit.
pub(super) fn require_branch(root: &Path, expected: &str) -> Result<()> {
    ensure!(
        expected.starts_with("refs/heads/")
            && line(git(root).args(["symbolic-ref", "--quiet", "HEAD"]))
                .ok()
                .as_deref()
                == Some(expected),
        "Branch changed or HEAD is detached. Refresh first."
    );
    Ok(())
}

fn status(root: &Path) -> Result<Vec<Value>> {
    let bytes =
        output(git(root).args(["status", "--porcelain=v1", "-z", "--no-renames", "-uall"]))?;
    let mut rows = vec![];
    for item in std::str::from_utf8(&bytes)?.split_terminator('\0') {
        ensure!(item.len() >= 4, "Invalid Git status");
        rows.push(json!({"path":&item[3..],"status":&item[..2]}));
    }
    Ok(rows)
}

fn summary(root: &Path) -> Result<Value> {
    let changes = status(root)?;
    let head = rev(root, "HEAD").unwrap_or_default();
    let current = line(git(root).args(["branch", "--show-current"]))?;
    let upstream = line(git(root).args([
        "rev-parse",
        "--abbrev-ref",
        "--symbolic-full-name",
        "@{upstream}",
    ]))
    .ok();
    let refs = line(git(root).args(["for-each-ref", "--format=%(refname:short)", "refs/heads/"]))?;
    let log =
        line(git(root).args(["log", "-50", "--format=%H%x09%ct%x09%an%x09%s"])).unwrap_or_default();
    let commits:Vec<_>=log.lines().filter_map(|l|{
        let mut f=l.splitn(4,'\t');
        Some(json!({"id":f.next()?,"time":f.next()?.parse::<u64>().ok()?,"author":f.next()?,"title":f.next()?}))
    }).collect();
    let marks = TIMELINES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(root)
        .cloned()
        .unwrap_or_default();
    Ok(
        json!({"branch":current,"head":head, "upstream":upstream,"branches":refs.lines().collect::<Vec<_>>(),"changes":changes,
              "commits":commits, "marks":marks,"index":line(git(root).arg("write-tree")).ok()}),
    )
}

pub(super) fn snapshot(root: &Path) -> Result<String> {
    let bytes = super::super::run(
        root,
        Request {
            op: "snapshot".into(),
            ..Default::default()
        },
        vec![],
    )?;
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

fn empty(root: &Path) -> Result<String> {
    line(git(root).args(["hash-object", "-w", "-t", "tree", "--stdin"]))
}

// Timeline entries are visible only to authenticated workspace users. Do not
// retain prompt bodies or environment variables. A label describes the trigger,
// never ownership of every subsequent change.
fn record(root: &Path, v: &Value) -> Result<Value> {
    let stamp = now();
    if v["auto"] == true {
        let files = status(root)?;
        ensure!(
            files.len() <= 1500,
            "Too many files for automatic checkpoint"
        );
        let mut size = 0u64;
        for file in &files {
            if let Ok(path) = checked(root, string(file, "path")?) {
                size = size.saturating_add(path.metadata()?.len());
                ensure!(
                    size <= 96 << 20,
                    "Changes too large for automatic checkpoint"
                );
            }
        }
    }
    let tree = snapshot(root)?;
    let trigger = v["agent"]
        .as_str()
        .filter(|a| matches!(*a, "codex" | "codex-code-mode" | "claude" | "claude-code"));
    let item = json!({"id":tree,"time":stamp,"agent":trigger,"tab":v["tab"].as_u64(),
                    "session":v["session"].as_str().map(|s|s.chars().take(128).collect::<String>())});
    let mut all = TIMELINES.get_or_init(Default::default).lock().unwrap();
    if all.len() >= 128 && !all.contains_key(root) {
        if let Some(key) = all.keys().next().cloned() {
            all.remove(&key);
        }
    }
    let rows = all.entry(root.to_owned()).or_default();
    rows.push_front(item.clone());
    rows.truncate(100);
    Ok(item)
}

fn patch(root: &Path, from: &str, to: &str, path: Option<&str>) -> Result<Vec<u8>> {
    let mut command = git(root);
    command.args([
        "diff",
        "--no-color",
        "--no-renames",
        "--no-textconv",
        "--no-ext-diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "-U4",
        oid(from)?,
        oid(to)?,
        "--",
    ]);
    if let Some(name) = path {
        command.arg(name);
    }
    output(&mut command)
}

pub(super) fn diff(root: &Path, from: &str, to: &str) -> Result<Value> {
    let raw = output(git(root).args([
        "diff",
        "--raw",
        "--no-abbrev",
        "--no-renames",
        "-z",
        oid(from)?,
        oid(to)?,
        "--",
    ]))?;
    let mut fields = std::str::from_utf8(&raw)?.split_terminator('\0');
    let bytes = patch(root, from, to, None)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut starts = text
        .match_indices("diff --git ")
        .filter(|(pos, _)| *pos == 0 || text.as_bytes()[pos - 1] == b'\n')
        .map(|p| p.0)
        .peekable();
    let mut rows = vec![];
    while let Some(meta) = fields.next() {
        let parts: Vec<_> = meta.split_whitespace().collect();
        ensure!(parts.len() == 5, "Unexpected diff record");
        let name = fields.next().context("Missing path")?;
        let begin = starts.next().context("Diff changed during review")?;
        let end = starts.peek().copied().unwrap_or(text.len());
        rows.push(
            json!({"path":name,"old":parts[2],"new":parts[3],"status":parts[4],
          "modes":format!("{}/{}",parts[0],parts[1]),
          "regular":parts[0].starts_with(":100") && parts[1].starts_with("100"),
          "patch":&text[begin..end]}),
        );
    }
    ensure!(starts.next().is_none(), "Invalid patch");
    Ok(json!({"from":from,"to":to,"files":rows}))
}

fn review(root: &Path, v: &Value) -> Result<Value> {
    let from = match v["from"].as_str().unwrap_or("HEAD") {
        "HEAD" => rev(root, "HEAD").or_else(|_| empty(root))?,
        "empty" => empty(root)?,
        "parent" => rev(root, &format!("{}^", oid(string(v, "to")?)?)).or_else(|_| empty(root))?,
        s => oid(s)?.to_owned(),
    };
    let to = if let Some(s) = v["to"].as_str() {
        oid(s)?.to_owned()
    } else {
        snapshot(root)?
    };
    let mut result = diff(root, &from, &to)?;
    if let Some(start) = v["since"].as_str().and_then(|s| s.parse::<u64>().ok()) {
        let end = v["until"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_else(now);
        history::annotate(root, &mut result, start, end);
    }
    Ok(result)
}

fn path_arg(v: &Value) -> Result<&str> {
    let name = string(v, "path")?;
    ensure!(
        name.split('/')
            .all(|s| !s.is_empty() && !matches!(s, "." | "..") && !s.eq_ignore_ascii_case(".git")),
        "Invalid path"
    );
    Ok(name)
}

fn reverse(root: &Path, v: &Value) -> Result<Value> {
    let name = path_arg(v)?;
    let from = oid(string(v, "from")?)?;
    let to = oid(string(v, "to")?)?;
    let original = read(&checked(root, name)?)?;
    let blob = output(git(root).args(["cat-file", "blob", &format!("{to}:{name}")]))?;
    ensure!(
        blob == original,
        "File changed since review. Refresh before undoing."
    );
    std::str::from_utf8(&original)?;
    let full = String::from_utf8(patch(root, from, to, Some(name))?)?;
    let parts: Vec<_> = full.match_indices("\n@@ ").map(|x| x.0 + 1).collect();
    let n = v["index"].as_u64().context("Missing hunk")? as usize;
    let start = *parts.get(n).context("Hunk no longer exists")?;
    let header = &full[..parts[0]];
    ensure!(
        !header.contains("file mode ")
            && !header.contains("old mode ")
            && !header.contains("new mode "),
        "Undo supports modified text files only"
    );
    let hunk = &full[start..parts.get(n + 1).copied().unwrap_or(full.len())];
    ensure!(hunk == string(v, "hunk")?, "Hunk has changed");
    // Apply to an isolated index, then use the existing compare-and-replace
    // path. This never unstages user edits or applies a client-supplied patch.
    let temp = tempfile::tempdir()?;
    let index = temp.path().join("index");
    let run = |args: &[&str]| output(git(root).env("GIT_INDEX_FILE", &index).args(args));
    run(&["read-tree", to])?;
    let file = temp.path().join("reverse.diff");
    fs::write(&file, format!("{header}{hunk}"))?;
    let patchfile = file.to_str().context("Invalid temp file")?;
    run(&["apply", "--reverse", "--cached", "--check", patchfile])
        .context("Unable to undo this hunk")?;
    run(&["apply", "--reverse", "--cached", patchfile])?;
    let after = run(&["show", &format!(":{name}")])?;
    let q = Request {
        op: "save".into(),
        path: name.into(),
        original: original.len(),
        ..Default::default()
    };
    super::super::run(root, q, [original, after].concat())?;
    Ok(json!({"message":"OK"}))
}

fn repo_action(root: &Path, v: &Value) -> Result<Value> {
    let _lock = WRITER
        .lock()
        .map_err(|_| anyhow::anyhow!("Workspace busy"))?;
    let action = string(v, "action")?;
    let head = rev(root, "HEAD").unwrap_or_default();
    ensure!(v["head"] == head, "Branch changed. Refresh first.");
    match action {
        "stage" | "unstage" => {
            let name = path_arg(v)?;
            if action == "stage" {
                output(git(root).args(["add", "--", name]))?;
            } else if head.is_empty() {
                output(git(root).args(["rm", "--cached", "--", name]))?;
            } else {
                output(git(root).args(["restore", "--staged", "--", name]))?;
            }
        }
        "commit" => {
            let msg = string(v, "message")?;
            ensure!(
                !msg.trim().is_empty() && msg.len() <= 8192,
                "Invalid commit message"
            );
            ensure!(
                line(git(root).arg("write-tree"))? == string(v, "index")?,
                "Staged content changed. Refresh first."
            );
            require_branch(root, string(v, "expectedRef")?)?;
            output(git(root).args(["commit", "-m", msg]))
                .context("Commit failed. Check Git identity and hooks.")?;
        }
        "switch" => {
            let branch = string(v, "branch")?;
            branch_name(root, branch)?;
            ensure!(
                status(root)?.is_empty(),
                "Commit or stash changes before switching"
            );
            output(git(root).args(["switch", "--no-guess", "--", branch]))
                .context("Could not switch branch")?;
        }
        "push" => {
            let upstream = line(git(root).args([
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ]))?;
            let branch = line(git(root).args(["branch", "--show-current"]))?;
            ensure!(
                upstream == string(v, "upstream")? && branch == string(v, "branch")?,
                "Remote or branch changed"
            );
            let remote =
                line(git(root).args(["config", "--get", &format!("branch.{branch}.remote")]))?;
            let dest =
                line(git(root).args(["config", "--get", &format!("branch.{branch}.merge")]))?;
            ensure!(
                dest.starts_with("refs/heads/") && remote != ".",
                "Invalid upstream"
            );
            output(git(root).env("GIT_TERMINAL_PROMPT", "0").args([
                "push",
                "--",
                &remote,
                &format!("{head}:{dest}"),
            ]))
            .context("Push failed. Check upstream and permissions.")?;
        }
        _ => bail!("Unknown Git action"),
    }
    Ok(json!({"message":"OK"}))
}

fn binary(root: &Path, v: &Value) -> Result<Value> {
    let name = path_arg(v)?;
    let mut data = json!({});
    for key in ["from", "to"] {
        let rev = oid(string(v, key)?)?;
        let bytes = output(git(root).args(["cat-file", "blob", &format!("{rev}:{name}")]))?;
        ensure!(bytes.len() <= 5 << 20, "Image too large for comparison");
        data[key] = json!(STANDARD.encode(bytes));
    }
    Ok(data)
}

fn ci(root: &Path, v: &Value) -> Result<Value> {
    let gh = |args: &[&str]| {
        output(
            Command::new("gh")
                .current_dir(root)
                .env("GH_PROMPT_DISABLED", "1")
                .args(args),
        )
        .context("GitHub CLI unavailable or not signed in")
    };
    if let Some(id) = v["run"].as_u64() {
        let bytes = gh(&["run", "view", &id.to_string(), "--log-failed"])?;
        let text = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(12000)..]);
        return Ok(json!({"message":text}));
    }
    let branch = line(git(root).args(["branch", "--show-current"]))?;
    let rows: Value = serde_json::from_slice(&gh(&[
        "run",
        "list",
        "--branch",
        &branch,
        "--status",
        "failure",
        "--limit",
        "8",
        "--json",
        "databaseId,displayTitle,workflowName",
    ])?)?;
    Ok(rows)
}

pub(super) fn handle(root: &Path, action: &str, v: &Value) -> Result<Value> {
    match action {
        "gitSummary" => summary(root),
        "record" => record(root, v),
        "review" => review(root, v),
        "reverseHunk" => reverse(root, v),
        "repoAction" => repo_action(root, v),
        "binaryPair" => binary(root, v),
        "ci" => ci(root, v),
        _ => bail!("Unsupported repository operation"),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub(in crate::workspace::tools) fn repo() -> Result<(tempfile::TempDir, PathBuf)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        output(git(&root).args(["init", "-b", "main"]))?;
        output(git(&root).args(["config", "user.email", "test@example.invalid"]))?;
        output(git(&root).args(["config", "user.name", "Erhu Test"]))?;
        output(git(&root).args(["config", "commit.gpgsign", "false"]))?;
        output(git(&root).args(["config", "core.hooksPath", "/dev/null"]))?;
        fs::write(root.join("one.txt"), "old\n")?;
        output(git(&root).args(["add", "."]))?;
        output(git(&root).args(["commit", "-m", "base"]))?;
        Ok((tmp, root))
    }

    #[test]
    fn isolated_hunk_and_conflict() -> Result<()> {
        let (_t, root) = repo()?;
        let file = root.join("one.txt");
        let body = (0..35).map(|n| format!("line {n}\n")).collect::<String>();
        fs::write(&file, &body)?;
        output(git(&root).args(["add", "one.txt"]))?;
        let idx = line(git(&root).arg("write-tree"))?;
        let a = record(&root, &json!({"auto":true,"agent":"codex"}))?;
        let modified = body
            .replace("line 1\n", "first\n")
            .replace("line 30\n", "last\n");
        fs::write(&file, &modified)?;
        let diff = review(&root, &json!({"from":a["id"]}))?;
        let patch = string(&diff["files"][0], "patch")?;
        let pos = patch
            .match_indices("\n@@ ")
            .map(|(i, _)| i + 1)
            .collect::<Vec<_>>();
        assert_eq!(pos.len(), 2);
        let mut q = json!({"index":0,"from":a["id"],"to":diff["to"],"path":"one.txt","hunk":&patch[pos[0]..pos[1]]});
        fs::write(&file, "unseen")?;
        assert!(reverse(&root, &q).is_err());
        assert_eq!(fs::read_to_string(&file)?, "unseen");
        fs::write(&file, &modified)?;
        reverse(&root, &q)?;
        assert_eq!(
            fs::read_to_string(&file)?,
            body.replace("line 30\n", "last\n")
        );
        assert_eq!(idx, line(git(&root).arg("write-tree"))?);
        q["path"] = json!("../one.txt");
        assert!(reverse(&root, &q).is_err());
        Ok(())
    }
    #[test]
    fn push_uses_reviewed_head_and_configured_upstream() -> Result<()> {
        let (_t, root) = repo()?;
        let remote = tempfile::tempdir()?;
        let dest = remote.path().canonicalize()?;
        output(git(&dest).args(["init", "--bare", "-b", "main"]))?;
        output(git(&root).args(["remote", "add", "local"]).arg(&dest))?;
        output(git(&root).args(["push", "-u", "local", "main"]))?;
        let old = rev(&root, "HEAD")?;
        output(git(&root).args(["commit", "--allow-empty", "-m", "next"]))?;
        let mut request =
            json!({"action":"push","head":old,"upstream":"local/main","branch":"main"});
        assert!(repo_action(&root, &request).is_err());
        let head = rev(&root, "HEAD")?;
        request["head"] = json!(head);
        request["upstream"] = json!("other/main");
        assert!(repo_action(&root, &request).is_err());
        assert_eq!(rev(&dest, "HEAD")?, old);
        request["upstream"] = json!("local/main");
        repo_action(&root, &request)?;
        assert_eq!(rev(&dest, "HEAD")?, head);
        Ok(())
    }

    #[test]
    fn commit_rejects_another_ref_at_the_same_head() -> Result<()> {
        let (_tmp, root) = repo()?;
        let head = rev(&root, "HEAD")?;
        fs::write(root.join("one.txt"), "staged\n")?;
        output(git(&root).args(["add", "."]))?;
        let op = json!({"action":"commit","head":head,"index":summary(&root)?["index"],
                       "message":"reviewed","expectedRef":"refs/heads/main"});
        output(git(&root).args(["switch", "-c", "other"]))?;
        assert!(repo_action(&root, &op).is_err());
        output(git(&root).args(["switch", "--detach"]))?;
        assert!(repo_action(&root, &op).is_err());
        assert_eq!(rev(&root, "HEAD")?, head);
        output(git(&root).args(["switch", "main"]))?;
        repo_action(&root, &op)?;
        assert_eq!(rev(&root, "other")?, head);
        Ok(())
    }

    #[test]
    fn partial_staging_shows_exact_index_and_worktree_diffs() -> Result<()> {
        let (_tmp, root) = repo()?;
        let file = root.join("one.txt");
        fs::write(&file, "staged\n")?;
        output(git(&root).args(["add", "."]))?;
        fs::write(&file, "working\n")?;
        let info = summary(&root)?;
        assert_eq!(info["changes"][0]["status"], "MM");
        let staged = review(&root, &json!({"from":info["head"],"to":info["index"]}))?;
        let edits = review(&root, &json!({"from":info["index"]}))?;
        assert!(string(&staged["files"][0], "patch")?.contains("-old\n+staged"));
        assert!(string(&edits["files"][0], "patch")?.contains("-staged\n+working"));
        fs::write(&file, "old\n")?;
        assert!(
            review(&root, &json!({}))?["files"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        repo_action(
            &root,
            &json!({"action":"commit","message":"index","head":info["head"],
            "index":staged["to"],"expectedRef":"refs/heads/main"}),
        )?;
        assert_eq!(rev(&root, "HEAD^{tree}")?, staged["to"]);
        assert_eq!(fs::read_to_string(file)?, "old\n");
        Ok(())
    }

    #[test]
    fn git_index_and_branch_guards() -> Result<()> {
        let (_t, root) = repo()?;
        let head = rev(&root, "HEAD")?;
        output(git(&root).args(["branch", "other"]))?;
        fs::write(root.join("-file"), "new")?;
        let switch = json!({"head":head,"action":"switch","branch":"other"});
        assert!(repo_action(&root, &switch).is_err());
        let stage = json!({"head":head,"action":"stage","path":"-file"});
        repo_action(&root, &stage)?;
        let mut commit = json!({"head":head,"action":"commit","message":"next","index":"obsolete","expectedRef":"refs/heads/main"});
        assert!(repo_action(&root, &commit).is_err());
        commit["index"] = summary(&root)?["index"].clone();
        repo_action(&root, &commit)?;
        assert!(repo_action(&root, &switch).is_err());
        repo_action(
            &root,
            &json!({"head":rev(&root,"HEAD")?,"action":"switch","branch":"other"}),
        )?;
        assert!(!root.join("-file").exists());
        Ok(())
    }
}

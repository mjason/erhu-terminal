use super::repository::{diff, line, now, oid, rev, snapshot};
use super::*;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{
    collections::HashMap,
    os::unix::process::CommandExt,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

#[derive(Default)]
struct Job {
    cancel: AtomicBool,
    status: Mutex<Value>,
}
type ActiveJobs = HashMap<PathBuf, Arc<Job>>;
static JOBS: OnceLock<Mutex<ActiveJobs>> = OnceLock::new();

fn jobs() -> &'static Mutex<ActiveJobs> {
    JOBS.get_or_init(Default::default)
}

fn slug(v: &Value) -> Result<&str> {
    let name = string(v, "name")?;
    ensure!(
        name.len() <= 54
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|x| x.is_ascii_alphanumeric() || x == b'-' || x == b'_'),
        "Use a short name with letters, digits, - or _"
    );
    Ok(name)
}
fn directory(root: &Path, name: &str) -> Result<PathBuf> {
    let parent = root.parent().context("Cannot create a sibling worktree")?;
    if let Some(limit) = std::env::var_os("ERHU_WORKSPACE_ROOT") {
        ensure!(
            parent.starts_with(Path::new(&limit).canonicalize()?),
            "The workspace limit excludes sibling worktrees"
        );
    }
    let project = root
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid project")?;
    Ok(parent.join(format!("{project}-erhu-{name}")))
}
fn listed(root: &Path) -> Result<Vec<String>> {
    let text = line(git(root).args(["worktree", "list", "--porcelain", "-z"]))?;
    let mut result = vec![];
    for entry in text.split("\0\0") {
        let mut fields = entry.split('\0');
        let Some(path) = fields.next().and_then(|l| l.strip_prefix("worktree ")) else {
            continue;
        };
        let Some(name) = fields.find_map(|l| l.strip_prefix("branch refs/heads/erhu/")) else {
            continue;
        };
        if slug(&json!({"name":name})).is_err() {
            continue;
        }
        let Ok(dir) = directory(root, name) else {
            continue;
        };
        if dir != Path::new(path) || dir.canonicalize().ok().as_ref() != Some(&dir) {
            continue;
        }
        result.push(name.to_owned());
    }
    Ok(result)
}
fn clean(root: &Path) -> Result<bool> {
    Ok(output(git(root).args(["status", "--porcelain", "-z", "-uall"]))?.is_empty())
}
fn merged(root: &Path, head: &str) -> bool {
    output(git(root).args(["merge-base", "--is-ancestor", head, "HEAD"])).is_ok()
}
fn state(root: &Path, name: &str) -> Result<Value> {
    let dir = directory(root, name)?;
    let head = rev(&dir, "HEAD")?;
    let branch = format!("erhu/{name}");
    let mut state = jobs()
        .lock()
        .unwrap()
        .get(&dir)
        .map(|j| j.status.lock().unwrap().clone())
        .unwrap_or(json!({}));
    let oid = if let Some(s) = state["base"].as_str() {
        s.to_owned()
    } else {
        line(git(root).args(["merge-base", "HEAD", &head]))?
    };
    let changes =
        output(git(&dir).args(["status", "--porcelain=v1", "-z", "--no-renames", "-uall"]))?;
    let n = changes.iter().filter(|b| **b == 0).count();
    let committed = output(git(&dir).args(["diff", "--name-only", "-z", &oid, &head]))?;
    let count = committed.iter().filter(|b| **b == 0).count();
    state["head"] = json!(head);
    state["branch"] = json!(branch);
    state["name"] = json!(name);
    state["path"] = json!(dir);
    state["base"] = json!(oid);
    state["changed"] = json!(n);
    state["committed"] = json!(count);
    state["merged"] = json!(merged(root, &head));
    Ok(state)
}

fn exec(dir: &Path, job: &Arc<Job>, cmd: &mut Command, step: &str) -> Result<()> {
    {
        let mut v = job.status.lock().unwrap();
        v["phase"] = json!(step);
        v["output"] = json!("");
    }
    let mut log = tempfile::tempfile()?;
    let mut child = cmd
        .current_dir(dir)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .env("GIT_TERMINAL_PROMPT", "0")
        .spawn()?;
    let start = std::time::Instant::now();
    let finish = loop {
        if let Some(code) = child.try_wait()? {
            break code;
        }
        if job.cancel.load(Ordering::Relaxed)
            || start.elapsed() > Duration::from_secs(60 * 60)
            || log.metadata().is_ok_and(|v| v.len() > 32 << 20)
        {
            let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
            let _ = child.wait();
            bail!("Stopped or exceeded time/output limit")
        }
        thread::sleep(Duration::from_millis(150));
    };
    let ms = start.elapsed().as_millis() as u64;
    let len = log.metadata()?.len();
    log.seek(std::io::SeekFrom::Start(len.saturating_sub(12_000)))?;
    let mut tail = vec![];
    log.take(12_000).read_to_end(&mut tail)?;
    let mut v = job.status.lock().unwrap();
    let output = String::from_utf8_lossy(&tail);
    v["output"] = json!(output);
    if step == "testing" {
        v["testMs"] = json!(ms);
        v["testPassed"] = json!(finish.success());
    } else {
        v["elapsed"] = json!(ms);
        v["agentOutput"] = json!(output);
    }
    ensure!(finish.success(), "{step} exited with {finish}");
    Ok(())
}

fn start(dir: PathBuf, agent: String, prompt: String, tests: String, base: String) -> Result<()> {
    let job = Arc::new(Job {
        status: Mutex::new(json!({"agent":agent,"base":base,"phase":"running","started":now()})),
        ..Default::default()
    });
    jobs().lock().unwrap().insert(dir.clone(), job.clone());
    thread::spawn(move || {
        let run = || -> Result<()> {
            if !agent.is_empty() {
                let mut cmd = Command::new(&agent);
                if agent == "codex" {
                    cmd.args(["exec", "--sandbox", "workspace-write", "--", &prompt]);
                } else {
                    cmd.args(["-p", "--", &prompt]);
                }
                exec(&dir, &job, &mut cmd, "running")?;
            }
            if !tests.trim().is_empty() && !job.cancel.load(Ordering::Relaxed) {
                exec(
                    &dir,
                    &job,
                    Command::new("/bin/sh").args(["-c", &tests]),
                    "testing",
                )?;
            }
            Ok(())
        };
        let result = run();
        let mut status = job.status.lock().unwrap();
        status["finished"] = json!(now());
        status["phase"] = json!(if job.cancel.load(Ordering::Relaxed) {
            "stopped"
        } else if result.is_ok() {
            "done"
        } else {
            "error"
        });
        if let Err(e) = result {
            status["error"] = json!(e.to_string());
        }
    });
    Ok(())
}
fn create(root: &Path, v: &Value) -> Result<Value> {
    let base = string(v, "base")?;
    if base != "HEAD" && oid(base).is_err() {
        repository::branch_name(root, base)?;
    }
    let base = rev(root, &format!("{base}^{{commit}}"))?;
    let specs = v["items"].as_array().context("Missing worktrees")?;
    ensure!(
        (1..=4).contains(&specs.len()),
        "Choose one to four worktrees"
    );
    let mut names = HashSet::new();
    let mut plans = vec![];
    for spec in specs {
        let name = slug(spec)?;
        let dir = directory(root, name)?;
        let branch = format!("erhu/{name}");
        ensure!(
            names.insert(name)
                && dir.symlink_metadata().is_err()
                && rev(root, &format!("refs/heads/{branch}")).is_err(),
            "Name already in use"
        );
        let agent = spec["agent"].as_str().unwrap_or("");
        let prompt = spec["prompt"].as_str().unwrap_or("");
        let tests = spec["tests"].as_str().unwrap_or("");
        ensure!(
            matches!(agent, "codex" | "claude" | "")
                && (agent.is_empty() || !prompt.trim().is_empty())
                && prompt.len() <= 48_000
                && tests.len() <= 8192
                && !prompt.contains('\0')
                && !tests.contains('\0'),
            "Invalid agent, prompt or tests"
        );
        plans.push((dir, branch, agent, prompt, tests));
    }
    for (dir, branch, _, _, _) in &plans {
        output(
            git(root)
                .args(["worktree", "add", "-b", branch])
                .arg(dir)
                .arg(&base),
        )
        .context("Worktree creation failed. Refresh to inspect existing worktrees.")?;
    }
    for (dir, _, agent, prompt, tests) in plans {
        start(
            dir,
            agent.to_owned(),
            prompt.to_owned(),
            tests.to_owned(),
            base.clone(),
        )?;
    }
    Ok(json!({"message":"OK"}))
}
fn action(root: &Path, v: &Value, is_diff: bool) -> Result<Value> {
    let name = slug(v)?;
    ensure!(
        listed(root)?.iter().any(|n| n == name),
        "Worktree unavailable"
    );
    let path = directory(root, name)?;
    let row = state(root, name)?;
    let base = string(&row, "base")?;
    if is_diff {
        return diff(&path, base, &snapshot(&path)?);
    }
    let action = string(v, "action")?;
    if action == "cancel" {
        if let Some(job) = jobs().lock().unwrap().get(&path) {
            job.cancel.store(true, Ordering::Relaxed);
        }
        return Ok(json!({"message":"OK"}));
    }
    ensure!(
        row["phase"] != "running" && row["phase"] != "testing",
        "Stop the running task first"
    );
    let head = string(&row, "head")?;
    ensure!(v["head"] == head, "Worktree changed");
    match action {
        "test" => {
            let tests = string(v, "tests")?;
            ensure!(tests.len() <= 8192, "Test command too long");
            start(
                path,
                String::new(),
                String::new(),
                tests.to_owned(),
                base.to_owned(),
            )?;
        }
        "commit" => {
            let msg = string(v, "message")?;
            ensure!(
                msg.len() <= 8192 && !msg.trim().is_empty(),
                "Invalid message"
            );
            ensure!(
                snapshot(&path)? == string(v, "tree")?,
                "Review the latest changes before committing"
            );
            repository::require_branch(&path, &format!("refs/heads/erhu/{name}"))?;
            output(git(&path).args(["add", "-A", "--", "."]))?;
            ensure!(
                line(git(&path).arg("write-tree"))? == string(v, "tree")?,
                "Worktree changed. Review the index."
            );
            output(git(&path).args(["commit", "-m", msg]))?;
        }
        "merge" => {
            ensure!(
                v["destination"] == rev(root, "HEAD")? && clean(root)? && clean(&path)?,
                "Both worktrees must be clean and unchanged"
            );
            ensure!(
                row["phase"] != "error" && row["phase"] != "stopped",
                "Resolve failures before merging"
            );
            repository::require_branch(root, string(v, "expectedRef")?)?;
            output(git(root).args(["merge", "--ff-only", "--", head]))
                .context("Cannot fast-forward. Resolve in the terminal.")?;
        }
        "remove" => {
            ensure!(
                merged(root, head) && clean(&path)?,
                "Only clean, merged worktrees can be removed"
            );
            ensure!(
                output(git(&path).args([
                    "ls-files",
                    "-z",
                    "--others",
                    "--ignored",
                    "--exclude-standard"
                ]))?
                .is_empty(),
                "Worktree still contains ignored files"
            );
            output(git(root).args(["worktree", "remove", "--"]).arg(&path))?;
            jobs().lock().unwrap().remove(&path);
            // Delete only the exact merged ref, never a branch advanced by another process.
            output(git(root).args(["update-ref", "-d", &format!("refs/heads/erhu/{name}"), head]))?;
        }
        _ => bail!("Unknown worktree action"),
    }
    Ok(json!({"message":"OK"}))
}

pub(super) fn handle(root: &Path, op: &str, v: &Value) -> Result<Value> {
    if op == "worktrees" {
        let mut rows = vec![];
        for name in listed(root)? {
            rows.push(state(root, &name)?);
        }
        return Ok(json!(rows));
    }
    let _guard = WRITER
        .lock()
        .map_err(|_| anyhow::anyhow!("Workspace busy"))?;
    if op == "createWorktrees" {
        create(root, v)
    } else {
        action(root, v, op == "runDiff")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_worktree_lifecycle() -> Result<()> {
        let (tmp, source) = repository::tests::repo()?;
        let root = tmp.path().canonicalize()?.join("source");
        // Keep all paths in the temp directory, including worktree siblings.
        fs::create_dir(&root)?;
        fs::rename(source.join(".git"), root.join(".git"))?;
        fs::rename(source.join("one.txt"), root.join("one.txt"))?;
        let bad = json!({"base":"HEAD","items":[{"name":"../bad"}]});
        assert!(handle(&root, "createWorktrees", &bad).is_err());
        let plan = json!({"base":"HEAD","items":[{"name":"fast","tests":"printf 'trial' > one.txt; cat one.txt"},{"name":"failed","tests":"exit 3"}]});
        handle(&root, "createWorktrees", &plan)?;
        let mut rows = vec![];
        for _ in 0..90 {
            let list = handle(&root, "worktrees", &json!({}))?;
            rows = list.as_array().unwrap().clone();
            if rows.iter().all(|v| v["finished"].is_u64()) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(rows.len(), 2);
        let row = rows.iter().find(|v| v["name"] == "fast").unwrap();
        assert_eq!(row["testPassed"], true);
        assert_eq!(row["output"], "trial");
        assert_eq!(
            rows.iter().find(|v| v["name"] == "failed").unwrap()["phase"],
            "error"
        );
        assert_eq!(fs::read_to_string(root.join("one.txt"))?, "old\n");
        let diff = handle(&root, "runDiff", row)?;
        assert_eq!(diff["files"][0]["path"], "one.txt");
        let mut op = json!({"action":"remove","name":"fast","head":row["head"]});
        assert!(handle(&root, "runAction", &op).is_err());
        op["action"] = json!("commit");
        op["tree"] = diff["to"].clone();
        op["message"] = json!("first");
        handle(&root, "runAction", &op)?;
        op["head"] = state(&root, "fast")?["head"].clone();
        op["action"] = json!("remove");
        assert!(handle(&root, "runAction", &op).is_err());
        op["action"] = json!("merge");
        op["destination"] = row["head"].clone();
        op["expectedRef"] = json!("refs/heads/main");
        output(git(&root).args(["switch", "-c", "same-head"]))?;
        assert!(handle(&root, "runAction", &op).is_err());
        assert_eq!(rev(&root, "HEAD")?, op["destination"]);
        output(git(&root).args(["switch", "main"]))?;
        handle(&root, "runAction", &op)?;
        assert_eq!(fs::read_to_string(root.join("one.txt"))?, "trial");
        op["action"] = json!("remove");
        handle(&root, "runAction", &op)?;
        assert!(!directory(&root, "fast")?.exists());
        Ok(())
    }
}

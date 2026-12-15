use crate::files::wire;
use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::MAX_PAYLOAD;
use serde::Deserialize;
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
    time::Duration,
};
use tokio::time::timeout;

const LIMIT: usize = 16 * 1024 * 1024;
static WRITER: Mutex<()> = Mutex::new(());
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

#[derive(Deserialize, Default)]
#[serde(default)]
struct Request {
    op: String,
    path: String,
    cwd: String,
    base: String,
    original: usize,
    port: u16,
    previous: String,
}

pub async fn handle(
    body: &[u8],
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
) -> Result<()> {
    let slot = SLOTS.try_acquire().context("工作区忙，请重试")?;
    let q: Request = serde_json::from_slice(body)?;
    let home = PathBuf::from(
        std::env::var_os("ERHU_WORKSPACE_ROOT").context("服务端未设置 ERHU_WORKSPACE_ROOT")?,
    )
    .canonicalize()?;
    let mut data = Vec::new();
    if q.op == "save" {
        timeout(Duration::from_secs(30), async {
            let mut buf = [0; MAX_PAYLOAD];
            loop {
                let (kind, b) = wire::read(recv, &mut buf).await?;
                if kind == wire::DONE {
                    break;
                }
                ensure!(
                    kind == wire::DATA && data.len() + b.len() <= LIMIT,
                    "保存内容过大"
                );
                data.extend_from_slice(b);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
    }
    let out = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        run(&home, q, data)
    })
    .await??;
    ensure!(out.len() <= LIMIT, "响应超过 16 MiB");
    for part in out.chunks(MAX_PAYLOAD) {
        wire::write(send, wire::DATA, part).await?;
    }
    wire::write(send, wire::DONE, &[]).await
}

fn checked(root: &Path, name: &str) -> Result<PathBuf> {
    let mut p = root.to_owned();
    for c in Path::new(name).components() {
        match c {
            Component::Normal(n) if !n.eq_ignore_ascii_case(".git") => p.push(n),
            Component::CurDir => continue,
            _ => bail!("路径超出项目范围"),
        }
        ensure!(!p.symlink_metadata()?.is_symlink(), "不支持符号链接");
    }
    ensure!(p.canonicalize()?.starts_with(root), "路径超出项目范围");
    Ok(p)
}

fn output(cmd: &mut Command) -> Result<Vec<u8>> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()?;
    let mut out = vec![];
    let result = child
        .stdout
        .take()
        .unwrap()
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut out);
    if out.len() > LIMIT || result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    ensure!(out.len() <= LIMIT, "内容超过 16 MiB");
    ensure!(status.success(), "无法读取项目内容或比较基准");
    Ok(out)
}
fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir).args([
        "--literal-pathspecs",
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
    ]);
    c
}
fn read(p: &Path) -> Result<Vec<u8>> {
    ensure!(p.is_file(), "不是普通文件");
    let mut b = vec![];
    fs::File::open(p)?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut b)?;
    ensure!(b.len() <= LIMIT, "文件超过 16 MiB");
    Ok(b)
}

fn run(home: &Path, q: Request, data: Vec<u8>) -> Result<Vec<u8>> {
    if q.op == "dev" {
        let ports = std::env::var("ERHU_PREVIEW_PORTS").unwrap_or_default();
        ensure!(
            ports.split(',').any(|p| p.trim().parse() == Ok(q.port)),
            "该端口未加入 ERHU_PREVIEW_PORTS"
        );
        ensure!(
            q.path.starts_with('/') && !q.path.contains(['\r', '\n', '#']),
            "无效请求"
        );
        return output(Command::new("curl").args([
            "-q",
            "-gfsS",
            "--noproxy",
            "*",
            "--max-time",
            "8",
            "--max-filesize",
            "16777216",
            &format!("http://127.0.0.1:{}{}", q.port, q.path),
        ]));
    }
    let cwd = if q.cwd.is_empty() {
        home.to_owned()
    } else {
        Path::new(&q.cwd).canonicalize()?
    };
    ensure!(
        cwd.starts_with(home)
            && !cwd
                .strip_prefix(home)?
                .components()
                .any(|n| n.as_os_str().eq_ignore_ascii_case(".git")),
        "终端目录超出 ERHU_WORKSPACE_ROOT"
    );
    if q.op == "open" {
        let repo = output(git(&cwd).args(["rev-parse", "--show-toplevel"]))
            .ok()
            .and_then(|v| String::from_utf8(v).ok())
            .and_then(|s| Path::new(s.trim_end_matches('\n')).canonicalize().ok())
            .filter(|p| p.starts_with(home));
        let root = repo.as_ref().unwrap_or(&cwd);
        let branch = output(git(root).args(["branch", "--show-current"])).unwrap_or_default();
        return Ok(serde_json::to_vec(
            &json!({"root":root,"git":repo.is_some(),"branch":String::from_utf8_lossy(&branch).trim()}),
        )?);
    }
    let name = &q.path;
    if matches!(q.op.as_str(), "list" | "read" | "save") {
        let p = checked(&cwd, name)?;
        if q.op == "list" {
            let mut rows = vec![];
            for entry in fs::read_dir(p)? {
                let e = entry?;
                let t = e.file_type()?;
                if !t.is_file() && !t.is_dir() {
                    continue;
                }
                if let Ok(n) = e.file_name().into_string()
                    && !n.eq_ignore_ascii_case(".git")
                {
                    rows.push(json!({"name":n,"dir":t.is_dir()}));
                    ensure!(rows.len() <= 30000, "目录条目过多");
                }
            }
            return Ok(serde_json::to_vec(&rows)?);
        }
        if q.op == "read" {
            return read(&p);
        }
        let _lock = WRITER.lock().map_err(|_| anyhow::anyhow!("保存忙"))?;
        ensure!(q.original <= data.len(), "无效内容");
        let (old, new) = data.split_at(q.original);
        std::str::from_utf8(new)?;
        let mut tmp = tempfile::NamedTempFile::new_in(p.parent().context("无效路径")?)?;
        tmp.as_file().set_permissions(p.metadata()?.permissions())?;
        tmp.write_all(new)?;
        tmp.as_file().sync_all()?;
        ensure!(read(&p)? == old, "远端文件已变化，请复制草稿后重新打开");
        tmp.persist(&p)?;
        return Ok(vec![]);
    }
    let root = String::from_utf8(output(git(&cwd).args(["rev-parse", "--show-toplevel"]))?)?;
    ensure!(
        Path::new(root.trim_end_matches('\n')).canonicalize()? == cwd,
        "需要仓库根目录"
    );
    if q.op == "snapshot" {
        let temp = tempfile::tempdir()?;
        let index = temp.path().join("index");
        let exec = |args: &[&str]| output(git(&cwd).env("GIT_INDEX_FILE", &index).args(args));
        if output(git(&cwd).args(["rev-parse", "--verify", "HEAD"])).is_ok() {
            exec(&["read-tree", "HEAD"])?;
        }
        exec(&["add", "-A", "--", "."])?;
        return exec(&["write-tree"]);
    }
    let mut bases = vec![];
    let mut diff = git(&cwd);
    let index_dir;
    let empty = || {
        output(git(&cwd).args(["mktree"]))
            .map(|data| String::from_utf8_lossy(&data).trim().to_owned())
    };
    let empty_id;

    if q.base == "last" {
        if output(git(&cwd).args(["rev-parse", "--verify", "HEAD^"])).is_ok() {
            bases.extend(["HEAD^", "HEAD"]);
        } else {
            empty_id = empty()?;
            bases.extend([empty_id.as_str(), "HEAD"]);
        }
    } else if q.base == "HEAD" {
        if output(git(&cwd).args(["rev-parse", "--verify", "HEAD"])).is_ok() {
            bases.push("HEAD");
        } else {
            empty_id = empty()?;
            bases.push(empty_id.as_str());
        }
    } else {
        ensure!(
            matches!(q.base.len(), 40 | 64) && q.base.bytes().all(|b| b.is_ascii_hexdigit()),
            "无效快照"
        );
        // Include files which were untracked when the checkpoint was made.
        index_dir = tempfile::tempdir()?;
        let index = index_dir.path().join("index");
        output(
            git(&cwd)
                .env("GIT_INDEX_FILE", &index)
                .args(["read-tree", &q.base]),
        )?;
        output(
            git(&cwd)
                .env("GIT_INDEX_FILE", &index)
                .args(["add", "-A", "--", "."]),
        )?;
        diff.env("GIT_INDEX_FILE", index)
            .arg("diff")
            .arg("--cached");
        bases.push(&q.base);
    }
    if q.base == "last" || q.base == "HEAD" {
        diff.arg("diff");
    }
    diff.args([
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--find-renames",
    ])
    .args(&bases);
    if q.op == "changes" {
        let mut out = output(diff.args(["--name-status", "-z", "--"]))?;
        if q.base == "HEAD" {
            let extra =
                output(git(&cwd).args(["ls-files", "-z", "--others", "--exclude-standard"]))?;
            for path in extra.split(|b| *b == 0).filter(|p| !p.is_empty()) {
                out.extend_from_slice(b"U\0");
                out.extend_from_slice(path);
                out.push(0);
            }
        }
        return Ok(out);
    }
    ensure!(
        name.split('/')
            .all(|n| !n.is_empty() && n != ".." && !n.eq_ignore_ascii_case(".git")),
        "无效路径"
    );
    if q.op == "lastFile" {
        return output(git(&cwd).args(["show", &format!("HEAD:{name}")]));
    }
    ensure!(q.op == "diff", "未知工作区请求");
    diff.args(["-U4", "--", name]);
    if !q.previous.is_empty() {
        ensure!(
            q.previous
                .split('/')
                .all(|n| !n.is_empty() && n != ".." && !n.eq_ignore_ascii_case(".git")),
            "无效路径"
        );
        diff.arg(q.previous);
    }
    output(&mut diff)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn req(op: &str, path: &str) -> Request {
        Request {
            op: op.into(),
            path: path.into(),
            base: "HEAD".into(),
            ..Default::default()
        }
    }
    #[test]
    fn save_checks_original_and_scope() -> Result<()> {
        let t = tempfile::tempdir()?;
        let dir = t.path().canonicalize()?;
        fs::write(dir.join("test"), "old")?;
        std::os::unix::fs::symlink("/", &dir.join("outside"))?;
        for name in ["../test", "/test", "outside/etc/hosts", ".git/config"] {
            assert!(checked(&dir, name).is_err());
        }
        let save = || {
            run(
                &dir,
                Request {
                    original: 3,
                    ..req("save", "test")
                },
                b"oldnew".to_vec(),
            )
        };
        save()?;
        assert!(save().is_err());
        assert_eq!(run(&dir, req("read", "test"), vec![])?, b"new");
        Ok(())
    }
    #[test]
    fn snapshot_includes_untracked_without_staging() -> Result<()> {
        let t = tempfile::tempdir()?;
        let dir = t.path().canonicalize()?;
        output(git(&dir).arg("init"))?;
        fs::write(dir.join("test"), "one")?;
        let snap = String::from_utf8(run(&dir, req("snapshot", ""), vec![])?)?;
        let changes = || {
            run(
                &dir,
                Request {
                    base: snap.trim().into(),
                    ..req("changes", "")
                },
                vec![],
            )
        };
        assert!(changes()?.is_empty());
        fs::write(dir.join("test"), "two")?;
        assert_eq!(changes()?, b"M\0test\0");
        assert_eq!(run(&dir, req("changes", ""), vec![])?, b"U\0test\0");
        assert!(output(git(&dir).arg("ls-files"))?.is_empty());
        Ok(())
    }
}

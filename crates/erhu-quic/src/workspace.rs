mod mutations;
pub(crate) mod ports;
mod tools;
mod watch;
use crate::files::{broker::Hub, preview, tree, wire};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use erhu_protocol::MAX_PAYLOAD;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashSet,
    fs,
    io::{BufWriter, Read, Seek, Write},
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::timeout;

const LIMIT: usize = 16 * 1024 * 1024;
static WRITER: Mutex<()> = Mutex::new(());
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
static STREAM_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);

#[derive(Deserialize, Default)]
#[serde(default)]
struct Request {
    op: String,
    client: Option<String>,
    path: String,
    cwd: String,
    base: String,
    original: usize,
    port: u16,
    previous: String,
    dir: Option<bool>,
    destination: String,
    overwrite: bool,
}

// Workspace operations use separate QUIC connections. Only a live terminal
// snapshot can introduce a directory; a request path is a selector, never a grant.
pub(crate) struct Pane {
    cwd: PathBuf,
    opened: Mutex<Option<Project>>,
}

#[derive(Clone)]
struct Project {
    root: PathBuf,
    git: bool,
}

impl Pane {
    pub(crate) fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            opened: Mutex::new(None),
        }
    }

    pub(crate) fn cwd_path(&self) -> &Path {
        &self.cwd
    }

    fn project(&self, limit: Option<&Path>, refresh: bool) -> Result<Project> {
        let cwd = self.cwd.canonicalize()?;
        ensure!(cwd.is_dir(), "当前终端目录不可用");
        ensure!(
            limit.is_none_or(|base| cwd.starts_with(base)),
            "终端目录超出 ERHU_WORKSPACE_ROOT"
        );
        ensure!(
            !cwd.components()
                .any(|n| n.as_os_str().eq_ignore_ascii_case(".git")),
            "不能审阅 .git 目录"
        );
        // Returning to an existing tab can skip open. Discover the project once
        // per focused directory, and refresh it on each explicit open.
        if !refresh
            && let Some(project) = self.opened.lock().unwrap().clone()
            && cwd.starts_with(&project.root)
            && limit.is_none_or(|base| project.root.starts_with(base))
        {
            return Ok(project);
        }
        let repo = output(git(&cwd).args(["rev-parse", "--show-toplevel"]))
            .ok()
            .and_then(|v| String::from_utf8(v).ok())
            .and_then(|s| Path::new(s.trim_end_matches('\n')).canonicalize().ok())
            .filter(|p| cwd.starts_with(p) && limit.is_none_or(|base| p.starts_with(base)));
        let project = Project {
            git: repo.is_some(),
            root: repo.unwrap_or(cwd),
        };
        *self.opened.lock().unwrap() = Some(project.clone());
        Ok(project)
    }

    pub(crate) fn update(
        slot: &mut Option<Arc<Self>>,
        view: Option<&erhu_protocol::native_status::View>,
    ) {
        let cwd = view
            .and_then(|v| v.tabs.iter().find(|t| t.id == v.active_tab_id))
            .and_then(|t| t.cwd.as_deref())
            .map(Path::new)
            .filter(|p| p.is_absolute());
        if slot.as_ref().map(|p| p.cwd.as_path()) != cwd {
            *slot = cwd.map(|dir| Arc::new(Self::new(dir.to_owned())));
        }
    }
}

pub async fn handle(
    hub: &Hub,
    connection: &quinn::Connection,
    body: &[u8],
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
) -> Result<()> {
    let q: Request = serde_json::from_slice(body)?;
    if matches!(
        q.op.as_str(),
        "download" | "upload" | "preview" | "tunnel" | "tunnel_pool" | "watch"
    ) {
        let _stream_slot = STREAM_SLOTS
            .try_acquire()
            .context("工作区流通道忙，请重试")?;
        return handle_streaming(hub, connection, q, send, recv).await;
    }

    let slot = SLOTS.try_acquire().context("工作区忙，请重试")?;
    let mut data = Vec::new();
    if matches!(q.op.as_str(), "save" | "tools") {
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
    // Recheck the active directory after receiving the entire save body.
    let hub = hub.clone();
    let out = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let limit = std::env::var_os("ERHU_WORKSPACE_ROOT").map(PathBuf::from);
        if q.op == "tools" && matches!(q.path.as_str(), "handoffs" | "forgetHandoff") {
            return tools::list_handoffs(&q.path, &data, limit.as_deref());
        }
        if q.op == "tools" && matches!(q.path.as_str(), "tasks" | "taskDetail" | "commandBlocks") {
            return tools::inspect(&q.path, &data, limit.as_deref());
        }
        if q.op == "ports" {
            let root = hub
                .workspace_sets(q.client.as_deref())
                .ok()
                .and_then(|(primary, linked)| {
                    resolve_project_for_request(&primary, &linked, limit.as_deref(), &q).ok()
                })
                .map(|p| p.root);
            let list = ports::list_ports(root.as_deref());
            return Ok(serde_json::to_vec(&list)?);
        }
        if q.op == "resolvePath" {
            let (primary, _) = hub.workspace_sets(q.client.as_deref()).unwrap_or_default();
            return resolve_clicked_path(&hub, &primary, limit.as_deref(), &q);
        }
        let (primary, linked) = hub.workspace_sets(q.client.as_deref())?;
        dispatch_with_linked(&hub, &primary, &linked, limit.as_deref(), q, data)
    })
    .await??;
    ensure!(out.len() <= LIMIT, "响应超过 16 MiB");
    for part in out.chunks(MAX_PAYLOAD) {
        wire::write(send, wire::DATA, part).await?;
    }
    wire::write(send, wire::DONE, &[]).await
}

async fn handle_streaming(
    hub: &Hub,
    connection: &quinn::Connection,
    q: Request,
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
) -> Result<()> {
    if q.op == "tunnel" {
        return ports::tunnel(q.port, send, recv).await;
    }
    if q.op == "tunnel_pool" {
        return ports::tunnel_pool(q.port, connection, send, recv).await;
    }
    let hub = hub.clone();
    let limit = std::env::var_os("ERHU_WORKSPACE_ROOT").map(PathBuf::from);
    let op = q.op.clone();
    let path = q.path.clone();
    let destination = q.destination.clone();
    let overwrite = q.overwrite;
    let project = tokio::task::spawn_blocking(move || {
        let (primary, linked) = hub.workspace_sets(q.client.as_deref())?;
        resolve_project_for_request(&primary, &linked, limit.as_deref(), &q)
    })
    .await??;

    match op.as_str() {
        "download" => {
            ensure!(!path.is_empty(), "下载路径不能为空");
            let target = checked(&project.root, &path)?;
            tree::send(send, &target).await
        }
        "upload" => {
            let dir = checked(&project.root, &path)?;
            ensure!(dir.is_dir(), "上传目标必须是目录");
            ensure!(
                !destination.is_empty() && !destination.eq_ignore_ascii_case(".git"),
                "无效上传文件名"
            );
            let leaf = tree::name(destination.as_bytes())?;
            let target = dir.join(leaf);
            wire::write(send, wire::ACCEPT, &[]).await?;
            tree::receive(recv, &target, overwrite).await?;
            wire::write(send, wire::DONE, &[]).await
        }
        "preview" => {
            let mut target = checked(&project.root, &path)?;
            if target.is_dir() {
                let index_rel = if path.is_empty() {
                    "index.html".to_owned()
                } else {
                    format!("{}/index.html", path.trim_end_matches('/'))
                };
                target = checked(&project.root, &index_rel)?;
            }
            let root = preview::open_site(&target)?;
            let name = target.file_name().context("缺少入口文件名")?.as_bytes();
            wire::send_json(send, wire::ACCEPT, &json!({"entry": STANDARD.encode(name)})).await?;
            if let Err(error) = preview::serve(recv, send, &root).await
                && error
                    .downcast_ref::<std::io::Error>()
                    .is_none_or(|e| e.kind() != std::io::ErrorKind::UnexpectedEof)
            {
                return Err(error);
            }
            Ok(())
        }
        "watch" => watch::run(&project.root, send, recv).await,
        _ => bail!("未知工作区流请求"),
    }
}

fn resolve_project_for_request(
    primary: &[Arc<Pane>],
    linked: &[Arc<Pane>],
    limit: Option<&Path>,
    q: &Request,
) -> Result<Project> {
    let limit = limit
        .map(|dir| -> Result<PathBuf> {
            ensure!(
                dir.is_absolute() && dir.is_dir(),
                "ERHU_WORKSPACE_ROOT 必须是有效的绝对目录"
            );
            Ok(dir.canonicalize()?)
        })
        .transpose()?;
    resolve_with_linked(primary, linked, limit.as_deref(), q)
}

fn parse_clicked_target(raw: &str) -> (&str, Option<u32>, Option<u32>) {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '<' | '>'));
    let trimmed = trimmed.strip_prefix("file://").unwrap_or(trimmed);

    // Handle `#L10` or `#L10-L20` fragment
    if let Some((base, frag)) = trimmed.split_once('#') {
        let frag = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l'));
        if let Some(frag) = frag {
            let mut parts = frag.split('-');
            let start = parts.next().and_then(|s| s.parse::<u32>().ok());
            let end = parts.next().and_then(|s| {
                s.strip_prefix('L')
                    .or_else(|| s.strip_prefix('l'))
                    .unwrap_or(s)
                    .parse::<u32>()
                    .ok()
            });
            if start.is_some() {
                return (base, start, end);
            }
        }
    }

    // Handle trailing `:line` or `:line:col`
    let mut path = trimmed;
    let mut line = None;
    if let Some((head, tail)) = path.rsplit_once(':')
        && let Ok(num) = tail.parse::<u32>()
    {
        if let Some((head2, tail2)) = head.rsplit_once(':')
            && let Ok(line_num) = tail2.parse::<u32>()
        {
            path = head2;
            line = Some(line_num);
        } else {
            path = head;
            line = Some(num);
        }
    }
    (path, line, None)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            nix::unistd::User::from_uid(nix::unistd::geteuid())
                .ok()
                .flatten()
                .map(|u| u.dir)
        })
}

fn resolve_clicked_path(
    hub: &Hub,
    panes: &[Arc<Pane>],
    limit: Option<&Path>,
    q: &Request,
) -> Result<Vec<u8>> {
    let limit = limit
        .map(|dir| -> Result<PathBuf> {
            ensure!(
                dir.is_absolute() && dir.is_dir(),
                "ERHU_WORKSPACE_ROOT 必须是有效的绝对目录"
            );
            Ok(dir.canonicalize()?)
        })
        .transpose()?;

    let (raw_path, line, end_line) = parse_clicked_target(&q.path);
    ensure!(!raw_path.is_empty(), "路径不能为空");

    // Expand leading `~` or `~/`
    let expanded = if raw_path == "~" {
        home_dir().context("无法解析主目录")?
    } else if let Some(rest) = raw_path.strip_prefix("~/") {
        home_dir().context("无法解析主目录")?.join(rest)
    } else if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        let base = if !q.cwd.is_empty() && Path::new(&q.cwd).is_absolute() {
            PathBuf::from(&q.cwd)
        } else if let Some(pane) = panes.first() {
            pane.cwd.clone()
        } else if let Some(ref root) = limit {
            root.clone()
        } else {
            bail!("无法确定相对路径的基准目录");
        };
        base.join(raw_path)
    };

    let target = expanded.canonicalize().context("目标路径不存在")?;
    ensure!(
        limit.as_deref().is_none_or(|base| target.starts_with(base)),
        "目标路径超出 ERHU_WORKSPACE_ROOT"
    );
    ensure!(
        !target
            .components()
            .any(|n| n.as_os_str().eq_ignore_ascii_case(".git")),
        "不能审阅 .git 目录"
    );

    let is_dir = target.is_dir();
    let dir_for_project = if is_dir {
        target.clone()
    } else {
        target
            .parent()
            .context("无法解析文件所在目录")?
            .to_path_buf()
    };
    let project = Pane::new(dir_for_project.clone()).project(limit.as_deref(), true)?;
    let relative = target
        .strip_prefix(&project.root)
        .unwrap_or(Path::new(""))
        .to_string_lossy()
        .into_owned();
    let branch = if project.git {
        output(git(&project.root).args(["branch", "--show-current"])).unwrap_or_default()
    } else {
        Vec::new()
    };
    let active_root = panes
        .first()
        .and_then(|p| p.project(limit.as_deref(), false).ok())
        .map(|p| p.root);
    let in_active = active_root.as_deref() == Some(project.root.as_path());
    hub.remember_workspace(q.client.as_deref(), project.root.clone());

    Ok(serde_json::to_vec(&json!({
        "root": project.root,
        "path": relative,
        "dir": is_dir,
        "git": project.git,
        "branch": String::from_utf8_lossy(&branch).trim(),
        "line": line,
        "endLine": end_line,
        "inActiveWorkspace": in_active,
    }))?)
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

#[cfg(test)]
fn dispatch(
    panes: &[Arc<Pane>],
    limit: Option<&Path>,
    q: Request,
    data: Vec<u8>,
) -> Result<Vec<u8>> {
    dispatch_with_linked(&Hub::default(), panes, &[], limit, q, data)
}

fn dispatch_with_linked(
    hub: &Hub,
    primary: &[Arc<Pane>],
    linked: &[Arc<Pane>],
    limit: Option<&Path>,
    q: Request,
    data: Vec<u8>,
) -> Result<Vec<u8>> {
    let limit = limit
        .map(|dir| -> Result<PathBuf> {
            ensure!(
                dir.is_absolute() && dir.is_dir(),
                "ERHU_WORKSPACE_ROOT 必须是有效的绝对目录"
            );
            Ok(dir.canonicalize()?)
        })
        .transpose()?;
    let project = resolve_with_linked(primary, linked, limit.as_deref(), &q)?;
    if q.op == "open" {
        // Keep only the root already validated by resolve_with_linked. A later
        // cd may change the focused pane, never the target of an existing save.
        hub.remember_workspace(q.client.as_deref(), project.root.clone());
        let branch = if project.git {
            output(git(&project.root).args(["branch", "--show-current"])).unwrap_or_default()
        } else {
            Vec::new()
        };
        return Ok(serde_json::to_vec(&json!({
            "canDelete": true,
            "canManageFiles": true,
            "canTransfer": true,
            "canPreview": true,
            "canPorts": true,
            "canTunnel": true,
            "canWatch": true,
            "canWorkbench": true,
            "canResolvePath": true,
            "root": project.root,
            "git": project.git,
            "branch": String::from_utf8_lossy(&branch).trim(),
        }))?);
    }
    if q.op == "list" {
        return list(&project, &q.path);
    }
    if q.op == "tools" {
        return tools::run(&project, &q.path, &data);
    }
    run(&project.root, q, data)
}

#[cfg(test)]
fn resolve(panes: &[Arc<Pane>], limit: Option<&Path>, q: &Request) -> Result<Project> {
    resolve_with_linked(panes, &[], limit, q)
}

fn resolve_with_linked(
    primary: &[Arc<Pane>],
    linked: &[Arc<Pane>],
    limit: Option<&Path>,
    q: &Request,
) -> Result<Project> {
    let requested = Path::new(&q.cwd);
    let opening = q.op == "open";
    if primary.is_empty() && (q.cwd.is_empty() || linked.is_empty()) {
        // Custom layouts without native status can still use an explicit root.
        if let Some(root) = limit
            && ((opening && q.cwd.is_empty()) || requested == root)
        {
            return Pane::new(root.to_owned()).project(limit, opening);
        }
        bail!("尚未获取当前终端目录，请等待标签栏显示路径后重试");
    }
    for pane in primary {
        if opening {
            if pane.cwd == requested || (q.client.is_some() && q.cwd.is_empty()) {
                return pane.project(limit, true);
            }
        } else if requested.is_absolute() && pane.cwd.starts_with(requested) {
            // A Git root can be above the focused directory. Never accept an
            // arbitrary ancestor or silently retarget a pending save.
            let project = pane.project(limit, false)?;
            if project.root == requested {
                return Ok(project);
            }
        }
    }
    // Linked workspaces (from open or resolvePath) only match an explicit non-empty cwd.
    if !q.cwd.is_empty() && requested.is_absolute() {
        for pane in linked {
            if opening && pane.cwd == requested {
                return pane.project(limit, true);
            }
            if !opening && pane.cwd.starts_with(requested) {
                let project = pane.project(limit, false)?;
                if project.root == requested {
                    return Ok(project);
                }
            }
        }
    }
    bail!("终端目录已变化，请返回终端重新打开审阅")
}

fn list(project: &Project, name: &str) -> Result<Vec<u8>> {
    let dir = checked(&project.root, name)?;
    let mut entries = vec![];
    for entry in fs::read_dir(&dir)? {
        let e = entry?;
        let t = e.file_type()?;
        if (t.is_file() || t.is_dir())
            && let Ok(n) = e.file_name().into_string()
            && !n.eq_ignore_ascii_case(".git")
        {
            entries.push((n, t.is_dir()));
            ensure!(entries.len() <= 30000, "目录条目过多");
        }
    }
    // Git metadata is optional. Failure must not prevent browsing files.
    let ignored = if project.git && !entries.is_empty() {
        ignored_entries(&project.root, dir.strip_prefix(&project.root)?, &entries)
            .unwrap_or_default()
    } else {
        HashSet::new()
    };
    let rows: Vec<_> = entries
        .into_iter()
        .map(|(name, dir)| {
            let mut row = json!({"name":name,"dir":dir});
            if ignored.contains(&name) {
                row["ignored"] = json!(true);
            }
            row
        })
        .collect();
    Ok(serde_json::to_vec(&rows)?)
}

fn ignored_entries(
    root: &Path,
    folder: &Path,
    entries: &[(String, bool)],
) -> Result<HashSet<String>> {
    // One Git process per listing. NUL framing preserves newlines and ./ protects
    // leading colons since check-ignore rejects --literal-pathspecs.
    let mut input = BufWriter::new(tempfile::tempfile()?);
    let prefix = if folder.as_os_str().is_empty() {
        "./".to_owned()
    } else {
        format!("./{}/", folder.to_str().context("无效路径")?)
    };
    // check-ignore echoes a subset of its input. Bound both even when a
    // deeply nested directory has thousands of entries.
    let mut bytes = 0;
    for (name, _) in entries {
        bytes += prefix.len() + name.len() + 1;
        ensure!(bytes <= LIMIT, "目录路径总长度超过限制");
        write!(input, "{prefix}{name}\0")?;
    }
    input.rewind()?;
    let result = git(root)
        .args(["--no-literal-pathspecs", "check-ignore", "-z", "--stdin"])
        .stdin(input.into_inner()?)
        .stderr(Stdio::null())
        .output()?;
    if !result.status.success() {
        return Ok(HashSet::new());
    }
    Ok(std::str::from_utf8(&result.stdout)?
        .split_terminator('\0')
        .filter_map(|p| p.strip_prefix(&prefix).map(str::to_owned))
        .collect())
}

// Walk each component with O_NOFOLLOW, including the canonical project path.
// Keep the parent open so a renamed ancestor cannot redirect an unlink.
fn run(cwd: &Path, q: Request, data: Vec<u8>) -> Result<Vec<u8>> {
    if matches!(q.op.as_str(), "delete" | "create" | "copy" | "move") {
        ensure!(q.base != "last", "不能更改历史版本");
        let _lock = WRITER.lock().map_err(|_| anyhow::anyhow!("工作区忙"))?;
        mutations::apply(cwd, &q)?;
        return Ok(vec![]);
    }
    if q.op == "dev" {
        ensure!(
            ports::is_port_allowed(q.port)?,
            "该端口未放行（非当前用户监听端口且未加入 ERHU_PREVIEW_PORTS）"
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
    let name = &q.path;
    if matches!(q.op.as_str(), "read" | "save") {
        let p = checked(cwd, name)?;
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
    let root = String::from_utf8(output(git(cwd).args(["rev-parse", "--show-toplevel"]))?)?;
    ensure!(
        Path::new(root.trim_end_matches('\n')).canonicalize()? == cwd,
        "需要仓库根目录"
    );
    if q.op == "snapshot" {
        let temp = tempfile::tempdir()?;
        let index = temp.path().join("index");
        let exec = |args: &[&str]| output(git(cwd).env("GIT_INDEX_FILE", &index).args(args));
        if output(git(cwd).args(["rev-parse", "--verify", "HEAD"])).is_ok() {
            exec(&["read-tree", "HEAD"])?;
        }
        exec(&["add", "-A", "--", "."])?;
        return exec(&["write-tree"]);
    }
    let mut bases = vec![];
    let mut diff = git(cwd);
    let index_dir;
    let empty = || {
        output(git(cwd).args(["mktree"]))
            .map(|data| String::from_utf8_lossy(&data).trim().to_owned())
    };
    let empty_id;

    if q.base == "last" {
        if output(git(cwd).args(["rev-parse", "--verify", "HEAD^"])).is_ok() {
            bases.extend(["HEAD^", "HEAD"]);
        } else {
            empty_id = empty()?;
            bases.extend([empty_id.as_str(), "HEAD"]);
        }
    } else if q.base == "HEAD" {
        if output(git(cwd).args(["rev-parse", "--verify", "HEAD"])).is_ok() {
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
            git(cwd)
                .env("GIT_INDEX_FILE", &index)
                .args(["read-tree", &q.base]),
        )?;
        output(
            git(cwd)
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
                output(git(cwd).args(["ls-files", "-z", "--others", "--exclude-standard"]))?;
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
        return output(git(cwd).args(["show", &format!("HEAD:{name}")]));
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
    fn delete(root: &Path, path: &str, dir: bool) -> Result<()> {
        mutations::apply(
            root,
            &Request {
                dir: Some(dir),
                ..req("delete", path)
            },
        )
    }

    fn req(op: &str, path: &str) -> Request {
        Request {
            op: op.into(),
            path: path.into(),
            base: "HEAD".into(),
            ..Default::default()
        }
    }
    fn at(op: &str, cwd: &Path) -> Request {
        Request {
            cwd: cwd.to_string_lossy().into_owned(),
            ..req(op, "")
        }
    }

    #[test]
    fn follows_only_the_focused_tab_and_forgets_stale_roots() -> Result<()> {
        use erhu_protocol::native_status::{Tab, View};
        let temp = tempfile::tempdir()?;
        let parent = temp.path().canonicalize()?;
        let dirs = [parent.join("one"), parent.join("two")];
        for dir in &dirs {
            fs::create_dir(dir)?;
        }
        let mut view = View {
            can_move_tab: true,
            session: "main".into(),
            active_tab_id: 1,
            external_status: false,
            bar_row: Some(24),
            spc_pane: None,
            tabs: dirs
                .iter()
                .enumerate()
                .map(|(id, dir)| Tab {
                    id: id as u64,
                    title: String::new(),
                    process_name: None,
                    cwd: Some(dir.to_string_lossy().into_owned()),
                    activity: None,
                })
                .collect(),
        };
        let mut slot = None;
        Pane::update(&mut slot, Some(&view));
        let open = at("open", &dirs[1]);
        let panes = slot.as_slice();
        let project = resolve(panes, None, &open)?;
        assert_eq!(project.root, dirs[1]);
        assert!(!project.git);
        assert!(resolve(panes, None, &at("open", &dirs[0])).is_err());
        assert!(resolve(panes, None, &at("read", &parent)).is_err());
        assert!(resolve(panes, None, &req("open", "")).is_err());
        let bound = Request {
            client: Some("client-1".into()),
            ..req("open", "")
        };
        assert_eq!(resolve(panes, None, &bound)?.root, dirs[1]);
        view.active_tab_id = 0;
        Pane::update(&mut slot, Some(&view));
        assert!(resolve(slot.as_slice(), None, &at("save", &dirs[1])).is_err());
        assert_eq!(resolve(slot.as_slice(), None, &bound)?.root, dirs[0]);
        view.tabs[0].cwd = None;
        Pane::update(&mut slot, Some(&view));
        assert!(slot.is_none());
        assert!(resolve(slot.as_slice(), None, &open).is_err());
        assert!(resolve(slot.as_slice(), None, &bound).is_err());
        Ok(())
    }

    #[test]
    fn git_discovery_respects_optional_boundary() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().canonicalize()?;
        output(git(&repo).arg("init"))?;
        let sub = repo.join("src");
        fs::create_dir(&sub)?;
        let panes = [Arc::new(Pane::new(sub.clone()))];
        let open = at("open", &sub);
        let result = resolve(&panes, None, &open)?;
        assert!(result.git);
        assert_eq!(result.root, repo);
        assert!(resolve(&panes, None, &at("changes", &repo)).is_ok());
        assert!(resolve(&panes, None, &at("open", &repo)).is_err());
        assert!(resolve(&panes, Some(&sub), &at("save", &repo)).is_err());
        let limited = resolve(&panes, Some(&sub), &open)?;
        assert!(!limited.git);
        assert_eq!(limited.root, sub);
        assert!(resolve(&panes, Some(&repo.join("other")), &open).is_err());
        assert!(dispatch(&panes, Some(Path::new(".")), open, vec![]).is_err());
        assert_eq!(resolve(&[], Some(&sub), &req("open", ""))?.root, sub);
        assert!(resolve(&[], Some(&sub), &at("read", &repo)).is_err());
        Ok(())
    }

    #[test]
    fn symlinked_pane_cannot_escape_configured_root() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let limit = base.join("allowed");
        fs::create_dir(&limit)?;
        let link = limit.join("link");
        std::os::unix::fs::symlink(&base, &link)?;
        let panes = [Arc::new(Pane::new(link.clone()))];
        assert!(resolve(&panes, Some(&limit), &at("open", &link)).is_err());
        Ok(())
    }

    #[test]
    fn deletes_files_and_nonempty_folders_only_in_the_active_project() -> Result<()> {
        let t = tempfile::tempdir()?;
        let root = t.path().canonicalize()?;
        let panes = [Arc::new(Pane::new(root.clone()))];
        let open: serde_json::Value =
            serde_json::from_slice(&dispatch(&panes, None, at("open", &root), vec![])?)?;
        assert_eq!(open["canDelete"], true);
        assert_eq!(open["canManageFiles"], true);
        assert_eq!(open["canTransfer"], true);
        assert_eq!(open["canPreview"], true);
        assert_eq!(open["canPorts"], true);
        assert_eq!(open["canTunnel"], true);
        assert_eq!(open["canWatch"], true);
        let remove = |path: &str, dir| {
            dispatch(
                &panes,
                None,
                Request {
                    path: path.into(),
                    dir: Some(dir),
                    ..at("delete", &root)
                },
                vec![],
            )
        };
        fs::create_dir_all(root.join("目录 A/sub"))?;
        fs::write(root.join("目录 A/sub/file"), "data")?;
        fs::write(root.join("keep"), "keep")?;
        std::os::unix::fs::symlink(&root, root.join("目录 A/link"))?;
        assert!(remove("目录 A", false).is_err());
        assert!(remove("keep", true).is_err());
        assert!(remove("目录 A/link/keep", false).is_err());
        assert!(remove("目录 A/link", false).is_err());
        assert!(remove("目录 A", true)?.is_empty());
        assert!(!root.join("目录 A").exists());
        assert_eq!(fs::read(root.join("keep"))?, b"keep");
        assert!(remove("keep", false)?.is_empty());
        assert!(!root.join("keep").exists());
        assert!(remove("keep", false).is_err());
        Ok(())
    }

    #[test]
    fn delete_protects_roots_and_nested_repositories() -> Result<()> {
        let t = tempfile::tempdir()?;
        let root = t.path().canonicalize()?;
        fs::create_dir_all(root.join("folder/sub"))?;
        fs::write(root.join("folder/a"), "keep")?;
        fs::write(root.join("folder/sub/.git"), "keep")?;
        for path in [
            "",
            ".",
            "./",
            "..",
            "/",
            "folder/..",
            "folder/.",
            "folder//sub",
            "folder",
            "folder/sub/.git",
            "folder/sub/.GIT",
        ] {
            assert!(delete(&root, path, true).is_err(), "{path}");
        }
        assert!(delete(&root, "folder/sub/.git", false).is_err());
        assert!(run(&root, req("delete", "folder/a"), vec![]).is_err());
        let request = Request {
            dir: Some(false),
            base: "last".into(),
            ..req("delete", "folder/a")
        };
        assert!(run(&root, request, vec![]).is_err());
        assert!(root.join("folder/a").exists());
        assert!(root.join("folder/sub/.git").exists());
        Ok(())
    }

    fn mutate(root: &Path, op: &str, path: &str, dir: bool, destination: &str) -> Result<()> {
        let q = Request {
            dir: Some(dir),
            destination: destination.into(),
            ..req(op, path)
        };
        assert!(run(root, q, vec![])?.is_empty());
        Ok(())
    }

    #[test]
    fn creates_copies_and_moves_files_and_directories() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let t = tempfile::tempdir()?;
        let root = t.path().canonicalize()?;
        let change = |op, path, dir, dest| mutate(&root, op, path, dir, dest);
        change("create", "目录 A", true, "")?;
        change("create", "目录 A/.script", false, "")?;
        let script = root.join("目录 A/.script");
        assert_eq!(fs::metadata(&script)?.len(), 0);
        fs::write(&script, [0, 128, 255])?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        change("create", "目录 A/empty", true, "")?;
        symlink(".script", root.join("目录 A/link"))?;
        change("copy", "目录 A", true, "副本")?;
        assert!(root.join("副本/empty").is_dir());
        assert_eq!(fs::read_link(root.join("副本/link"))?, Path::new(".script"));
        assert_ne!(
            fs::metadata(root.join("副本/.script"))?
                .permissions()
                .mode()
                & 0o100,
            0
        );
        change("move", "副本/.script", false, "renamed")?;
        change("copy", "renamed", false, "副本/new")?;
        change("move", "副本", true, "目录 A/sub")?;
        assert!(!root.join("副本").exists());
        assert!(!root.join("目录 A/sub/.script").exists());
        fs::write(&script, b"changed")?;
        assert_eq!(fs::read(root.join("目录 A/sub/new"))?, [0, 128, 255]);
        assert_eq!(fs::read(root.join("renamed"))?, [0, 128, 255]);
        Ok(())
    }

    #[test]
    fn file_management_never_overwrites_or_follows_links() -> Result<()> {
        let t = tempfile::tempdir()?;
        let root = t.path().canonicalize()?;
        fs::create_dir_all(root.join("src/nested"))?;
        fs::write(root.join("src/file"), b"source")?;
        fs::write(root.join("taken"), b"keep")?;
        std::os::unix::fs::symlink("src/nested", root.join("alias"))?;
        for op in ["copy", "move"] {
            for target in [
                "",
                "taken",
                "src/file",
                "../outside",
                ".GiT/new",
                "/tmp/absolute",
                "alias/new",
            ] {
                assert!(mutate(&root, op, "src/file", false, target).is_err());
            }
            for target in ["src", "src/nested/self", "alias/self"] {
                assert!(mutate(&root, op, "src", true, target).is_err());
            }
            assert!(mutate(&root, op, "src/file", true, "new").is_err());
            assert!(mutate(&root, op, "alias", true, "new").is_err());
            assert!(mutate(&root, op, "alias/new", false, "new").is_err());
        }
        for target in ["", "taken", "../outside", "alias/name", ".git", "a//b"] {
            assert!(mutate(&root, "create", target, false, "").is_err());
        }
        for op in ["create", "copy", "move"] {
            assert!(run(&root, req(op, "src/file"), vec![]).is_err());
            let last = Request {
                base: "last".into(),
                dir: Some(false),
                destination: "new".into(),
                ..req(op, "src/file")
            };
            assert!(run(&root, last, vec![]).is_err());
        }
        fs::create_dir(root.join("src/nested/.git"))?;
        for op in ["copy", "move"] {
            assert!(mutate(&root, op, "src", true, "new").is_err());
        }
        assert!(!root.join("new").exists());
        assert_eq!(fs::read_dir(&root)?.count(), 3);
        assert_eq!(fs::read(root.join("src/file"))?, b"source");
        assert_eq!(fs::read(root.join("taken"))?, b"keep");
        Ok(())
    }

    #[test]
    fn save_checks_original_and_scope() -> Result<()> {
        let t = tempfile::tempdir()?;
        let dir = t.path().canonicalize()?;
        fs::write(dir.join("test"), "old")?;
        std::os::unix::fs::symlink("/", dir.join("outside"))?;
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
    fn lists_ignored_names_without_hiding_files_or_changing_status() -> Result<()> {
        let t = tempfile::tempdir()?;
        let dir = t.path().canonicalize()?;
        output(git(&dir).arg("init"))?;
        fs::create_dir(dir.join("out"))?;
        fs::create_dir(dir.join("子目录"))?;
        fs::write(dir.join(".gitignore"), "out/\n*.log\n:abc\n")?;
        fs::write(dir.join("子目录/.gitignore"), "!keep.log\n")?;
        for file in [
            "out/report.html",
            "子目录/keep.log",
            "子目录/换\n行.log",
            "tracked.log",
            ":abc",
        ] {
            fs::write(dir.join(file), "")?;
        }
        output(git(&dir).args(["add", "-f", "tracked.log"]))?;
        let project = Project {
            root: dir.clone(),
            git: true,
        };
        let rows = |path: &str| -> Result<Vec<serde_json::Value>> {
            Ok(serde_json::from_slice(&list(&project, path)?)?)
        };
        let root = rows("")?;
        assert!(root.contains(&json!({"name":"out","dir":true,"ignored":true})));
        assert!(root.contains(&json!({"name":":abc","dir":false,"ignored":true})));
        assert!(root.contains(&json!({"name":"tracked.log","dir":false})));
        assert!(rows("out")?.contains(&json!({"name":"report.html","dir":false,"ignored":true})));
        let nested = rows("子目录")?;
        assert!(nested.contains(&json!({"name":"keep.log","dir":false})));
        assert!(nested.contains(&json!({"name":"换\n行.log","dir":false,"ignored":true})));
        assert!(list(&project, "../").is_err());
        let limited = Project {
            root: dir,
            git: false,
        };
        assert!(!String::from_utf8(list(&limited, "")?)?.contains("ignored"));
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

    #[test]
    fn keep_open_project_across_terminal_directory_change() -> Result<()> {
        let t = tempfile::tempdir()?;
        let base = t.path().canonicalize()?;
        let first = base.join("a");
        let second = base.join("b");
        fs::create_dir_all(&first)?;
        fs::create_dir_all(&second)?;
        fs::write(first.join("one"), "a")?;
        fs::write(second.join("one"), "b")?;
        let hub = Hub::default();
        let dirs = [Arc::new(Pane::new(first.clone()))];
        let next = [Arc::new(Pane::new(second.clone()))];
        dispatch_with_linked(&hub, &dirs, &[], None, at("open", &first), vec![])?;
        let (_, linked) = hub.workspace_sets(None)?;
        let mut read = at("read", &first);
        read.path = "one".into();
        assert_eq!(
            dispatch_with_linked(&hub, &next, &linked, None, read, vec![])?,
            b"a"
        );
        let mut save = at("save", &first);
        save.path = "one".into();
        save.original = 1;
        dispatch_with_linked(&hub, &next, &linked, None, save, b"ax".to_vec())?;
        assert_eq!(fs::read(first.join("one"))?, b"x");
        assert_eq!(fs::read(second.join("one"))?, b"b");
        assert!(resolve_with_linked(&next, &linked, Some(&second), &at("read", &first)).is_err());
        Ok(())
    }

    #[test]
    fn resolves_clicked_paths_with_lines_and_cross_repo_roots() -> Result<()> {
        let t = tempfile::tempdir()?;
        let base = t.path().canonicalize()?;
        let active_dir = base.join("active");
        let other_repo = base.join("other");
        fs::create_dir_all(&active_dir)?;
        fs::create_dir_all(other_repo.join("src"))?;
        output(git(&other_repo).arg("init"))?;
        let file = other_repo.join("src/app.swift");
        fs::write(&file, "let x = 1\n")?;

        let hub = Hub::default();
        let panes = [Arc::new(Pane::new(active_dir.clone()))];
        let query = Request {
            op: "resolvePath".into(),
            path: format!("file://{}#L10-L25", file.display()),
            ..Default::default()
        };
        let resolved: serde_json::Value =
            serde_json::from_slice(&resolve_clicked_path(&hub, &panes, None, &query)?)?;
        assert_eq!(resolved["root"], other_repo.to_string_lossy().as_ref());
        assert_eq!(resolved["path"], "src/app.swift");
        assert_eq!(resolved["git"], true);
        assert_eq!(resolved["line"], 10);
        assert_eq!(resolved["endLine"], 25);
        assert_eq!(resolved["inActiveWorkspace"], false);

        // Once resolved, reading from the linked workspace root succeeds,
        // while an empty-cwd open still refuses to leak a linked workspace.
        let (primary, linked) = hub.workspace_sets(None)?;
        let read_req = Request {
            op: "read".into(),
            cwd: other_repo.to_string_lossy().into_owned(),
            path: "src/app.swift".into(),
            ..Default::default()
        };
        assert_eq!(
            dispatch_with_linked(&hub, &primary, &linked, None, read_req, vec![])?,
            b"let x = 1\n"
        );
        let empty_open = Request {
            op: "open".into(),
            client: Some("client-1".into()),
            ..Default::default()
        };
        assert!(resolve_with_linked(&[], &linked, None, &empty_open).is_err());

        // ERHU_WORKSPACE_ROOT boundary is strictly enforced.
        let blocked = resolve_clicked_path(&hub, &panes, Some(&active_dir), &query);
        assert!(blocked.is_err());

        // Also parses `:line:col` suffixes.
        let (p, l, e) = parse_clicked_target("src/main.rs:42:8");
        assert_eq!((p, l, e), ("src/main.rs", Some(42), None));
        Ok(())
    }
}

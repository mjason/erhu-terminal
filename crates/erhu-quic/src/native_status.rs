use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use erhu_protocol::native_status::{LocalCommand, LocalEvent, TabAction, View};
use erhu_protocol::{Kind, MAX_PAYLOAD, NATIVE_METRICS, NATIVE_SPC, SelectTab};
use quinn::{Connection, RecvStream, SendStream};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::{
    UnixListener, UnixStream,
    unix::{OwnedReadHalf, OwnedWriteHalf},
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::files::broker::Registration;
use crate::stream;

struct Source {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
}

impl Source {
    fn new(socket: UnixStream) -> Self {
        let (read, writer) = socket.into_split();
        Self {
            lines: BufReader::new(read).lines(),
            writer,
        }
    }

    async fn command(&mut self, command: LocalCommand) -> Result<()> {
        let mut bytes = serde_json::to_vec(&command)?;
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await?;
        Ok(())
    }
}

pub(crate) struct Channel {
    listener: UnixListener,
    source: Source,
    first: View,
    send: SendStream,
    recv: RecvStream,
}

impl Channel {
    pub fn external_status(&self) -> bool {
        self.first.external_status
    }

    pub async fn negotiate(listener: UnixListener, connection: &Connection) -> Result<Self> {
        timeout(Duration::from_secs(6), async {
            let (socket, _) = listener.accept().await?;
            let mut source = Source::new(socket);
            loop {
                let line = source
                    .lines
                    .next_line()
                    .await?
                    .context("status source closed")?;
                if let LocalEvent::View(first) = serde_json::from_str(&line)? {
                    ensure!(
                        first.external_status || first.bar_row.is_some(),
                        "current layout uses the terminal bar"
                    );
                    let (send, recv) = connection.open_bi().await?;
                    stream::prioritize_interactive(&send)?;
                    source.command(LocalCommand::Enable).await?;
                    return Ok(Self {
                        listener,
                        source,
                        first,
                        send,
                        recv,
                    });
                }
            }
        })
        .await?
    }

    pub async fn run(self, registration: &Registration, capabilities: u32) -> Result<()> {
        let Self {
            listener,
            source,
            first,
            mut send,
            mut recv,
        } = self;
        let (requests, input) = mpsc::channel(8);
        tokio::select! {
            result = read_requests(&mut recv, requests, capabilities) => result,
            result = relay(listener, source, first, &mut send, input, registration, capabilities & NATIVE_SPC != 0) => result,
        }
    }
}

#[derive(Debug, PartialEq)]
enum Action {
    Select,
    Spc(u32, String),
    Tab(TabAction),
    TaskInput(erhu_protocol::native_status::TaskInput),
}

struct Request {
    target: SelectTab,
    action: Action,
}

impl Request {
    fn decode(kind: Kind, body: &[u8], capabilities: u32) -> Result<Self> {
        match kind {
            Kind::TaskInput if capabilities & erhu_protocol::TASK_INPUT != 0 && body.len() > 20 => {
                let target = SelectTab::decode(&body[..20])?;
                let input: erhu_protocol::native_status::TaskInput =
                    serde_json::from_slice(&body[20..])?;
                ensure!(
                    input.generation.is_some() != input.ended.is_some(),
                    "ambiguous input target"
                );
                Ok(Self {
                    target,
                    action: Action::TaskInput(input),
                })
            }
            Kind::SelectTab => Ok(Self {
                target: SelectTab::decode(body)?,
                action: Action::Select,
            }),
            Kind::MoveTab | Kind::RenameTab | Kind::CloseTab
                if capabilities & erhu_protocol::TAB_ACTIONS != 0 && body.len() >= 20 =>
            {
                let target = SelectTab::decode(&body[..20])?;
                let action = match (kind, &body[20..]) {
                    (Kind::MoveTab, rest) if rest.len() == 9 && rest[8] <= 1 => {
                        let anchor = u64::from_be_bytes(rest[..8].try_into()?);
                        ensure!(target.tab_id != anchor, "self move");
                        TabAction::Move {
                            anchor,
                            after: rest[8] == 1,
                        }
                    }
                    (Kind::RenameTab, rest) if rest.len() <= 1024 => {
                        let name = std::str::from_utf8(rest)?;
                        ensure!(
                            !name.chars().any(char::is_control) && name.chars().count() <= 256,
                            "invalid title"
                        );
                        TabAction::Rename(name.trim().into())
                    }
                    (Kind::CloseTab, []) => TabAction::Close,
                    _ => anyhow::bail!("invalid tab action"),
                };
                Ok(Self {
                    target,
                    action: Action::Tab(action),
                })
            }
            Kind::SpcAction
                if capabilities & NATIVE_SPC != 0 && (25..=27).contains(&body.len()) =>
            {
                let target = SelectTab::decode(&body[..20])?;
                let pane = u32::from_be_bytes(body[20..24].try_into()?);
                let path = std::str::from_utf8(&body[24..])?;
                ensure!(erhu_protocol::spc::is_leaf(path), "invalid SPC action");
                Ok(Self {
                    target,
                    action: Action::Spc(pane, path.to_owned()),
                })
            }
            _ => anyhow::bail!("unexpected status command"),
        }
    }
}

enum StatusInput {
    Command(Request),
    Monitor(u32),
}

impl StatusInput {
    fn decode(kind: Kind, body: &[u8], capabilities: u32) -> Result<Self> {
        if kind == Kind::MetricsSubscription {
            ensure!(capabilities & NATIVE_METRICS != 0, "monitor not negotiated");
            return Ok(Self::Monitor(u32::from_be_bytes(body.try_into()?)));
        }
        Request::decode(kind, body, capabilities).map(Self::Command)
    }
}

// A partial QUIC frame must survive unrelated layout and source changes.
async fn read_requests(
    recv: &mut RecvStream,
    requests: mpsc::Sender<StatusInput>,
    capabilities: u32,
) -> Result<()> {
    let mut buffer = [0; MAX_PAYLOAD];
    loop {
        let (kind, body) = stream::receive(recv, &mut buffer).await?;
        requests
            .send(StatusInput::decode(kind, body, capabilities)?)
            .await?;
    }
}

async fn relay(
    listener: UnixListener,
    source: Source,
    first: View,
    send: &mut SendStream,
    mut input: mpsc::Receiver<StatusInput>,
    registration: &Registration,
    spc: bool,
) -> Result<()> {
    let mut source = Some(source);
    let mut epoch = 1u64;
    let mut revision = 1u64;
    let mut pending = HashSet::new();
    let mut metrics = erhu_metrics::status_summary();
    let mut metrics_poll = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    metrics_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    registration.set_workspace(Some(&first));
    send_view(send, epoch, revision, &first, metrics.as_deref(), spc).await?;
    let mut subscription = 0u32;
    let mut current = Some(first);
    loop {
        tokio::select! {
            _ = metrics_poll.tick() => {
                if subscription != 0 {
                    send_sample(send, subscription).await?;
                }
                let latest = erhu_metrics::status_summary();
                if latest != metrics {
                    metrics = latest;
                    if let Some(view) = &current {
                        revision += 1;
                        send_view(send, epoch, revision, view, metrics.as_deref(), spc).await?;
                    }
                }
            }
            next = listener.accept() => {
                let (socket, _) = next?;
                registration.set_workspace(None);
                for id in pending.drain() { result(send, id, "stale_session").await?; }
                epoch += 1;
                revision = 0;
                current = None;
                let mut next = Source::new(socket);
                if next.command(LocalCommand::Enable).await.is_ok() {
                    source = Some(next);
                } else {
                    source = None;
                    revision += 1;
                    send_parts(send, epoch, revision, "", None, None, None, None, false, &[]).await?;
                }
            }
            line = async {source.as_mut().unwrap().lines.next_line().await}, if source.is_some() => {
                let Ok(Some(line)) = line else {
                    source = None;
                    registration.set_workspace(None);
                    current = None;
                    for id in pending.drain() { result(send, id, "stale_session").await?; }
                    // Remove the previous overlay while Zellij is between sessions.
                    revision += 1;
                    send_parts(send, epoch, revision, "", None, None, None, None, false, &[]).await?;
                    continue;
                };
                match serde_json::from_str(&line)? {
                    LocalEvent::View(view) => {
                        registration.set_workspace(Some(&view));
                        revision += 1;
                        send_view(send, epoch, revision, &view, metrics.as_deref(), spc).await?;
                        current = Some(view);
                    }
                    LocalEvent::Result {id, status} if pending.remove(&id) => result(send, id, &status).await?,
                    LocalEvent::Result {..} => {}
                }
            }
            Some(message) = input.recv() => {
                let Request { target: req, action } = match message {
                    StatusInput::Monitor(id) => {
                        if id != 0 && id != subscription {
                            send_sample(send, id).await?;
                        }
                        subscription = id;
                        continue;
                    }
                    StatusInput::Command(request) => request,
                };
                if let Some(src) = source.as_mut().filter(|_| req.epoch == epoch && revision > 0) {
                    ensure!(pending.len() < 16 && pending.insert(req.request_id), "too many or duplicate pending status requests");
                    let command = match action {
                        Action::Spc(pane, path) => LocalCommand::Spc {id: req.request_id, tab: req.tab_id, pane, path},
                        Action::Tab(action) if current.as_ref().is_some_and(|v| v.can_move_tab) => LocalCommand::Tab {id:req.request_id,tab:req.tab_id,action},
                        Action::Tab(_) => {
                            pending.remove(&req.request_id);
                            result(send,req.request_id,"failed").await?;
                            continue;
                        }
                        Action::TaskInput(input) => LocalCommand::TaskInput { id:req.request_id,tab:req.tab_id,input },
                        Action::Select => LocalCommand::Select {id: req.request_id, tab: req.tab_id},
                    };
                    if src.command(command).await.is_err() {
                        pending.remove(&req.request_id);
                        result(send, req.request_id, "stale_session").await?;
                    }
                } else {
                    result(send, req.request_id, "stale_session").await?;
                }
            }
        }
    }
}

async fn send_sample(send: &mut SendStream, subscription: u32) -> Result<()> {
    let mut payload = subscription.to_be_bytes().to_vec();
    if let Some(detail) = erhu_metrics::status_detail(MAX_PAYLOAD - payload.len()) {
        payload.extend(detail);
    }
    // An ID without a sample explicitly clears stale readings.
    stream::send(send, Kind::MetricsSample, &payload).await
}

async fn result(send: &mut SendStream, id: u32, status: &str) -> Result<()> {
    let bytes = serde_json::to_vec(&json!({"requestId":id, "status":status}))?;
    stream::send(send, Kind::StatusResult, &bytes).await
}

async fn send_view(
    send: &mut SendStream,
    epoch: u64,
    revision: u64,
    view: &View,
    metrics: Option<&str>,
    spc: bool,
) -> Result<()> {
    send_parts(
        send,
        epoch,
        revision,
        &view.session,
        Some(view.active_tab_id),
        view.bar_row,
        metrics,
        view.spc_pane.filter(|_| spc),
        view.can_move_tab,
        &view.tabs,
    )
    .await
}

async fn send_parts(
    send: &mut SendStream,
    epoch: u64,
    revision: u64,
    session: &str,
    active: Option<u64>,
    row: Option<usize>,
    metrics: Option<&str>,
    spc_pane: Option<u32>,
    can_move_tab: bool,
    tabs: &[erhu_protocol::native_status::Tab],
) -> Result<()> {
    // Leave room for escaped titles, session metadata and two 4096-byte paths.
    const TABS_PER_PART: usize = 2;
    let parts = tabs.len().div_ceil(TABS_PER_PART).max(1);
    for part in 0..parts {
        let tabs: Vec<_> = tabs
            .iter()
            .skip(part * TABS_PER_PART)
            .take(TABS_PER_PART)
            .map(|t| {
                let mut tab = json!({
                    "id":t.id.to_string(), "title": t.title.chars().take(256).collect::<String>()
                });
                if let Some(process_name) = &t.process_name {
                    tab["processName"] = json!(process_name.chars().take(64).collect::<String>());
                }
                if let Some(cwd) = &t.cwd {
                    if serde_json::to_vec(cwd).is_ok_and(|path| path.len() <= 4098) {
                        tab["cwd"] = json!(cwd);
                    }
                }
                if let Some(activity) = &t.activity {
                    let mut entry = json!({
                        "state": activity.state,
                        "app": activity.app.as_ref().map(|app| app.chars().take(32).collect::<String>()),
                        "progress": activity.progress,
                    });
                    if let Some(kind) = &activity.kind {
                        entry["kind"] = json!(kind.chars().take(32).collect::<String>());
                    }
                    if let Some(message) = &activity.message {
                        let cleaned: String = message
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(160)
                            .collect();
                        if !cleaned.is_empty() {
                            entry["message"] = json!(cleaned);
                        }
                    }
                    tab["activity"] = entry;
                }
                tab
            })
            .collect();
        let mut snapshot = json!({
            "epoch":epoch.to_string(), "revision":revision.to_string(), "session":session.chars().take(256).collect::<String>(),
            "canMoveTab":can_move_tab, "activeTabId":active.map(|id| id.to_string()), "barRow":row, "metrics":metrics, "tabs":tabs, "part":part, "parts":parts
        });
        if part == 0
            && let Some(pane) = spc_pane
        {
            snapshot["spcPane"] = json!(pane);
            snapshot["spc"] = json!(
                erhu_protocol::spc::ITEMS
                    .iter()
                    .map(|(path, _)| *path)
                    .collect::<Vec<_>>()
            );
        }
        stream::send(send, Kind::StatusSnapshot, &serde_json::to_vec(&snapshot)?).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_input_requires_capability_and_one_guard() {
        use serde_json::Value;
        let header = [
            7u32.to_be_bytes().as_slice(),
            &8u64.to_be_bytes(),
            &9u64.to_be_bytes(),
        ]
        .concat();
        let decode = |v: &Value, mask| {
            let mut body = header.clone();
            body.extend(serde_json::to_vec(v).unwrap());
            Request::decode(Kind::TaskInput, &body, mask)
        };
        let caps = erhu_protocol::TASK_INPUT;
        let mut v = json!({"instance":"one","pane":10,"cwd":"/work","process":"codex",
                           "text":"follow up","bracketed":true});
        assert!(decode(&v, caps).is_err());
        v["generation"] = json!(10);
        assert!(decode(&v, 0).is_err());
        assert!(matches!(
            decode(&v, caps).unwrap().action,
            Action::TaskInput(_)
        ));
        v["ended"] = json!(99);
        assert!(decode(&v, caps).is_err());
        v["generation"] = Value::Null;
        assert!(decode(&v, caps).is_ok());
    }

    #[test]
    fn tab_actions_require_capability_and_exact_payload() {
        let mut body = [
            7u32.to_be_bytes().as_slice(),
            &8u64.to_be_bytes(),
            &9u64.to_be_bytes(),
            &10u64.to_be_bytes(),
            &[1],
        ]
        .concat();
        let caps = erhu_protocol::TAB_ACTIONS;
        assert!(Request::decode(Kind::MoveTab, &body, 0).is_err());
        for len in 0..body.len() {
            assert!(Request::decode(Kind::MoveTab, &body[..len], caps).is_err());
        }
        assert_eq!(
            Request::decode(Kind::MoveTab, &body, caps).unwrap().action,
            Action::Tab(TabAction::Move {
                anchor: 10,
                after: true
            })
        );
        body[28] = 2;
        assert!(Request::decode(Kind::MoveTab, &body, caps).is_err());
        assert!(Request::decode(Kind::CloseTab, &body, caps).is_err());
        assert!(Request::decode(Kind::CloseTab, &body[..20], caps).is_ok());
        assert!(Request::decode(Kind::RenameTab, &body, caps).is_err());
        body.truncate(20);
        body.extend("审阅".as_bytes());
        assert_eq!(
            Request::decode(Kind::RenameTab, &body, caps)
                .unwrap()
                .action,
            Action::Tab(TabAction::Rename("审阅".into()))
        );
    }

    #[test]
    fn monitor_requires_negotiation_and_an_exact_id() {
        let kind = Kind::MetricsSubscription;
        for id in [0u32, 1, u32::MAX] {
            let bytes = id.to_be_bytes();
            assert!(
                matches!(StatusInput::decode(kind, &bytes, NATIVE_METRICS), Ok(StatusInput::Monitor(value)) if value == id)
            );
            assert!(StatusInput::decode(kind, &bytes, NATIVE_SPC).is_err());
        }
        for len in [0, 1, 3, 5] {
            assert!(StatusInput::decode(kind, &vec![0; len], NATIVE_METRICS).is_err());
        }
    }

    #[test]
    fn spc_requires_negotiation_and_a_single_known_leaf() {
        let mut body = [
            7u32.to_be_bytes().as_slice(),
            &8u64.to_be_bytes(),
            &9u64.to_be_bytes(),
            &10u32.to_be_bytes(),
        ]
        .concat();
        body.extend_from_slice(b"wmh");
        let request = Request::decode(Kind::SpcAction, &body, NATIVE_SPC).unwrap();
        assert_eq!(
            request.target,
            SelectTab {
                request_id: 7,
                epoch: 8,
                tab_id: 9
            }
        );
        assert_eq!(request.action, Action::Spc(10, "wmh".into()));
        assert!(Request::decode(Kind::SpcAction, &body, 0).is_err());
        assert!(Request::decode(Kind::SelectTab, &body, NATIVE_SPC).is_err());
        for len in 0..body.len() {
            assert!(Request::decode(Kind::SpcAction, &body[..len], NATIVE_SPC).is_err());
        }
        body.push(b'c');
        assert!(Request::decode(Kind::SpcAction, &body, NATIVE_SPC).is_err());
    }
}

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::preview_origin::Origin;
use erhu_protocol::{Attach, ResumeId, SESSION_RESUME, TAKEN_OVER, validate_name};
use quinn::Connection;
use serde::{Deserialize, Serialize};
use tokio::io::{self, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::wire::{self, Request};
use crate::input_method::{Registry, SIGNAL};
use crate::workspace::Pane;

const RESUME_STATE_FILE: &str = "resume-state.json";
const RESUME_STATE_MAX_AGE_SECS: u64 = 24 * 60 * 60;

#[derive(Deserialize, Serialize)]
struct ResumeStateFile {
    saved_at: u64,
    entries: Vec<(String, String)>,
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn decode_resume_id(hex: &str) -> Option<ResumeId> {
    if hex.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (idx, chunk) in hex.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        id[idx] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(id)
}

#[derive(Clone, Default)]
pub struct Hub {
    clients: Arc<Mutex<Clients>>,
    admission: Arc<AsyncMutex<()>>,
}

#[derive(Default)]
struct Clients {
    next: u64,
    peers: BTreeMap<String, Peer>,
    // A dormant window only needs its opaque ID and last known session.
    dormant: VecDeque<(ResumeId, String)>,
    // Fallback linked workspaces for clients that omit `client` ID.
    linked_workspaces: VecDeque<Arc<Pane>>,
}

#[derive(Clone)]
struct Peer {
    status_socket: PathBuf,
    session: String,
    resume_id: Option<ResumeId>,
    connection: Connection,
    ended: watch::Receiver<()>,
    workspace: Option<Arc<Pane>>,
    linked_workspaces: VecDeque<Arc<Pane>>,
}

pub struct Registration {
    pub id: String,
    pub resume_id: Option<ResumeId>,
    hub: Hub,
    _ended: watch::Sender<()>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut clients = self.hub.clients.lock().unwrap();
        if let Some(peer) = clients.peers.remove(&self.id)
            && let Some(id) = peer.resume_id
        {
            clients.dormant.push_front((id, peer.session));
            clients.dormant.truncate(256);
        }
    }
}

impl Registration {
    pub(crate) fn set_workspace(&self, view: Option<&erhu_protocol::native_status::View>) {
        let mut clients = self.hub.clients.lock().unwrap();
        if let Some(peer) = clients.peers.get_mut(&self.id) {
            if let Some(view) = view.filter(|view| !view.session.is_empty()) {
                peer.session.clone_from(&view.session);
            }
            Pane::update(&mut peer.workspace, view);
        }
    }

    pub fn disable_resume(&self) {
        if let Some(peer) = self.hub.clients.lock().unwrap().peers.get_mut(&self.id) {
            peer.resume_id = None;
        }
    }

    pub async fn takeover(&self) -> Result<u16> {
        self.hub.takeover(&self.id).await
    }
}

impl Hub {
    /// Persist active and dormant resume tokens across graceful `erhu service` restarts
    /// so connected clients can seamlessly resume into preserved Zellij sessions.
    pub fn save_resume_state(&self, dir: &Path) -> Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let entries = {
            let clients = self.clients.lock().unwrap();
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for peer in clients.peers.values() {
                if let Some(id) = peer.resume_id
                    && !peer.session.is_empty()
                    && seen.insert(id)
                {
                    out.push((encode_hex(&id), peer.session.clone()));
                }
            }
            for (id, session) in &clients.dormant {
                if !session.is_empty() && seen.insert(*id) {
                    out.push((encode_hex(id), session.clone()));
                }
                if out.len() >= 256 {
                    break;
                }
            }
            out.truncate(256);
            out
        };
        let path = dir.join(RESUME_STATE_FILE);
        if entries.is_empty() {
            let _ = fs::remove_file(&path);
            return Ok(());
        }
        let body = serde_json::to_vec(&ResumeStateFile {
            saved_at: now,
            entries,
        })?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        tmp.write_all(&body)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&path)?;
        Ok(())
    }

    /// Restore resume tokens written by the previous `erhu service` instance.
    pub fn load_resume_state(&self, dir: &Path) -> Result<usize> {
        use std::os::unix::fs::MetadataExt;
        let path = dir.join(RESUME_STATE_FILE);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error.into()),
        };
        if !meta.is_file() || meta.uid() != nix::unistd::geteuid().as_raw() {
            let _ = fs::remove_file(&path);
            return Ok(0);
        }
        let bytes = fs::read(&path)?;
        let _ = fs::remove_file(&path);
        let state: ResumeStateFile = match serde_json::from_slice(&bytes) {
            Ok(state) => state,
            Err(_) => return Ok(0),
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now.saturating_sub(state.saved_at) > RESUME_STATE_MAX_AGE_SECS {
            return Ok(0);
        }
        let mut clients = self.clients.lock().unwrap();
        let mut loaded = 0usize;
        for (hex, session) in state.entries {
            if clients.dormant.len() >= 256 {
                break;
            }
            let Some(id) = decode_resume_id(&hex) else {
                continue;
            };
            if validate_name(&session).is_err() {
                continue;
            }
            if !clients.dormant.iter().any(|(existing, _)| *existing == id) {
                clients.dormant.push_back((id, session));
                loaded += 1;
            }
        }
        Ok(loaded)
    }

    pub(crate) fn remember_workspace(&self, client: Option<&str>, dir: PathBuf) {
        let mut clients = self.clients.lock().unwrap();
        let pane = Arc::new(Pane::new(dir.clone()));
        if let Some(id) = client {
            // A disconnect between resolving and registering must never turn
            // a per-client root into a shared registration.
            let Some(peer) = clients.peers.get_mut(id) else {
                return;
            };
            peer.linked_workspaces
                .retain(|existing| existing.cwd_path() != dir.as_path());
            peer.linked_workspaces.push_front(pane);
            peer.linked_workspaces.truncate(16);
            return;
        }
        clients
            .linked_workspaces
            .retain(|existing| existing.cwd_path() != dir.as_path());
        clients.linked_workspaces.push_front(pane);
        clients.linked_workspaces.truncate(16);
    }

    /// Returns `(primary_panes, linked_panes)`.
    /// `primary_panes` are active focused terminal directories; `linked_panes` are
    /// explicitly resolved paths (only matched by non-empty explicit `cwd` requests).
    pub(crate) fn workspace_sets(
        &self,
        client: Option<&str>,
    ) -> Result<(Vec<Arc<Pane>>, Vec<Arc<Pane>>)> {
        let clients = self.clients.lock().unwrap();
        let live = |peer: &&Peer| peer.connection.close_reason().is_none();
        if let Some(id) = client {
            let peer = clients
                .peers
                .get(id)
                .filter(live)
                .context("终端已断开，请重新连接")?;
            let primary = peer.workspace.iter().cloned().collect();
            let linked = peer.linked_workspaces.iter().cloned().collect();
            return Ok((primary, linked));
        }
        // ErhuX 0.1.19 identifies the foreground pane by its directory alone.
        let primary = clients
            .peers
            .values()
            .filter(live)
            .filter_map(|p| p.workspace.clone())
            .collect();
        let mut linked: Vec<Arc<Pane>> = clients.linked_workspaces.iter().cloned().collect();
        for peer in clients.peers.values().filter(live) {
            linked.extend(peer.linked_workspaces.iter().cloned());
        }
        Ok((primary, linked))
    }

    // The same gate covers ordinary attaches, guarded resumes and takeovers.
    // Never hold the synchronous peer lock across a status socket read.
    pub async fn register(
        &self,
        status_socket: PathBuf,
        request: &Attach<'_>,
        connection: Connection,
        mask: u32,
        resume: Option<ResumeId>,
    ) -> Result<Registration> {
        let _guard = self.admission.lock().await;
        let resume_id = if let Some(id) = resume {
            self.check_resume(id, request.session).await?;
            Some(id)
        } else if mask & SESSION_RESUME != 0 {
            let mut id = [0; 16];
            getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("{e}"))?;
            Some(id)
        } else {
            None
        };
        let mut clients = self.clients.lock().unwrap();
        let name = request.client;
        let id = if let Some(name) = name {
            ensure!(
                !clients.peers.contains_key(name),
                "client name {name} is already in use"
            );
            name.to_owned()
        } else {
            loop {
                clients.next += 1;
                let id = format!("client-{}", clients.next);
                if !clients.peers.contains_key(&id) {
                    break id;
                }
            }
        };
        let (ended_tx, ended) = watch::channel(());
        clients.peers.insert(
            id.clone(),
            Peer {
                status_socket,
                session: request.session.to_owned(),
                resume_id,
                connection,
                ended,
                workspace: None,
                linked_workspaces: VecDeque::new(),
            },
        );
        Ok(Registration {
            id,
            resume_id,
            hub: self.clone(),
            _ended: ended_tx,
        })
    }

    async fn check_resume(&self, id: ResumeId, session: &str) -> Result<()> {
        let mut lookups = JoinSet::new();
        {
            let clients = self.clients.lock().unwrap();
            for (name, peer) in &clients.peers {
                if peer.connection.close_reason().is_some() {
                    continue;
                }
                let name = name.clone();
                let socket = peer.status_socket.clone();
                lookups.spawn(async move { (name, crate::session_status::current(&socket).await) });
            }
        }
        let mut sessions = BTreeMap::new();
        while let Some(result) = lookups.join_next().await {
            let (name, current) = result?;
            if let Ok(current) = current
                && !current.is_empty()
            {
                sessions.insert(name, current);
            }
        }
        let mut clients = self.clients.lock().unwrap();
        let mut busy = false;
        let mut known = clients
            .dormant
            .iter()
            .any(|(key, name)| *key == id && name == session);
        for (name, peer) in &clients.peers {
            // A newly reserved attachment may not have its socket yet.
            let current = sessions.get(name).unwrap_or(&peer.session);
            if peer.resume_id == Some(id) {
                ensure!(current == session, "resume_expired");
                known = true;
            } else if current == session && peer.connection.close_reason().is_none() {
                busy = true;
            }
        }
        ensure!(known, "resume_expired");
        // A terminated window can leave a bridge alive until QUIC times out.
        // Retire that window even when another client blocks the new attach.
        for peer in clients
            .peers
            .values_mut()
            .filter(|p| p.resume_id == Some(id))
        {
            if !busy {
                // The replacement registration now owns the ID. Otherwise the
                // old registration returns it to the dormant list on drop.
                peer.resume_id = None;
            }
            peer.connection.close(TAKEN_OVER.into(), b"window resumed");
        }
        ensure!(!busy, "session_busy");
        clients.dormant.retain(|(key, _)| *key != id);
        Ok(())
    }

    async fn takeover(&self, id: &str) -> Result<u16> {
        let _takeover = self
            .admission
            .try_lock()
            .context("another attachment or takeover is in progress")?;
        let (requester, peers) = {
            let clients = self.clients.lock().unwrap();
            let requester = clients
                .peers
                .get(id)
                .context("client is no longer attached")?
                .clone();
            let peers: Vec<_> = clients
                .peers
                .iter()
                .filter(|(peer_id, peer)| {
                    *peer_id != id && peer.connection.close_reason().is_none()
                })
                .map(|(_, peer)| peer.clone())
                .collect();
            (requester, peers)
        };
        // Ready only confirms PTY creation. A cold Zellij attach can still be
        // initializing the session when a client immediately requests takeover.
        let session = timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(session) = crate::session_status::current(&requester.status_socket).await
                    && !session.is_empty()
                {
                    break session;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("terminal is still attaching")?;

        let mut lookups = JoinSet::new();
        for peer in peers {
            lookups.spawn(async move {
                let session = crate::session_status::current(&peer.status_socket).await?;
                Ok::<_, anyhow::Error>((session, peer))
            });
        }
        let mut victims = Vec::new();
        while let Some(result) = lookups.join_next().await {
            if let Ok(Ok((name, peer))) = result
                && name == session
            {
                victims.push(peer);
            }
        }
        ensure!(
            crate::session_status::current(&requester.status_socket).await? == session,
            "client switched sessions during takeover"
        );

        // Also invalidate sleeping clients that missed the QUIC close.
        {
            let mut clients = self.clients.lock().unwrap();
            clients.dormant.retain(|(_, name)| *name != session);
            for (peer_id, peer) in &mut clients.peers {
                if peer_id == id {
                    continue;
                }
                if (peer.session == session && peer.connection.close_reason().is_some())
                    || victims
                        .iter()
                        .any(|victim| victim.status_socket == peer.status_socket)
                {
                    peer.resume_id = None;
                }
            }
        }
        let count = u16::try_from(victims.len())?;
        for peer in &victims {
            peer.connection
                .close(TAKEN_OVER.into(), b"session taken over by another client");
        }
        timeout(Duration::from_secs(3), async {
            for mut peer in victims {
                // The registration is dropped only after the bridge has stopped its Zellij client.
                let _ = peer.ended.changed().await;
            }
        })
        .await
        .context("other clients are still disconnecting")?;
        Ok(count)
    }

    async fn target(&self, request: &Request) -> Result<Connection> {
        let origin = request.origin.as_ref().filter(|_| request.target.is_none());
        let mut lookups = JoinSet::new();
        {
            let clients = self.clients.lock().unwrap();
            for (
                id,
                Peer {
                    status_socket,
                    connection,
                    ..
                },
            ) in &clients.peers
            {
                if request.target.as_ref().is_some_and(|target| target != id)
                    || connection.close_reason().is_some()
                    || matches!(origin, Some(Origin::Bridge(name))
                        if status_socket.parent().and_then(|path| path.file_name()) != Some(name.as_ref()))
                {
                    continue;
                }
                let id = id.clone();
                let status_socket = status_socket.clone();
                let connection = connection.clone();
                lookups.spawn(async move {
                    let session = crate::session_status::current(&status_socket).await?;
                    Ok::<_, anyhow::Error>((id, session, connection))
                });
            }
        }
        let mut peers = BTreeMap::new();
        while let Some(result) = lookups.join_next().await {
            if let Ok(Ok((id, session, connection))) = result
                && session == request.session
            {
                peers.insert(id, connection);
            }
        }
        match peers.len() {
            1 if origin != Some(&Origin::Ambiguous) => {
                Ok(peers.into_values().next().expect("one peer"))
            }
            0 if request.target.is_some() => {
                let target = request.target.as_deref().expect("selected target");
                bail!("no client {target} attached to {}", request.session)
            }
            0 if matches!(origin, Some(Origin::Bridge(_))) => {
                bail!(
                    "command sender is no longer available in {}; use --to to choose a client",
                    request.session
                )
            }
            0 => bail!("no remote client attached to {}", request.session),
            _ => {
                let names: Vec<_> = peers.keys().map(String::as_str).collect();
                bail!("use --to to choose a client: {}", names.join(", "))
            }
        }
    }

    pub async fn relay(&self, mut socket: UnixStream, input_methods: &Registry) -> Result<()> {
        let mut buffer = [0; erhu_protocol::MAX_PAYLOAD];
        let result = timeout(Duration::from_secs(10), async {
            let (kind, bytes) = wire::read(&mut socket, &mut buffer).await?;
            if kind == SIGNAL {
                input_methods.update(erhu_protocol::InputMethod::decode(bytes)?)?;
                wire::write(&mut socket, wire::DONE, &[]).await?;
                return Ok(None);
            }
            ensure!(kind == wire::REQUEST, "unexpected local request {kind}");
            let request: Request = serde_json::from_slice(bytes)?;
            let (mut send, recv) = self.target(&request).await?.open_bi().await?;
            wire::send_json(&mut send, wire::OFFER, &request.offer).await?;
            Ok::<_, anyhow::Error>(Some((send, recv)))
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
        let (mut send, mut recv) = match result {
            Ok(Some(streams)) => streams,
            Ok(None) => return Ok(()),
            Err(error) => {
                wire::error(&mut socket, &error).await;
                return Ok(());
            }
        };

        let (mut reader, mut writer) = socket.into_split();
        {
            let from_shell = io::copy(&mut reader, &mut send);
            tokio::pin!(from_shell);
            tokio::select! {
                result = &mut from_shell => { result?; }
                result = io::copy(&mut recv, &mut writer) => {
                    result?;
                    writer.shutdown().await?;
                    from_shell.await?;
                }
            }
        }
        send.finish()?;
        let _ = recv.stop(0_u8.into());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_restores_resume_state_across_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let hub = Hub::default();
        let id_a = [0x11u8; 16];
        let id_b = [0x22u8; 16];
        {
            let mut clients = hub.clients.lock().unwrap();
            clients.dormant.push_back((id_a, "main".into()));
            clients.dormant.push_back((id_b, "work".into()));
        }
        hub.save_resume_state(dir.path())?;
        assert!(dir.path().join(RESUME_STATE_FILE).exists());

        let restored = Hub::default();
        let count = restored.load_resume_state(dir.path())?;
        assert_eq!(count, 2);
        assert!(!dir.path().join(RESUME_STATE_FILE).exists());
        let clients = restored.clients.lock().unwrap();
        assert_eq!(clients.dormant.len(), 2);
        assert!(clients.dormant.contains(&(id_a, "main".into())));
        assert!(clients.dormant.contains(&(id_b, "work".into())));
        Ok(())
    }
}

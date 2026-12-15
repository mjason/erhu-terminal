use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use erhu_protocol::TAKEN_OVER;
use erhu_protocol::preview_origin::Origin;
use quinn::Connection;
use tokio::io::{self, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::wire::{self, Request};
use crate::input_method::{Registry, SIGNAL};
use crate::workspace::Pane;

#[derive(Clone, Default)]
pub struct Hub {
    clients: Arc<Mutex<Clients>>,
    takeover: Arc<AsyncMutex<()>>,
}

#[derive(Default)]
struct Clients {
    next: u64,
    peers: BTreeMap<String, Peer>,
}

#[derive(Clone)]
struct Peer {
    status_socket: PathBuf,
    connection: Connection,
    ended: watch::Receiver<()>,
    workspace: Option<Arc<Pane>>,
}

pub struct Registration {
    pub id: String,
    hub: Hub,
    _ended: watch::Sender<()>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.hub.clients.lock().unwrap().peers.remove(&self.id);
    }
}

impl Registration {
    pub(crate) fn set_workspace(&self, view: Option<&erhu_protocol::native_status::View>) {
        let mut clients = self.hub.clients.lock().unwrap();
        if let Some(peer) = clients.peers.get_mut(&self.id) {
            Pane::update(&mut peer.workspace, view);
        }
    }

    pub async fn takeover(&self) -> Result<u16> {
        self.hub.takeover(&self.id).await
    }
}

impl Hub {
    pub(crate) fn workspaces(&self, client: Option<&str>) -> Result<Vec<Arc<Pane>>> {
        let clients = self.clients.lock().unwrap();
        let live = |peer: &&Peer| peer.connection.close_reason().is_none();
        if let Some(id) = client {
            let peer = clients
                .peers
                .get(id)
                .filter(live)
                .context("终端已断开，请重新连接")?;
            return Ok(peer.workspace.iter().cloned().collect());
        }
        // ErhuX 0.1.19 identifies the foreground pane by its directory alone.
        Ok(clients
            .peers
            .values()
            .filter(live)
            .filter_map(|p| p.workspace.clone())
            .collect())
    }

    pub fn register(
        &self,
        status_socket: PathBuf,
        name: Option<&str>,
        connection: Connection,
    ) -> Result<Registration> {
        let mut clients = self.clients.lock().unwrap();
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
                connection,
                ended,
                workspace: None,
            },
        );
        Ok(Registration {
            id,
            hub: self.clone(),
            _ended: ended_tx,
        })
    }

    async fn takeover(&self, id: &str) -> Result<u16> {
        let _takeover = self
            .takeover
            .try_lock()
            .context("another takeover is in progress")?;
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
        // loading plugins when a client immediately requests takeover.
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
        let origin = request.origin.as_ref().filter(|_| {
            request.target.is_none() && matches!(request.offer.action, wire::Action::Preview)
        });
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
                    "preview sender is no longer available in {}; use --to to choose a client",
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

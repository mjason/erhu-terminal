use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use quinn::Connection;
use tokio::io::{self, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::wire::{self, Request};
use crate::input_method::{Registry, SIGNAL};

#[derive(Clone, Default)]
pub struct Hub(Arc<Mutex<Clients>>);

#[derive(Default)]
struct Clients {
    next: u64,
    peers: BTreeMap<String, (PathBuf, Connection)>,
}

pub struct Registration {
    pub id: String,
    hub: Hub,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.hub.0.lock().unwrap().peers.remove(&self.id);
    }
}

impl Hub {
    pub fn register(
        &self,
        status_socket: PathBuf,
        name: Option<&str>,
        connection: Connection,
    ) -> Result<Registration> {
        let mut clients = self.0.lock().unwrap();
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
        clients
            .peers
            .insert(id.clone(), (status_socket, connection));
        Ok(Registration {
            id,
            hub: self.clone(),
        })
    }

    async fn target(&self, request: &Request) -> Result<Connection> {
        let mut lookups = JoinSet::new();
        {
            let clients = self.0.lock().unwrap();
            for (id, (status_socket, connection)) in &clients.peers {
                if request.target.as_ref().is_some_and(|target| target != id)
                    || connection.close_reason().is_some()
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
            1 => Ok(peers.into_values().next().expect("one peer")),
            0 if request.target.is_some() => {
                let target = request.target.as_deref().expect("selected target");
                bail!("no client {target} attached to {}", request.session)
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

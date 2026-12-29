use std::collections::BTreeMap;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use quinn::{Connection, RecvStream, SendStream};
use serde::Serialize;
use tokio::io::{self, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::files::wire;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DetectedPort {
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub in_workspace: bool,
    pub allowed: bool,
}

pub fn configured_ports() -> Vec<u16> {
    std::env::var("ERHU_PREVIEW_PORTS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|p| p.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .collect()
}

pub fn auto_ports_enabled() -> bool {
    std::env::var("ERHU_AUTO_PREVIEW_PORTS").ok().as_deref() != Some("0")
}

pub fn is_port_allowed(port: u16) -> Result<bool> {
    if port == 0 {
        return Ok(false);
    }
    if configured_ports().contains(&port) {
        return Ok(true);
    }
    if !auto_ports_enabled() {
        return Ok(false);
    }
    Ok(owned_listening_ports().contains_key(&port))
}

pub fn list_ports(project_root: Option<&Path>) -> Vec<DetectedPort> {
    let configured = configured_ports();
    let auto = auto_ports_enabled();
    let owned = owned_listening_ports();
    let mut ports: BTreeMap<u16, DetectedPort> = BTreeMap::new();

    for (port, info) in owned {
        let in_workspace = project_root
            .zip(info.cwd.as_deref())
            .is_some_and(|(root, cwd)| Path::new(cwd).starts_with(root));
        let allowed = auto || configured.contains(&port);
        ports.insert(
            port,
            DetectedPort {
                port,
                pid: info.pid,
                process: info.process,
                cwd: info.cwd,
                in_workspace,
                allowed,
            },
        );
    }

    for port in configured {
        ports.entry(port).or_insert(DetectedPort {
            port,
            pid: None,
            process: None,
            cwd: None,
            in_workspace: false,
            allowed: true,
        });
    }

    let mut out: Vec<_> = ports.into_values().collect();
    out.sort_by_key(|p| (!p.in_workspace, !p.allowed, p.port));
    out
}

pub async fn connect_loopback(port: u16) -> Result<TcpStream> {
    let ipv4 = timeout(
        Duration::from_secs(5),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await;
    match ipv4 {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            return Ok(stream);
        }
        Ok(Err(err)) => {
            if let Ok(Ok(stream)) =
                timeout(Duration::from_secs(3), TcpStream::connect(("::1", port))).await
            {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            return Err(err).with_context(|| format!("无法连接本机端口 {port}"));
        }
        Err(_) => anyhow::bail!("连接本机端口 {port} 超时"),
    }
}

pub async fn tunnel(port: u16, send: &mut SendStream, recv: &mut RecvStream) -> Result<()> {
    let allowed = tokio::task::spawn_blocking(move || is_port_allowed(port)).await??;
    ensure!(
        allowed,
        "端口 {port} 未放行（非当前用户监听端口且不在 ERHU_PREVIEW_PORTS 中）"
    );
    let tcp = connect_loopback(port).await?;
    wire::write(send, wire::ACCEPT, &[]).await?;
    // After ACCEPT the stream switches to raw TCP bytes; do not emit framed wire errors.
    if let Err(err) = pipe(tcp, send, recv).await {
        eprintln!("erhu port tunnel {port}: {err:#}");
        let _ = send.reset(0_u8.into());
        let _ = recv.stop(0_u8.into());
    }
    Ok(())
}

pub async fn tunnel_pool(
    port: u16,
    connection: &Connection,
    ctrl_send: &mut SendStream,
    ctrl_recv: &mut RecvStream,
) -> Result<()> {
    let allowed = tokio::task::spawn_blocking(move || is_port_allowed(port)).await??;
    ensure!(
        allowed,
        "端口 {port} 未放行（非当前用户监听端口且不在 ERHU_PREVIEW_PORTS 中）"
    );
    wire::write(ctrl_send, wire::ACCEPT, &[]).await?;

    let mut streams = JoinSet::new();
    let mut ctrl_buf = [0u8; 64];
    loop {
        tokio::select! {
            read = ctrl_recv.read(&mut ctrl_buf) => {
                match read {
                    Ok(None) | Ok(Some(0)) | Err(_) => break,
                    Ok(Some(_)) => {}
                }
            }
            _ = connection.closed() => break,
            Some(_) = streams.join_next(), if !streams.is_empty() => {}
            incoming = connection.accept_bi(), if streams.len() < 30 => {
                let Ok((mut send, mut recv)) = incoming else { break };
                streams.spawn(async move {
                    if let Ok(tcp) = connect_loopback(port).await {
                        let _ = pipe(tcp, &mut send, &mut recv).await;
                    } else {
                        let _ = send.reset(0_u8.into());
                        let _ = recv.stop(0_u8.into());
                    }
                });
            }
        }
    }
    streams.shutdown().await;
    Ok(())
}

async fn pipe(tcp: TcpStream, send: &mut SendStream, recv: &mut RecvStream) -> Result<()> {
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let to_remote = async {
        let res = io::copy(recv, &mut tcp_write).await;
        let _ = tcp_write.shutdown().await;
        res
    };
    let to_client = async {
        let res = io::copy(&mut tcp_read, send).await;
        let _ = send.finish();
        res
    };
    let (r1, r2) = tokio::join!(to_remote, to_client);
    if let Err(err) = r1
        && err.kind() != io::ErrorKind::BrokenPipe
        && err.kind() != io::ErrorKind::ConnectionReset
    {
        return Err(err.into());
    }
    if let Err(err) = r2
        && err.kind() != io::ErrorKind::BrokenPipe
        && err.kind() != io::ErrorKind::ConnectionReset
    {
        return Err(err.into());
    }
    Ok(())
}

#[derive(Default)]
struct OwnedPortInfo {
    pid: Option<u32>,
    process: Option<String>,
    cwd: Option<String>,
}

#[cfg(target_os = "linux")]
fn owned_listening_ports() -> BTreeMap<u16, OwnedPortInfo> {
    use std::collections::HashMap;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    let uid = nix::unistd::geteuid().as_raw();
    let mut inode_to_port: HashMap<u64, u16> = HashMap::new();
    let mut ports: BTreeMap<u16, OwnedPortInfo> = BTreeMap::new();

    for (path, ipv6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        for line in content.lines().skip(1) {
            if let Some((port, inode)) = parse_proc_net_listen(line, uid, ipv6) {
                ports.entry(port).or_default();
                if inode != 0 {
                    inode_to_port.insert(inode, port);
                }
            }
        }
    }

    if inode_to_port.is_empty() {
        return ports;
    }

    let Ok(proc_entries) = fs::read_dir("/proc") else {
        return ports;
    };
    for entry in proc_entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let proc_dir = entry.path();
        let Ok(meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        if meta.uid() != uid {
            continue;
        }
        let Ok(fds) = fs::read_dir(proc_dir.join("fd")) else {
            continue;
        };
        let mut matched_ports = Vec::new();
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else {
                continue;
            };
            let Some(text) = target.to_str() else {
                continue;
            };
            if let Some(rest) = text
                .strip_prefix("socket:[")
                .and_then(|s| s.strip_suffix(']'))
                && let Ok(inode) = rest.parse::<u64>()
                && let Some(&port) = inode_to_port.get(&inode)
            {
                matched_ports.push(port);
            }
        }
        if matched_ports.is_empty() {
            continue;
        }
        let process = fs::read_to_string(proc_dir.join("comm"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let cwd = fs::read_link(proc_dir.join("cwd"))
            .ok()
            .and_then(|p| p.canonicalize().ok().or(Some(p)))
            .and_then(|p: PathBuf| p.to_str().map(str::to_owned));
        for port in matched_ports {
            if let Some(info) = ports.get_mut(&port)
                && info.pid.is_none()
            {
                info.pid = Some(pid);
                info.process = process.clone();
                info.cwd = cwd.clone();
            }
        }
    }

    ports
}

#[cfg(not(target_os = "linux"))]
fn owned_listening_ports() -> BTreeMap<u16, OwnedPortInfo> {
    BTreeMap::new()
}

#[cfg(target_os = "linux")]
fn parse_proc_net_listen(line: &str, expected_uid: u32, ipv6: bool) -> Option<(u16, u64)> {
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 10 {
        return None;
    }
    // st == "0A" is TCP_LISTEN
    if cols[3] != "0A" {
        return None;
    }
    let uid: u32 = cols[7].parse().ok()?;
    if uid != expected_uid {
        return None;
    }
    let (ip_hex, port_hex) = cols[1].split_once(':')?;
    if !is_loopback_or_wildcard(ip_hex, ipv6) {
        return None;
    }
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    if port == 0 {
        return None;
    }
    let inode: u64 = cols[9].parse().ok()?;
    Some((port, inode))
}

#[cfg(target_os = "linux")]
fn is_loopback_or_wildcard(ip_hex: &str, ipv6: bool) -> bool {
    if !ipv6 {
        // /proc/net/tcp prints s_addr as %08X in native byte order; to_ne_bytes()
        // recovers the exact 4 network-order octets on both LE and BE hosts.
        let Ok(raw) = u32::from_str_radix(ip_hex, 16) else {
            return false;
        };
        let ip = std::net::Ipv4Addr::from(raw.to_ne_bytes());
        return ip.is_unspecified() || ip.is_loopback();
    }
    // IPv6: 4 x 32-bit words in host byte order
    if ip_hex.len() != 32 {
        return false;
    }
    if ip_hex.bytes().all(|b| b == b'0') {
        return true;
    }
    // ::1 in LE words: 00000000 00000000 00000000 01000000
    // ::1 in BE words: 00000000 00000000 00000000 00000001
    if ip_hex == "00000000000000000000000001000000" || ip_hex == "00000000000000000000000000000001"
    {
        return true;
    }
    // ::ffff:127.x.x.x
    if let Some(v4) = ip_hex
        .strip_prefix("0000000000000000FFFF0000")
        .or_else(|| ip_hex.strip_prefix("00000000000000000000FFFF"))
    {
        return is_loopback_or_wildcard(v4, false);
    }
    false
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_net_tcp_and_discovers_real_listener() -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        assert!(is_port_allowed(port)?);
        let listed = list_ports(None);
        let found = listed.iter().find(|p| p.port == port);
        assert!(
            found.is_some(),
            "expected listening port {port} in {listed:?}"
        );
        let entry = found.unwrap();
        assert!(entry.allowed);
        assert_eq!(entry.pid, Some(std::process::id()));
        drop(listener);
        Ok(())
    }

    #[test]
    fn parses_proc_net_lines_for_v4_and_v6() {
        let v4 = "   0: 0100007F:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 12345 1 0000 100 0 0 10 0";
        assert_eq!(
            parse_proc_net_listen(v4, 1000, false),
            Some((0x1435, 12345))
        );
        assert_eq!(parse_proc_net_listen(v4, 1001, false), None);

        let v6 = "   0: 00000000000000000000000001000000:0BB8 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 99999 1 0000";
        assert_eq!(parse_proc_net_listen(v6, 1000, true), Some((3000, 99999)));
    }
}

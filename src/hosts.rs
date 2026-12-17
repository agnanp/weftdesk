use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tracing::warn;

use crate::auth;

const WEFTDESK_PORT: u16 = 7443;
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HostEntry {
    pub name: String,
    pub dns: String,
    pub ip: String,
    pub os: String,
    pub online: bool,
    pub weftdesk: bool,
    pub is_self: bool,
    pub url: String,
}

#[derive(Deserialize)]
struct TailscaleStatus {
    #[serde(rename = "Self")]
    self_node: Option<PeerNode>,
    #[serde(rename = "Peer", default)]
    peers: HashMap<String, PeerNode>,
}

#[derive(Deserialize)]
struct PeerNode {
    #[serde(rename = "HostName", default)]
    host_name: String,
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<String>,
    #[serde(rename = "OS", default)]
    os: String,
    #[serde(rename = "Online", default)]
    online: bool,
}

pub async fn discover() -> Result<Vec<HostEntry>> {
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new("tailscale")
            .args(["status", "--json"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("`tailscale status --json` timed out")?
    .context("failed to execute `tailscale status --json`")?;
    if !out.status.success() {
        bail!(
            "`tailscale status --json` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let mut hosts = parse_tailscale_status(&out.stdout)?;
    probe_weftdesk_peers(&mut hosts).await;
    let known_path = auth::config_path("known_hosts.json");
    let mut known = match known_path.clone() {
        Some(path) => tokio::task::spawn_blocking(move || load_known_hosts(&path))
            .await
            .unwrap_or_default(),
        None => HashSet::new(),
    };
    let changed = apply_known_hosts(&mut hosts, &mut known);
    if changed && let Some(path) = known_path {
        let to_save = known;
        if let Ok(Err(e)) =
            tokio::task::spawn_blocking(move || save_known_hosts(&path, &to_save)).await
        {
            warn!("failed to save known hosts: {e:#}");
        }
    }
    sort_hosts(&mut hosts);
    Ok(hosts)
}

fn host_key(host: &HostEntry) -> &str {
    if host.dns.is_empty() {
        &host.name
    } else {
        &host.dns
    }
}

/// Records online `Weftdesk` hosts in `known`, marks offline remembered hosts as
/// `Weftdesk`, and drops all other Tailnet devices. Returns `true` if `known` grew.
fn apply_known_hosts(hosts: &mut Vec<HostEntry>, known: &mut HashSet<String>) -> bool {
    let mut changed = false;
    for host in hosts.iter_mut() {
        let key = host_key(host);
        if key.is_empty() {
            continue;
        }
        if host.weftdesk {
            if known.insert(key.to_string()) {
                changed = true;
            }
        } else if !host.online && known.contains(key) {
            host.weftdesk = true;
        }
    }
    hosts.retain(|h| h.weftdesk);
    changed
}

fn load_known_hosts(path: &Path) -> HashSet<String> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_known_hosts(path: &Path, known: &HashSet<String>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(known)?;
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn parse_tailscale_status(json: &[u8]) -> Result<Vec<HostEntry>> {
    let status: TailscaleStatus =
        serde_json::from_slice(json).context("invalid JSON from `tailscale status --json`")?;

    let mut hosts =
        Vec::with_capacity(status.peers.len() + usize::from(status.self_node.is_some()));

    if let Some(node) = status.self_node {
        hosts.push(node_to_entry(node, true));
    }
    for node in status.peers.into_values() {
        hosts.push(node_to_entry(node, false));
    }

    Ok(hosts)
}

fn node_to_entry(node: PeerNode, is_self: bool) -> HostEntry {
    let dns = node.dns_name.trim_end_matches('.').to_string();
    let ip = node
        .tailscale_ips
        .iter()
        .find(|s| s.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv4()))
        .or_else(|| node.tailscale_ips.first())
        .cloned()
        .unwrap_or_default();
    let host_for_url = if dns.is_empty() { &ip } else { &dns };
    let url = if host_for_url.is_empty() {
        String::new()
    } else {
        format!("https://{host_for_url}:{WEFTDESK_PORT}")
    };

    HostEntry {
        name: node.host_name,
        dns,
        ip,
        os: node.os,
        online: is_self || node.online,
        weftdesk: is_self,
        is_self,
        url,
    }
}

async fn probe_weftdesk_peers(hosts: &mut [HostEntry]) {
    let mut set = JoinSet::new();
    for (idx, host) in hosts.iter().enumerate() {
        if host.is_self || !host.online {
            continue;
        }
        let Ok(ip) = host.ip.parse::<IpAddr>() else {
            continue;
        };
        let addr = SocketAddr::new(ip, WEFTDESK_PORT);
        set.spawn(async move {
            let reachable = tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(addr))
                .await
                .is_ok_and(|res| res.is_ok());
            (idx, reachable)
        });
    }

    while let Some(res) = set.join_next().await {
        if let Ok((idx, reachable)) = res {
            hosts[idx].weftdesk = reachable;
        }
    }
}

fn sort_hosts(hosts: &mut [HostEntry]) {
    hosts.sort_by(|a, b| {
        b.weftdesk
            .cmp(&a.weftdesk)
            .then_with(|| b.is_self.cmp(&a.is_self))
            .then_with(|| b.online.cmp(&a.online))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_sorts_tailscale_status() {
        let sample = br#"{
            "Self": {
                "HostName": "workstation",
                "DNSName": "workstation.tailnet.ts.net.",
                "TailscaleIPs": ["100.64.0.1", "fd7a::1"],
                "OS": "linux",
                "Online": true
            },
            "Peer": {
                "k1": {
                    "HostName": "pi-lab",
                    "DNSName": "pi-lab.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.2"],
                    "OS": "linux",
                    "Online": true
                },
                "k2": {
                    "HostName": "alpha-box",
                    "DNSName": "alpha-box.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.3"],
                    "OS": "linux",
                    "Online": false
                }
            }
        }"#;

        let mut hosts = parse_tailscale_status(sample).unwrap();
        hosts
            .iter_mut()
            .find(|h| h.name == "pi-lab")
            .unwrap()
            .weftdesk = true;
        sort_hosts(&mut hosts);

        assert_eq!(hosts.len(), 3);
        assert_eq!(hosts[0].name, "workstation");
        assert!(hosts[0].is_self && hosts[0].weftdesk);
        assert_eq!(hosts[0].dns, "workstation.tailnet.ts.net");
        assert_eq!(hosts[0].url, "https://workstation.tailnet.ts.net:7443");

        assert_eq!(hosts[1].name, "pi-lab");
        assert!(hosts[1].weftdesk && !hosts[1].is_self);

        assert_eq!(hosts[2].name, "alpha-box");
        assert!(!hosts[2].online && !hosts[2].weftdesk);
    }

    #[test]
    fn keeps_only_weftdesk_and_remembered_offline_hosts() {
        let sample = br#"{
            "Self": {
                "HostName": "workstation",
                "DNSName": "workstation.tailnet.ts.net.",
                "TailscaleIPs": ["100.64.0.1"],
                "OS": "linux",
                "Online": true
            },
            "Peer": {
                "k1": {
                    "HostName": "phone",
                    "DNSName": "phone.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.2"],
                    "OS": "android",
                    "Online": true
                },
                "k2": {
                    "HostName": "pi-offline",
                    "DNSName": "pi-offline.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.3"],
                    "OS": "linux",
                    "Online": false
                },
                "k3": {
                    "HostName": "old-laptop",
                    "DNSName": "old-laptop.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.4"],
                    "OS": "windows",
                    "Online": false
                }
            }
        }"#;

        let mut hosts = parse_tailscale_status(sample).unwrap();
        let mut known = HashSet::from(["pi-offline.tailnet.ts.net".to_string()]);
        assert!(apply_known_hosts(&mut hosts, &mut known));
        sort_hosts(&mut hosts);

        let names: Vec<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, vec!["workstation", "pi-offline"]);
        assert!(hosts[1].weftdesk && !hosts[1].online);
        assert!(known.contains("workstation.tailnet.ts.net"));
    }
}

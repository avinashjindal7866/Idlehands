//! Find teams on the local network (Bonjour / mDNS), so joining is "pick your
//! team, type the code" instead of typing an IP address.

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::Serialize;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

pub const SERVICE: &str = "_idlehands._tcp.local.";

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FoundTeam {
    pub id: String,
    pub name: String,
    pub host: String,
    pub url: String,
}

/// Advertises this machine's coordinator until dropped.
pub struct Advert {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Drop for Advert {
    /// Say goodbye on the network so teammates' Join screens drop the team now,
    /// not when the record expires an hour later.
    fn drop(&mut self) {
        if let Ok(rx) = self.daemon.unregister(&self.fullname) {
            let _ = rx.recv_timeout(Duration::from_millis(1500));
        }
        let _ = self.daemon.shutdown();
    }
}

/// The address other machines on the network use to reach this one.
pub fn lan_ip() -> Option<Ipv4Addr> {
    // Connecting a UDP socket sends nothing; it only picks the outgoing interface.
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// mDNS instance names allow most characters but not dots.
fn instance_name(team_name: &str, host: &str) -> String {
    let clean = |s: &str| s.chars().map(|c| if c == '.' || c.is_control() { ' ' } else { c }).collect::<String>().trim().to_string();
    let mut n = format!("{} ({})", clean(team_name), clean(host));
    n.truncate(60);
    n
}

pub fn advertise(team_id: &str, team_name: &str, host: &str, port: u16) -> anyhow::Result<Advert> {
    let daemon = ServiceDaemon::new()?;
    let host_name = format!("{}.local.", host.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-"));
    let props = [("team_id", team_id), ("team", team_name), ("host", host), ("v", "1")];
    let info = ServiceInfo::new(SERVICE, &instance_name(team_name, host), &host_name, "", port, &props[..])?.enable_addr_auto();
    let fullname = info.get_fullname().to_string();
    daemon.register(info)?;
    Ok(Advert { daemon, fullname })
}

/// Pick the address a teammate should use: a private IPv4 first, then any IPv4.
pub fn best_url(addrs: &[Ipv4Addr], port: u16) -> Option<String> {
    let mut v: Vec<&Ipv4Addr> = addrs.iter().filter(|a| !a.is_loopback() && !a.is_link_local() && !a.is_unspecified()).collect();
    v.sort_by_key(|a| (!a.is_private(), a.octets()));
    v.first().map(|a| format!("http://{a}:{port}"))
}

/// The team's new address if it shows up on the network somewhere other than `current`.
pub fn moved_to(found: &[FoundTeam], team_id: &str, current: &str) -> Option<String> {
    let t = found.iter().find(|t| t.id == team_id)?;
    (t.url.trim_end_matches('/') != current.trim_end_matches('/')).then(|| t.url.clone())
}

/// This machine's short name.
pub fn hostname() -> String {
    if let Ok(n) = std::env::var("COMPUTERNAME") {
        if cfg!(windows) && !n.is_empty() {
            return n.to_lowercase();
        }
    }
    std::process::Command::new("hostname")
        .args(if cfg!(windows) { &[][..] } else { &["-s"][..] })
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "machine".into())
}

/// Listen for teams for `wait`, returning each team once.
pub fn browse(wait: Duration) -> anyhow::Result<Vec<FoundTeam>> {
    let daemon = ServiceDaemon::new()?;
    let rx = daemon.browse(SERVICE)?;
    let deadline = Instant::now() + wait;
    let mut found: BTreeMap<String, FoundTeam> = BTreeMap::new();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                let addrs: Vec<Ipv4Addr> = info.get_addresses_v4().into_iter().copied().collect();
                let (Some(id), Some(url)) = (info.get_property_val_str("team_id"), best_url(&addrs, info.get_port())) else { continue };
                found.insert(
                    id.to_string(),
                    FoundTeam {
                        id: id.to_string(),
                        name: info.get_property_val_str("team").unwrap_or("Team").to_string(),
                        host: info.get_property_val_str("host").unwrap_or("").to_string(),
                        url,
                    },
                );
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.stop_browse(SERVICE);
    let _ = daemon.shutdown();
    Ok(found.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_private_lan_addresses() {
        let a = [Ipv4Addr::new(100, 101, 1, 2), Ipv4Addr::new(192, 168, 0, 113), Ipv4Addr::new(127, 0, 0, 1)];
        assert_eq!(best_url(&a, 8787).unwrap(), "http://192.168.0.113:8787");
        assert_eq!(best_url(&[Ipv4Addr::new(100, 101, 1, 2)], 9000).unwrap(), "http://100.101.1.2:9000", "Tailscale address still works");
        assert!(best_url(&[Ipv4Addr::new(169, 254, 1, 1), Ipv4Addr::LOCALHOST], 1).is_none());
    }

    #[test]
    fn follows_a_team_only_when_its_address_changed() {
        let t = |id: &str, url: &str| FoundTeam { id: id.into(), name: "n".into(), host: "h".into(), url: url.into() };
        let found = [t("team-a", "http://192.168.0.20:8787"), t("team-b", "http://192.168.0.9:8787")];
        assert_eq!(moved_to(&found, "team-a", "http://192.168.0.113:8787").as_deref(), Some("http://192.168.0.20:8787"));
        assert_eq!(moved_to(&found, "team-a", "http://192.168.0.20:8787/"), None, "same place: nothing to do");
        assert_eq!(moved_to(&found, "team-z", "http://x"), None, "never jump to a different team");
    }

    #[test]
    fn instance_names_have_no_dots() {
        let n = instance_name("Payments v2.0 squad", "avinash.local");
        assert!(!n.contains('.'));
        assert!(n.starts_with("Payments v2 0 squad"));
    }

    /// Real multicast on this machine's network: run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs a network interface with multicast"]
    fn advertised_team_is_found_on_this_machine() {
        let _ad = advertise("team-test123", "Test squad", "test-host", 18787).unwrap();
        let found = browse(Duration::from_secs(4)).unwrap();
        let t = found.iter().find(|t| t.id == "team-test123").expect("team found on the network");
        assert_eq!(t.name, "Test squad");
        assert!(t.url.ends_with(":18787"));
    }

    #[test]
    #[ignore = "needs a network interface with multicast"]
    fn stopped_team_disappears_from_the_network() {
        let ad = advertise("team-bye123", "Bye squad", "bye-host", 18788).unwrap();
        assert!(browse(Duration::from_secs(3)).unwrap().iter().any(|t| t.id == "team-bye123"));
        drop(ad);
        std::thread::sleep(Duration::from_secs(1));
        let after = browse(Duration::from_secs(3)).unwrap();
        assert!(!after.iter().any(|t| t.id == "team-bye123"), "still advertised after goodbye: {after:?}");
    }
}

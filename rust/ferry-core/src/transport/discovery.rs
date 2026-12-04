//! Finding the new PC on the local network. The new PC answers "is anyone waiting?" broadcasts from old PCs, so
//! the old PC needs no inbound firewall opening. Same datagrams as Ferry 1.0.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::infrastructure::{log, system_info};
use crate::json;

pub const DISCOVERY_PORT: u16 = 47420;
pub const TRANSFER_PORT: u16 = 47421;
const QUERY: &[u8] = b"FERRY?v1";
const POLL: Duration = Duration::from_millis(250);
/// A PC that hasn't answered for this long is dropped from the list.
const STALE_AFTER: Duration = Duration::from_secs(10);
const BROADCAST_EVERY: Duration = Duration::from_secs(2);

/// What a waiting new PC says about itself.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct PeerAnnouncement {
    pub app: String,
    pub version: i32,
    pub name: String,
    pub port: u16,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub name: String,
    pub address: String,
    pub port: u16,
    pub os: String,
    pub user: Option<String>,
    pub last_seen: Instant,
}

impl DiscoveredPeer {
    /// "NEWPC — Joe (192.168.1.20)", or without the user when the new PC didn't say.
    pub fn display(&self) -> String {
        match self.user.as_deref().filter(|u| !u.is_empty()) {
            Some(user) => format!("{} — {user} ({})", self.name, self.address),
            None => format!("{} ({})", self.name, self.address),
        }
    }
}

/// Runs on the new PC while it waits: answers discovery broadcasts with where to connect.
pub struct DiscoveryResponder {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DiscoveryResponder {
    pub fn start(transfer_port: u16, user: Option<&str>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let socket = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)) {
            Ok(socket) => socket,
            Err(e) => {
                log::warn(format!(
                    "Network discovery is unavailable ({}); the old PC can still connect by name or address.",
                    crate::error::io_message(&e)
                ));
                return Self { stop, thread: None };
            }
        };
        let _ = socket.set_read_timeout(Some(POLL));
        let machine = system_info::collect();
        let announcement = json::to_bytes(&PeerAnnouncement {
            app: "ferry".into(),
            version: 1,
            name: machine.computer_name.clone(),
            port: transfer_port,
            os: machine.os_summary(),
            user: user.map(str::to_string),
        });
        let stopping = stop.clone();
        let thread = std::thread::Builder::new()
            .name("ferry-discovery".into())
            .spawn(move || {
                let mut buffer = [0u8; 64];
                while !stopping.load(Ordering::Relaxed) {
                    match socket.recv_from(&mut buffer) {
                        Ok((n, from)) if &buffer[..n] == QUERY => {
                            let _ = socket.send_to(&announcement, from);
                        }
                        Ok(_) => {}
                        Err(_) => {}
                    }
                }
            })
            .ok();
        Self { stop, thread }
    }
}

impl Drop for DiscoveryResponder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

type PeersChanged = Box<dyn Fn(Vec<DiscoveredPeer>) + Send + Sync>;

struct ClientShared {
    socket: UdpSocket,
    stop: AtomicBool,
    peers: Mutex<HashMap<String, DiscoveredPeer>>,
    on_change: Mutex<Option<PeersChanged>>,
}

impl ClientShared {
    fn current(&self) -> Vec<DiscoveredPeer> {
        let peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<DiscoveredPeer> =
            peers.values().filter(|p| p.last_seen.elapsed() < STALE_AFTER).cloned().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    fn changed(&self) {
        let list = self.current();
        if let Some(callback) = self.on_change.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            callback(list);
        }
    }

    fn listen(&self) {
        let mut buffer = [0u8; 4096];
        while !self.stop.load(Ordering::Relaxed) {
            let Ok((n, from)) = self.socket.recv_from(&mut buffer) else { continue };
            let Ok(announcement) = json::from_bytes::<PeerAnnouncement>(&buffer[..n]) else { continue };
            if announcement.app != "ferry" {
                continue;
            }
            let address = from.ip().to_string();
            let peer = DiscoveredPeer {
                name: announcement.name,
                address: address.clone(),
                port: announcement.port,
                os: announcement.os,
                user: announcement.user,
                last_seen: Instant::now(),
            };
            let is_new = self.peers.lock().unwrap_or_else(|e| e.into_inner()).insert(address, peer).is_none();
            if is_new {
                self.changed();
            }
        }
    }

    fn broadcast(&self) {
        while !self.stop.load(Ordering::Relaxed) {
            for address in broadcast_addresses() {
                // An interface without a route fails; the others still go out.
                let _ = self.socket.send_to(QUERY, SocketAddr::new(IpAddr::V4(address), DISCOVERY_PORT));
            }
            // Drop PCs that stopped answering.
            let removed = {
                let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
                let before = peers.len();
                peers.retain(|_, p| p.last_seen.elapsed() <= STALE_AFTER);
                before != peers.len()
            };
            if removed {
                self.changed();
            }
            let started = Instant::now();
            while started.elapsed() < BROADCAST_EVERY && !self.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Runs on the old PC: broadcasts every couple of seconds and collects the new PCs that answer.
pub struct DiscoveryClient {
    shared: Arc<ClientShared>,
    threads: Vec<JoinHandle<()>>,
}

impl DiscoveryClient {
    pub fn start() -> Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_broadcast(true)?;
        socket.set_read_timeout(Some(POLL))?;
        let shared = Arc::new(ClientShared {
            socket,
            stop: AtomicBool::new(false),
            peers: Mutex::new(HashMap::new()),
            on_change: Mutex::new(None),
        });
        let mut threads = Vec::new();
        for (name, run) in [
            ("ferry-discovery-listen", ClientShared::listen as fn(&ClientShared)),
            ("ferry-discovery-broadcast", ClientShared::broadcast),
        ] {
            let shared = shared.clone();
            threads.push(std::thread::Builder::new().name(name.into()).spawn(move || run(&shared))?);
        }
        Ok(Self { shared, threads })
    }

    /// The new PCs that answered in the last ten seconds, by name.
    pub fn peers(&self) -> Vec<DiscoveredPeer> {
        self.shared.current()
    }

    /// Called (on a background thread) whenever the list of waiting PCs changes.
    pub fn on_peers_changed(&self, callback: impl Fn(Vec<DiscoveredPeer>) + Send + Sync + 'static) {
        *self.shared.on_change.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(callback));
    }
}

impl Drop for DiscoveryClient {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// One IPv4 address of this PC with its subnet prefix length.
struct InterfaceAddress {
    address: Ipv4Addr,
    prefix: u8,
}

/// The IPv4 addresses of network adapters that are up, loopback excluded.
fn interface_addresses() -> Vec<InterfaceAddress> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buffer: Vec<u64> = Vec::new();
    for _ in 0..4 {
        // u64 elements keep the buffer aligned for the structures written into it.
        buffer = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the buffer is `size` bytes long and suitably aligned; Windows writes the adapter list into it.
        let result = unsafe {
            GetAdaptersAddresses(
                AF_INET.0 as u32,
                flags,
                None,
                Some(buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            )
        };
        match result {
            0 => break,
            ERROR_BUFFER_OVERFLOW => continue,
            _ => return Vec::new(),
        }
    }
    let mut found = Vec::new();
    // SAFETY: walks the linked lists Windows wrote into `buffer`, which stays alive for the whole walk.
    unsafe {
        let mut adapter = buffer.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !adapter.is_null() {
            let a = &*adapter;
            if a.OperStatus == IfOperStatusUp && a.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
                let mut unicast = a.FirstUnicastAddress;
                while !unicast.is_null() {
                    let u = &*unicast;
                    let sockaddr = u.Address.lpSockaddr;
                    if !sockaddr.is_null() && (*sockaddr).sa_family == AF_INET {
                        let ipv4 = &*(sockaddr as *const SOCKADDR_IN);
                        let octets = ipv4.sin_addr.S_un.S_un_b;
                        found.push(InterfaceAddress {
                            address: Ipv4Addr::new(octets.s_b1, octets.s_b2, octets.s_b3, octets.s_b4),
                            prefix: u.OnLinkPrefixLength,
                        });
                    }
                    unicast = u.Next;
                }
            }
            adapter = a.Next;
        }
    }
    found
}

/// This PC's IPv4 addresses, to show next to the pairing code for typing in by hand. Link-local (169.254.x.x)
/// addresses are left out.
pub fn local_ipv4_addresses() -> Vec<String> {
    let mut list: Vec<String> = Vec::new();
    for entry in interface_addresses() {
        let text = entry.address.to_string();
        if !entry.address.is_link_local() && !list.contains(&text) {
            list.push(text);
        }
    }
    list
}

/// The limited broadcast address plus each IPv4 interface's subnet broadcast address.
pub fn broadcast_addresses() -> Vec<Ipv4Addr> {
    let mut addresses = vec![Ipv4Addr::BROADCAST];
    for entry in interface_addresses() {
        let address = subnet_broadcast(entry.address, entry.prefix);
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    addresses
}

fn subnet_broadcast(address: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix.min(32))) };
    Ipv4Addr::from(u32::from(address) | !mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_broadcast_addresses_fill_the_host_bits() {
        assert_eq!(subnet_broadcast(Ipv4Addr::new(192, 168, 1, 20), 24), Ipv4Addr::new(192, 168, 1, 255));
        assert_eq!(subnet_broadcast(Ipv4Addr::new(10, 1, 2, 3), 8), Ipv4Addr::new(10, 255, 255, 255));
        assert_eq!(subnet_broadcast(Ipv4Addr::new(10, 1, 2, 3), 32), Ipv4Addr::new(10, 1, 2, 3));
        assert!(broadcast_addresses().contains(&Ipv4Addr::BROADCAST));
    }

    #[test]
    fn announcements_match_ferry_1_0() {
        // What goes on the wire (compact, like .NET's default).
        let bytes = json::to_bytes(&PeerAnnouncement {
            app: "ferry".into(),
            version: 1,
            name: "NEWPC".into(),
            port: 47421,
            os: "Windows 11 Pro".into(),
            user: None,
        });
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            r#"{"app":"ferry","version":1,"name":"NEWPC","port":47421,"os":"Windows 11 Pro"}"#
        );
        let peer = DiscoveredPeer {
            name: "NEWPC".into(),
            address: "192.168.1.20".into(),
            port: 47421,
            os: String::new(),
            user: Some("Joe".into()),
            last_seen: Instant::now(),
        };
        assert_eq!(peer.display(), "NEWPC — Joe (192.168.1.20)");
    }
}

//! LAN IPv4 enumeration and UDP discovery responder (`PUNI_DISCOVER_V1` -> `PUNI_HERE_V1`).

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, UdpSocket as StdUdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use serde::Deserialize;
use serde_json::json;
use tokio::net::UdpSocket;

pub const DISCOVER_MAGIC: &str = "PUNI_DISCOVER_V1";
pub const HERE_MAGIC: &str = "PUNI_HERE_V1";

fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() && !(o[0] == 169 && o[1] == 254)
}

fn primary_outbound_ipv4() -> Option<Ipv4Addr> {
    let sock = StdUdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if is_usable_lan_ipv4(ip) => Some(ip),
        _ => None,
    }
}

#[cfg(windows)]
fn adapter_ipv4s() -> Vec<Ipv4Addr> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    // IfOperStatusUp == 1 in RFC 2863 / Win32 IF_OPER_STATUS.
    const OPER_STATUS_UP: i32 = 1;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut buf_len: u32 = 15 * 1024;
    let mut buf: Vec<u8> = vec![0; buf_len as usize];

    let mut ret = unsafe {
        GetAdaptersAddresses(AF_INET as u32, flags, std::ptr::null(), buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH, &mut buf_len)
    };
    if ret == ERROR_BUFFER_OVERFLOW {
        buf.resize(buf_len as usize, 0);
        ret = unsafe {
            GetAdaptersAddresses(AF_INET as u32, flags, std::ptr::null(), buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH, &mut buf_len)
        };
    }
    if ret != NO_ERROR {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut curr = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !curr.is_null() {
        let adapter = unsafe { &*curr };
        if adapter.OperStatus == OPER_STATUS_UP {
            let mut ua = adapter.FirstUnicastAddress;
            while !ua.is_null() {
                let addr = unsafe { &*ua };
                let lp = addr.Address.lpSockaddr;
                if !lp.is_null() {
                    let family = unsafe { (*lp).sa_family };
                    if family == AF_INET {
                        let sin = lp as *const SOCKADDR_IN;
                        let octets: [u8; 4] = unsafe { std::ptr::read_unaligned(&(*sin).sin_addr as *const _ as *const [u8; 4]) };
                        let ip = Ipv4Addr::from(octets);
                        if is_usable_lan_ipv4(ip) {
                            out.push(ip);
                        }
                    }
                }
                ua = addr.Next;
            }
        }
        curr = adapter.Next;
    }
    out
}

#[cfg(not(windows))]
fn adapter_ipv4s() -> Vec<Ipv4Addr> {
    Vec::new()
}

/// Returns active non-loopback, non-link-local LAN IPv4 addresses with the
/// primary outbound interface first.
pub fn lan_ipv4s() -> Vec<String> {
    let mut out: Vec<Ipv4Addr> = Vec::new();
    if let Some(primary) = primary_outbound_ipv4() {
        out.push(primary);
    }
    for ip in adapter_ipv4s() {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    out.into_iter().map(|ip| ip.to_string()).collect()
}

#[derive(Deserialize)]
struct DiscoverProbe {
    magic: String,
    #[serde(default)]
    sid: String,
}

pub async fn serve_discovery(
    socket: UdpSocket,
    tcp_port: u16,
    server_id: String,
    server_name: Arc<RwLock<String>>,
    fingerprint: String,
    discoverable: Arc<AtomicBool>,
    shutdown: impl Future<Output = ()>,
) {
    let _ = socket.set_broadcast(true);
    let mut buf = [0u8; 2048];
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            res = socket.recv_from(&mut buf) => {
                let Ok((n, src)) = res else { continue };
                if !discoverable.load(Ordering::Relaxed) {
                    continue;
                }
                let Ok(probe) = serde_json::from_slice::<DiscoverProbe>(&buf[..n]) else {
                    continue;
                };
                if probe.magic != DISCOVER_MAGIC {
                    continue;
                }
                if !probe.sid.is_empty() && probe.sid != server_id {
                    continue;
                }
                let name = server_name.read().map(|g| g.clone()).unwrap_or_default();
                let reply = json!({
                    "magic": HERE_MAGIC,
                    "sid": server_id,
                    "name": name,
                    "port": tcp_port,
                    "fp": fingerprint,
                    "ips": super::addresses(),
                });
                let bytes = reply.to_string().into_bytes();
                let _ = socket.send_to(&bytes, src).await;
            }
            _ = &mut shutdown => return,
        }
    }
}

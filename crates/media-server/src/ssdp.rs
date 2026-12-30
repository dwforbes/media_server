use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

use crate::config::Config;

const SSDP_ADDR: &str = "239.255.255.250:1900";
const MAX_AGE: u32 = 1800;
pub const SERVER_ID: &str = "Darwin/UPnP/1.0 RustMediaServer/0.1";

/// The notification targets a MediaServer:1 advertises, as (NT, USN) pairs.
fn targets(uuid: &str) -> Vec<(String, String)> {
    let udn = format!("uuid:{uuid}");
    let mut out: Vec<(String, String)> = [
        "upnp:rootdevice",
        "urn:schemas-upnp-org:device:MediaServer:1",
        "urn:schemas-upnp-org:service:ContentDirectory:1",
        "urn:schemas-upnp-org:service:ConnectionManager:1",
    ]
    .iter()
    .map(|nt| (nt.to_string(), format!("{udn}::{nt}")))
    .collect();
    out.push((udn.clone(), udn));
    out
}

/// Receiver: one socket on 0.0.0.0:1900. respond_loop joins it to the SSDP
/// group on every announce interface, so M-SEARCH is heard from each
/// attached network.
pub fn bind_socket() -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .context("creating SSDP socket")?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    let addr: SocketAddr = "0.0.0.0:1900".parse().unwrap();
    socket.bind(&addr.into()).context("binding UDP 1900")?;
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(socket.into())?)
}

/// How often the responder looks for networks it has not joined yet.
const REJOIN: Duration = Duration::from_secs(30);

fn join_group(socket: &UdpSocket, interfaces: &[Ipv4Addr]) {
    let everywhere = [Ipv4Addr::UNSPECIFIED];
    for iface in if interfaces.is_empty() { &everywhere } else { interfaces } {
        // Joining twice is refused, which is as good as joined.
        if let Err(err) = socket.join_multicast_v4(Ipv4Addr::new(239, 255, 255, 250), *iface) {
            tracing::debug!("SSDP group on {iface}: {err}");
        }
    }
}

/// Announce senders: one socket per interface with IP_MULTICAST_IF set, so
/// NOTIFY goes out on every attached network (all advertising the same
/// canonical LOCATION).
fn make_senders(interfaces: &[Ipv4Addr]) -> Vec<(Ipv4Addr, UdpSocket)> {
    let mut senders = Vec::new();
    for iface in interfaces {
        let make = || -> Result<UdpSocket> {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            socket.set_multicast_if_v4(iface)?;
            let bind: SocketAddr = SocketAddr::new((*iface).into(), 0);
            socket.bind(&bind.into())?;
            socket.set_nonblocking(true)?;
            Ok(UdpSocket::from_std(socket.into())?)
        };
        match make() {
            Ok(socket) => senders.push((*iface, socket)),
            Err(err) => tracing::warn!("no SSDP announcements on {iface}: {err}"),
        }
    }
    senders
}

/// Directly attached IPv4 networks, as (address, netmask). SSDP is
/// link-scoped, so M-SEARCH is answered only for sources on one of them:
/// a datagram forged with some other source would otherwise turn the
/// responder into an amplifier aimed at that address (five replies of
/// ~300 bytes for one ~120-byte request).
pub fn local_networks() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    if_addrs::get_if_addrs()
        .map(|ifs| {
            ifs.into_iter()
                .filter_map(|i| match i.addr {
                    if_addrs::IfAddr::V4(a) => Some((a.ip, netmask(a.prefixlen)?)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The mask for a prefix length. The library's own `netmask` is a guess
/// on Windows, and 0.0.0.0 when it finds nothing to go by: a network that
/// every address is on. None for that, and for any length that can't be.
fn netmask(prefix_len: u8) -> Option<Ipv4Addr> {
    match prefix_len {
        1..=32 => Some(Ipv4Addr::from(u32::MAX << (32 - prefix_len))),
        _ => None,
    }
}

pub fn on_link(nets: &[(Ipv4Addr, Ipv4Addr)], src: IpAddr) -> bool {
    let IpAddr::V4(src) = src else { return false };
    let s = u32::from(src);
    nets.iter().any(|(ip, mask)| {
        let m = u32::from(*mask);
        (u32::from(*ip) & m) == (s & m)
    })
}

/// Replies per second the responder will send, and the burst it allows:
/// SSDP has no handshake, so a flood of M-SEARCH (forged or not) must not
/// become a flood of replies. Normal discovery is a handful of packets.
const REPLY_RATE: f64 = 25.0;
const REPLY_BURST: f64 = 100.0;

/// Answer M-SEARCH queries forever.
pub async fn respond_loop(socket: UdpSocket, cfg: Arc<Config>, uuid: String, location: String) {
    let mut nets = Vec::new();
    let mut buf = [0u8; 2048];
    let mut tokens = REPLY_BURST;
    let mut last = Instant::now();
    // Again and again, not once: a network that comes up later, or drops
    // out and returns, comes without its membership.
    let mut rejoin = tokio::time::interval(REJOIN);
    loop {
        let received = tokio::select! {
            _ = rejoin.tick() => {
                join_group(&socket, &cfg.ssdp_interfaces());
                nets = local_networks();
                continue;
            }
            received = socket.recv_from(&mut buf) => received,
        };
        let (len, src) = match received {
            Ok(x) => x,
            Err(err) => {
                tracing::warn!("SSDP recv error: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if !nets.is_empty() && !on_link(&nets, src.ip()) {
            tracing::debug!("ignoring M-SEARCH from off-link {src}");
            continue;
        }
        let Ok(text) = std::str::from_utf8(&buf[..len]) else { continue };
        if !text.starts_with("M-SEARCH") {
            continue;
        }
        let st = text
            .lines()
            .find_map(|l| l.strip_prefix("ST:").or_else(|| l.strip_prefix("st:")))
            .map(str::trim)
            .unwrap_or("");
        let replies: Vec<(String, String)> = targets(&uuid)
            .into_iter()
            .filter(|(nt, _)| st == "ssdp:all" || st == nt)
            .collect();
        if replies.is_empty() {
            continue;
        }
        let now = Instant::now();
        tokens = (tokens + now.duration_since(last).as_secs_f64() * REPLY_RATE).min(REPLY_BURST);
        last = now;
        if tokens < replies.len() as f64 {
            tracing::debug!("M-SEARCH from {src} dropped: reply budget spent");
            continue;
        }
        tokens -= replies.len() as f64;
        for (nt, usn) in replies {
            let response = format!(
                "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nEXT:\r\nLOCATION: {location}\r\nSERVER: {SERVER_ID}\r\nST: {nt}\r\nUSN: {usn}\r\n\r\n"
            );
            if let Err(err) = socket.send_to(response.as_bytes(), src).await {
                tracing::debug!("SSDP response to {src} failed: {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{netmask, on_link};
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn no_network_holds_every_address() {
        assert_eq!(netmask(23), Some(Ipv4Addr::new(255, 255, 254, 0)));
        assert_eq!((netmask(0), netmask(33)), (None, None));
        for i in if_addrs::get_if_addrs().unwrap() {
            if let (false, if_addrs::IfAddr::V4(a)) = (cfg!(windows), i.addr) {
                assert_eq!(netmask(a.prefixlen), Some(a.netmask));
            }
        }
    }

    #[test]
    fn on_link_matches_attached_subnets_only() {
        let nets = vec![
            (Ipv4Addr::new(192, 168, 0, 171), Ipv4Addr::new(255, 255, 255, 0)),
            (Ipv4Addr::new(172, 17, 0, 5), Ipv4Addr::new(255, 255, 0, 0)),
        ];
        assert!(on_link(&nets, IpAddr::V4(Ipv4Addr::new(192, 168, 0, 9))));
        assert!(on_link(&nets, IpAddr::V4(Ipv4Addr::new(172, 17, 200, 1))));
        assert!(!on_link(&nets, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9))));
        assert!(!on_link(&nets, IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!on_link(&nets, "::1".parse().unwrap()));
    }
}

async fn notify(
    senders: &[(Ipv4Addr, UdpSocket)],
    unicast_clients: &[IpAddr],
    uuid: &str,
    location: &str,
    alive: bool,
) {
    let nts = if alive { "ssdp:alive" } else { "ssdp:byebye" };
    let addr: SocketAddr = SSDP_ADDR.parse().unwrap();
    for (nt, usn) in targets(uuid) {
        let msg = format!(
            "NOTIFY * HTTP/1.1\r\nHOST: {SSDP_ADDR}\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nLOCATION: {location}\r\nNT: {nt}\r\nNTS: {nts}\r\nSERVER: {SERVER_ID}\r\nUSN: {usn}\r\n\r\n"
        );
        for (iface, socket) in senders {
            if let Err(err) = socket.send_to(msg.as_bytes(), addr).await {
                tracing::debug!("SSDP notify on {iface} failed: {err}");
            }
            // Personally-delivered copies for clients whose multicast
            // reception is unreliable: unicast to their SSDP port. Sent
            // from every interface socket; the one on the client's
            // network reaches it, the rest are routed or dropped.
            for client in unicast_clients {
                let dest = SocketAddr::new(*client, 1900);
                if let Err(err) = socket.send_to(msg.as_bytes(), dest).await {
                    tracing::debug!("unicast SSDP to {dest} failed: {err}");
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Periodic ssdp:alive announcements. Each cycle sends the set twice a
/// beat apart — multicast is unacknowledged and lossy (wifi especially),
/// so a single datagram per cycle leaves clients waiting a whole interval
/// when one drops.
pub async fn alive_loop(cfg: Arc<Config>, uuid: String, location: String) {
    let every = Duration::from_secs(cfg.ssdp_alive_secs.max(30));
    let mut interval = tokio::time::interval(every);
    let mut interfaces = Vec::new();
    let mut senders = Vec::new();
    loop {
        interval.tick().await; // first tick fires immediately (startup burst)
        let now = cfg.ssdp_interfaces();
        if now != interfaces {
            let list: Vec<String> = now.iter().map(|i| i.to_string()).collect();
            tracing::info!("SSDP announcing on [{}]", list.join(", "));
            senders = make_senders(&now);
            interfaces = now;
        }
        notify(&senders, &cfg.ssdp_unicast_clients, &uuid, &location, true).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        notify(&senders, &cfg.ssdp_unicast_clients, &uuid, &location, true).await;
    }
}

pub async fn byebye(cfg: &Config, uuid: &str, location: &str) {
    let senders = make_senders(&cfg.ssdp_interfaces());
    notify(&senders, &cfg.ssdp_unicast_clients, uuid, location, false).await;
}

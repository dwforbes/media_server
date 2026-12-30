//! SSDP relay beacon: announces a media-server running on another network
//! segment, for topologies where the server's own multicast doesn't reach
//! clients reliably (e.g. the server's leg onto this network is tenuous
//! wifi, while this host is wired and always on).
//!
//! It reads the same media-server.toml (advertise_ip is required — that's
//! the canonical address clients connect to), periodically health-checks
//! the server by fetching its device description, extracts the device
//! UUID from it (announcements must carry the server's own identity), and
//! while healthy sends the standard ssdp:alive set on this host's
//! networks and answers M-SEARCH queries. When the server disappears it
//! sends ssdp:byebye once and falls silent until it returns.
//!
//! Where the announced LOCATION points depends on who is listening. On the
//! server's own network it is the server's device.xml. Elsewhere it is a
//! copy this host serves on --relay-port, because some clients discard a
//! device whose LOCATION is not on the subnet they heard it from (the
//! ohNet library does, and so everything built on it: Infuse, for one).
//! Only that one document comes from here; the URLs inside it are the
//! server's, so browsing and streaming never pass through the relay.
//!
//! The SSDP wire format here intentionally mirrors media-server/src/ssdp.rs.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use serde::Deserialize;
use socket2::{Domain, Protocol, Socket, Type};

const SSDP_GROUP: &str = "239.255.255.250:1900";
const MAX_AGE: u32 = 1800;
const SERVER_ID: &str = "Darwin/UPnP/1.0 RustMediaServer/0.1 (announcer)";

#[derive(Parser)]
#[command(about = "SSDP relay beacon for a media-server on another network segment")]
struct Args {
    /// The media-server's config file; advertise_ip and bind provide the
    /// canonical URL to announce.
    #[arg(long, default_value = "media-server.toml")]
    config: PathBuf,
    /// Seconds between health checks / announcements.
    #[arg(long, default_value_t = 120)]
    interval_secs: u64,
    /// TCP port to serve the server's device description on, for clients
    /// on networks the server itself is not on.
    #[arg(long, default_value_t = 8201)]
    relay_port: u16,
    /// Append the log to this file instead of printing it, for a host
    /// that keeps no output of background programs (Windows).
    #[arg(long)]
    log_file: Option<PathBuf>,
}

/// The healthy server, as its device.xml described it.
#[derive(Clone, PartialEq)]
struct Device {
    uuid: String,
    /// device.xml with the server's address on every URL in it.
    description: String,
}

/// None = server currently unreachable.
type State = Arc<Mutex<Option<Device>>>;

/// What LOCATION to give a listener.
#[derive(Clone)]
struct Locations {
    server_ip: IpAddr,
    /// The server's own device.xml.
    server: String,
    /// The port of this host's copy; None when it could not be bound.
    relay_port: Option<u16>,
}

impl Locations {
    /// For listeners on the network this host is on as `local`.
    fn on_network(&self, local: (Ipv4Addr, Ipv4Addr)) -> String {
        match self.relay_port {
            Some(port) if !on_link(&[local], self.server_ip) => {
                format!("http://{}:{port}/device.xml", local.0)
            }
            _ => self.server.clone(),
        }
    }
}

/// The slice of media-server.toml this tool needs (unknown fields ignored).
#[derive(Deserialize)]
struct ServerConfig {
    advertise_ip: Option<IpAddr>,
    #[serde(default = "default_bind")]
    bind: SocketAddr,
}

fn default_bind() -> SocketAddr {
    "0.0.0.0:8200".parse().unwrap()
}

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

/// The attached networks worth announcing on.
fn announce_networks() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let mut nets = local_networks();
    nets.retain(|(ip, _)| !ip.is_loopback() && !ip.is_link_local());
    nets
}

/// Directly attached IPv4 networks, as (address, netmask): M-SEARCH is
/// answered only for sources on one of them, so a forged source elsewhere
/// cannot use the responder as an amplifier.
fn local_networks() -> Vec<(Ipv4Addr, Ipv4Addr)> {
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

fn on_link(nets: &[(Ipv4Addr, Ipv4Addr)], src: IpAddr) -> bool {
    let IpAddr::V4(src) = src else { return false };
    let s = u32::from(src);
    nets.iter().any(|(ip, mask)| {
        let m = u32::from(*mask);
        (u32::from(*ip) & m) == (s & m)
    })
}

/// A UUID exactly as device.xml should carry it. Anything else — say, an
/// impostor answering on the server's address with header-breaking text
/// in its UDN — is not relayed into SSDP headers.
fn valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// device.xml with its root-relative URLs made absolute, so that a copy
/// served from another address still leads to the server. (URLBase says
/// the same, but UPnP 1.1 retired it and clients do ignore it.)
fn absolute_urls(xml: &str, origin: &str) -> String {
    ["SCPDURL", "controlURL", "eventSubURL", "url"].iter().fold(xml.to_string(), |xml, tag| {
        xml.replace(&format!("<{tag}>/"), &format!("<{tag}>{origin}/"))
    })
}

/// Serve the description to one client. The whole exchange is bounded,
/// in bytes and in time, whatever the other end does.
fn serve_description(mut stream: TcpStream, state: &State) -> std::io::Result<()> {
    const LIMIT: Duration = Duration::from_secs(5);
    let deadline = Instant::now() + LIMIT;
    let mut request = Vec::new();
    let mut buf = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || request.len() > 8192 {
            return Ok(());
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut buf)? {
            0 => return Ok(()),
            n => request.extend_from_slice(&buf[..n]),
        }
    }
    let line = String::from_utf8_lossy(&request);
    let mut words = line.split_whitespace();
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let device = state.lock().unwrap().clone();
    let (status, body) = match (method, path, device) {
        ("GET" | "HEAD", "/device.xml", Some(device)) => ("200 OK", device.description),
        ("GET" | "HEAD", "/device.xml", None) => ("503 Service Unavailable", String::new()),
        _ => ("404 Not Found", String::new()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nCONTENT-TYPE: text/xml; charset=\"utf-8\"\r\nCONTENT-LENGTH: {}\r\nSERVER: {SERVER_ID}\r\nCONNECTION: close\r\n\r\n",
        body.len()
    );
    stream.set_write_timeout(Some(LIMIT))?;
    stream.write_all(head.as_bytes())?;
    if method == "GET" {
        stream.write_all(body.as_bytes())?;
    }
    Ok(())
}

/// Start serving the description; the port, or None if it can't be had.
fn start_relay(port: u16, state: &State) -> Option<u16> {
    let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
        Ok(l) => Arc::new(l),
        Err(err) => {
            tracing::warn!(
                "cannot serve the device description on port {port} ({err}); announcing the \
                 server's own address everywhere, which some clients (Infuse) ignore on \
                 other networks. --relay-port picks another port."
            );
            return None;
        }
    };
    // A few workers, so one stalled client doesn't hold up the rest.
    for _ in 0..4 {
        let (listener, state) = (listener.clone(), state.clone());
        std::thread::spawn(move || loop {
            match listener.accept() {
                Ok((stream, peer)) => {
                    if let Err(err) = serve_description(stream, &state) {
                        tracing::debug!("serving device.xml to {peer}: {err}");
                    }
                }
                Err(err) => {
                    tracing::debug!("accept: {err}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
    }
    Some(port)
}

/// One network's announcements: the socket and the LOCATION they carry.
struct Sender {
    iface: Ipv4Addr,
    socket: UdpSocket,
    location: String,
}

/// One multicast sender per attached network.
fn make_senders(networks: &[(Ipv4Addr, Ipv4Addr)], locations: &Locations) -> Vec<Sender> {
    let mut senders = Vec::new();
    for network in networks {
        let iface = &network.0;
        let make = || -> Result<UdpSocket> {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            socket.set_multicast_if_v4(iface)?;
            socket.bind(&SocketAddr::new((*iface).into(), 0).into())?;
            Ok(socket.into())
        };
        match make() {
            Ok(socket) => senders.push(Sender {
                iface: *iface,
                socket,
                location: locations.on_network(*network),
            }),
            Err(err) => tracing::warn!("no announcements on {iface}: {err}"),
        }
    }
    senders
}

fn notify(senders: &[Sender], uuid: &str, alive: bool) {
    // A relay that cannot send is worse than none — surface the first
    // failure loudly (macOS Local Network privacy denies background
    // processes with "operation not permitted" while logs look healthy).
    static SEND_FAILURE_WARNED: std::sync::Once = std::sync::Once::new();
    let nts = if alive { "ssdp:alive" } else { "ssdp:byebye" };
    let group: SocketAddr = SSDP_GROUP.parse().unwrap();
    for (nt, usn) in targets(uuid) {
        for Sender { iface, socket, location } in senders {
            let msg = format!(
                "NOTIFY * HTTP/1.1\r\nHOST: {SSDP_GROUP}\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nLOCATION: {location}\r\nNT: {nt}\r\nNTS: {nts}\r\nSERVER: {SERVER_ID}\r\nUSN: {usn}\r\n\r\n"
            );
            if let Err(err) = socket.send_to(msg.as_bytes(), group) {
                SEND_FAILURE_WARNED.call_once(|| {
                    tracing::warn!(
                        "SSDP send on {iface} failed: {err} — announcements are NOT \
                         going out. On macOS, grant this binary Local Network \
                         permission (System Settings > Privacy & Security)."
                    );
                });
                tracing::debug!("notify on {iface} failed: {err}");
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

enum Health {
    Up(Device),
    /// The server host answered and refused the port, or returned garbage:
    /// the server is genuinely down.
    DownConfirmed,
    /// The *path* failed (timeout, no route — a VPN grabbing the default
    /// route looks exactly like this). The server may be fine and fully
    /// reachable by the clients we announce to, so no byebye is warranted.
    Unreachable,
}

fn io_error_kind(err: &reqwest::Error) -> Option<std::io::ErrorKind> {
    let mut source = std::error::Error::source(err);
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            return Some(io.kind());
        }
        source = e.source();
    }
    None
}

/// Health check that doubles as identity discovery: a reachable server's
/// device.xml carries its UDN.
fn check_health(client: &reqwest::blocking::Client, location: &str, origin: &str) -> Health {
    match client.get(location).send() {
        Ok(response) => {
            // device.xml is a few KB; read no more than that from whatever
            // answered.
            let mut body = String::new();
            let _ = response.take(64 * 1024).read_to_string(&mut body);
            let uuid = body.find("<UDN>uuid:").and_then(|i| {
                let start = i + "<UDN>uuid:".len();
                body[start..]
                    .find("</UDN>")
                    .map(|e| body[start..start + e].trim().to_string())
            });
            match uuid {
                Some(uuid) if valid_uuid(&uuid) => {
                    Health::Up(Device { uuid, description: absolute_urls(&body, origin) })
                }
                Some(other) => {
                    tracing::warn!("device.xml carries an implausible UDN {other:?}; not announcing");
                    Health::DownConfirmed
                }
                // Something answered HTTP but it isn't our server.
                None => Health::DownConfirmed,
            }
        }
        Err(err) => match io_error_kind(&err) {
            Some(std::io::ErrorKind::ConnectionRefused) => Health::DownConfirmed,
            _ => Health::Unreachable,
        },
    }
}

/// How often the responder looks for networks it has not joined yet.
const REJOIN: Duration = Duration::from_secs(30);

/// Answer M-SEARCH while the server is healthy.
fn responder_thread(state: State, locations: Locations) {
    let make = || -> Result<UdpSocket> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        #[cfg(unix)]
        socket.set_reuse_port(true)?;
        socket.bind(&"0.0.0.0:1900".parse::<SocketAddr>().unwrap().into())?;
        let socket: UdpSocket = socket.into();
        socket.set_read_timeout(Some(REJOIN))?;
        Ok(socket)
    };
    let socket = match make() {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!("no M-SEARCH responder (bind 1900 failed: {err}); announcements only");
            return;
        }
    };
    // Reply budget: SSDP has no handshake, so a flood of M-SEARCH must
    // not become a flood of replies (25/s, bursts of 100).
    let mut tokens = 100.0_f64;
    let mut last = Instant::now();
    let mut buf = [0u8; 2048];
    let mut joined: Option<Instant> = None;
    loop {
        // Again and again, not once: started at boot, this can be running
        // before any network is up, and one that drops out and returns
        // comes back without its membership. Joining twice is refused,
        // harmlessly.
        if joined.is_none_or(|at| at.elapsed() >= REJOIN) {
            for (iface, _) in announce_networks() {
                let _ = socket.join_multicast_v4(&Ipv4Addr::new(239, 255, 255, 250), &iface);
            }
            joined = Some(Instant::now());
        }
        let (len, src) = match socket.recv_from(&mut buf) {
            Ok(x) => x,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let Ok(text) = std::str::from_utf8(&buf[..len]) else { continue };
        if !text.starts_with("M-SEARCH") {
            continue;
        }
        // Looked up per query: the reply names this host's address on the
        // asker's network, and DHCP may have changed it since startup.
        let nets = local_networks();
        let location = match nets.iter().find(|net| on_link(&[**net], src.ip())) {
            Some(net) => locations.on_network(*net),
            None if nets.is_empty() => locations.server.clone(),
            None => continue,
        };
        let Some(uuid) = state.lock().unwrap().as_ref().map(|d| d.uuid.clone()) else { continue };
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
        tokens = (tokens + now.duration_since(last).as_secs_f64() * 25.0).min(100.0);
        last = now;
        if tokens < replies.len() as f64 {
            continue;
        }
        tokens -= replies.len() as f64;
        for (nt, usn) in replies {
            let response = format!(
                "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age={MAX_AGE}\r\nEXT:\r\nLOCATION: {location}\r\nSERVER: {SERVER_ID}\r\nST: {nt}\r\nUSN: {usn}\r\n\r\n"
            );
            let _ = socket.send_to(response.as_bytes(), src);
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let log = tracing_subscriber::fmt().with_env_filter(
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
    );
    let Some(path) = &args.log_file else {
        log.init();
        return run(&args);
    };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    log.with_ansi(false).with_writer(Mutex::new(file)).init();
    // What stops it belongs in the log too: nobody sees it printed.
    run(&args).inspect_err(|err| tracing::error!("{err:#}"))
}

fn run(args: &Args) -> Result<()> {
    let cfg: ServerConfig = toml::from_str(
        &std::fs::read_to_string(&args.config)
            .with_context(|| format!("reading {}", args.config.display()))?,
    )
    .with_context(|| format!("parsing {}", args.config.display()))?;
    let Some(ip) = cfg.advertise_ip else {
        bail!(
            "advertise_ip is not set in {} — the relay needs the server's \
             canonical address",
            args.config.display()
        );
    };
    let origin = format!("http://{}", SocketAddr::new(ip, cfg.bind.port()));
    let state: State = Arc::new(Mutex::new(None));
    let locations = Locations {
        server_ip: ip,
        server: format!("{origin}/device.xml"),
        relay_port: start_relay(args.relay_port, &state),
    };
    for network in announce_networks() {
        tracing::info!(
            "relaying for {origin}: announcing {} on {}",
            locations.on_network(network),
            network.0
        );
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;

    {
        let (state, locations) = (state.clone(), locations.clone());
        std::thread::spawn(move || responder_thread(state, locations));
    }

    let mut suspended = false;
    loop {
        // Fresh each round, for the same reason as the responder's lookup.
        let senders = make_senders(&announce_networks(), &locations);
        match check_health(&client, &locations.server, &origin) {
            Health::Up(device) => {
                let uuid = device.uuid.clone();
                let was = state.lock().unwrap().replace(device);
                if was.map(|d| d.uuid).as_ref() != Some(&uuid) || suspended {
                    tracing::info!("server healthy (uuid {uuid}); announcing");
                }
                suspended = false;
                notify(&senders, &uuid, true);
                std::thread::sleep(Duration::from_millis(400));
                notify(&senders, &uuid, true);
            }
            Health::DownConfirmed => {
                let was = state.lock().unwrap().take();
                if let Some(device) = was {
                    tracing::warn!("server down (connection refused); sending byebye");
                    notify(&senders, &device.uuid, false);
                }
                suspended = false;
            }
            Health::Unreachable => {
                // Our path failed; the server may be fine for clients.
                let was_announcing = state.lock().unwrap().take().is_some();
                if was_announcing || !suspended {
                    tracing::warn!(
                        "server unreachable from here (network path issue — VPN?); \
                         suspending announcements WITHOUT byebye"
                    );
                }
                suspended = true;
            }
        }
        std::thread::sleep(Duration::from_secs(args.interval_secs.max(15)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locations(relay_port: Option<u16>) -> Locations {
        Locations {
            server_ip: "192.168.0.10".parse().unwrap(),
            server: "http://192.168.0.10:8200/device.xml".into(),
            relay_port,
        }
    }

    #[test]
    fn location_is_always_on_the_listeners_network() {
        let same = (Ipv4Addr::new(192, 168, 0, 20), Ipv4Addr::new(255, 255, 255, 0));
        let other = (Ipv4Addr::new(172, 17, 1, 2), Ipv4Addr::new(255, 255, 0, 0));
        let l = locations(Some(8201));
        assert_eq!(l.on_network(same), "http://192.168.0.10:8200/device.xml");
        assert_eq!(l.on_network(other), "http://172.17.1.2:8201/device.xml");
        // Nothing to serve it from: the server's address is all there is.
        assert_eq!(locations(None).on_network(other), "http://192.168.0.10:8200/device.xml");
    }

    #[test]
    fn no_network_holds_every_address() {
        assert_eq!(netmask(16), Some(Ipv4Addr::new(255, 255, 0, 0)));
        assert_eq!(netmask(23), Some(Ipv4Addr::new(255, 255, 254, 0)));
        assert_eq!(netmask(32), Some(Ipv4Addr::BROADCAST));
        assert_eq!((netmask(0), netmask(33)), (None, None));
        // What the system reports here agrees, whichever way it is read.
        for i in if_addrs::get_if_addrs().unwrap() {
            if let (false, if_addrs::IfAddr::V4(a)) = (cfg!(windows), i.addr) {
                assert_eq!(netmask(a.prefixlen), Some(a.netmask));
            }
        }
    }

    #[test]
    fn relayed_urls_lead_to_the_server() {
        let xml = "<icon><url>/icon/48.png</url></icon><SCPDURL>/scpd/cds.xml</SCPDURL>\
                   <controlURL>/control/cds</controlURL><eventSubURL></eventSubURL>\
                   <URLBase>http://192.168.0.10:8200/</URLBase>";
        assert_eq!(
            absolute_urls(xml, "http://192.168.0.10:8200"),
            "<icon><url>http://192.168.0.10:8200/icon/48.png</url></icon>\
             <SCPDURL>http://192.168.0.10:8200/scpd/cds.xml</SCPDURL>\
             <controlURL>http://192.168.0.10:8200/control/cds</controlURL><eventSubURL></eventSubURL>\
             <URLBase>http://192.168.0.10:8200/</URLBase>"
        );
    }

    fn fetch(state: &State, request: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.write_all(request.as_bytes()).unwrap();
        serve_description(listener.accept().unwrap().0, state).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        reply
    }

    #[test]
    fn the_description_is_served_only_while_the_server_is_up() {
        let state: State = Arc::new(Mutex::new(None));
        let get = "GET /device.xml HTTP/1.1\r\nHost: x\r\n\r\n";
        assert!(fetch(&state, get).starts_with("HTTP/1.1 503 "));
        *state.lock().unwrap() = Some(Device { uuid: "u".into(), description: "<root/>".into() });
        let reply = fetch(&state, get);
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n") && reply.ends_with("\r\n\r\n<root/>"), "{reply}");
        assert!(reply.contains("CONTENT-LENGTH: 7\r\n"), "{reply}");
        assert!(fetch(&state, "HEAD /device.xml HTTP/1.1\r\n\r\n").ends_with("\r\n\r\n"));
        assert!(fetch(&state, "GET /etc/passwd HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 "));
    }
}

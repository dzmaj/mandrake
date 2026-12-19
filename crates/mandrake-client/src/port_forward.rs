//! Automatic port forwarding while hosting: asks the home router, over UPnP IGD, to forward the
//! game's TCP port to this machine, renews the lease, and removes it when the game is left.
//! See docs/networking.md, "Automatic port forwarding".

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use mandrake_net::endpoint::Endpoint;
use tracing::{debug, info, warn};

const LEASE: Duration = Duration::from_secs(3600);
const RETRY: Duration = Duration::from_secs(300);
/// With a permanent lease: how often to add it again, in case the router restarted.
const RECHECK: Duration = Duration::from_secs(1800);
/// How long a metaserver listing waits for the first attempt: the metaserver tests whether the
/// port is reachable when the game is listed.
pub(crate) const FIRST_ATTEMPT_WAIT: Duration = Duration::from_secs(6);
const EXIT_WAIT: Duration = Duration::from_secs(3);

const SSDP_ADDR: (Ipv4Addr, u16) = (Ipv4Addr::new(239, 255, 255, 250), 1900);
const SSDP_WAIT: Duration = Duration::from_millis(2500);
/// After the first answer, how long to wait for other gateways.
const SSDP_GRACE: Duration = Duration::from_millis(400);
const SSDP_TARGETS: [&str; 4] = [
    "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];
const MAX_LOCATIONS: usize = 8;
const HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_BODY: u64 = 256 * 1024;
const DESCRIPTION: &str = "Mandrake (Myth)";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Error {
    NoRouter,
    /// The router's own internet address is private: another router or the provider's
    /// carrier-grade NAT is in front of it.
    DoubleNat,
    /// UPnP error 718.
    Conflict,
    /// UPnP error 725.
    PermanentOnly,
    Upnp(u32),
    Http(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoRouter => f.write_str(
                "no router answered UPnP (it may be turned off in the router's settings)",
            ),
            Self::DoubleNat => f.write_str(
                "the router is itself behind another router or the provider's NAT, so a forward \
                 on it can't let players in",
            ),
            Self::Conflict => {
                f.write_str("the router already forwards this port to another device")
            }
            Self::PermanentOnly => f.write_str("the router only grants permanent leases"),
            Self::Upnp(code) => write!(f, "the router refused with UPnP error {code}"),
            Self::Http(e) => write!(f, "talking to the router: {e}"),
        }
    }
}

trait Router: Send {
    /// Forwards TCP `port` to this machine, the same port outside; a zero lease is permanent.
    fn map(&self, port: u16, lease: Duration) -> Result<(), Error>;
    fn unmap(&self, port: u16) -> Result<(), Error>;
}

type Discover = Box<dyn Fn() -> Result<Box<dyn Router>, Error> + Send>;

// --- the forwards in progress ---

struct Entry {
    id: u64,
    port: u16,
    /// Its game is still open.
    live: bool,
    /// Its first attempt hasn't finished.
    pending: bool,
}

struct Registry {
    state: Mutex<(u64, Vec<Entry>)>,
    changed: Condvar,
    /// Held over each change on the router, so that a forward being removed and a new game's
    /// forward of the same port can't cross.
    router: Mutex<()>,
}

static REGISTRY: Registry = Registry::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Registry {
    const fn new() -> Self {
        Self {
            state: Mutex::new((0, Vec::new())),
            changed: Condvar::new(),
            router: Mutex::new(()),
        }
    }

    fn add(&self, port: u16) -> u64 {
        let mut state = lock(&self.state);
        state.0 += 1;
        let id = state.0;
        state.1.push(Entry {
            id,
            port,
            live: true,
            pending: true,
        });
        id
    }

    fn update(&self, id: u64, change: impl FnOnce(&mut Entry)) {
        if let Some(e) = lock(&self.state).1.iter_mut().find(|e| e.id == id) {
            change(e);
        }
        self.changed.notify_all();
    }

    fn remove(&self, id: u64) {
        lock(&self.state).1.retain(|e| e.id != id);
        self.changed.notify_all();
    }

    fn pending(&self, port: u16) -> bool {
        lock(&self.state)
            .1
            .iter()
            .any(|e| e.port == port && e.live && e.pending)
    }

    fn taken_over(&self, id: u64, port: u16) -> bool {
        lock(&self.state)
            .1
            .iter()
            .any(|e| e.id != id && e.port == port && e.live)
    }

    /// Waits for the closed games' forwards to be removed, at most `wait`.
    fn finish(&self, wait: Duration) {
        let until = Instant::now() + wait;
        let mut state = lock(&self.state);
        while state.1.iter().any(|e| !e.live) {
            let Some(rest) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            state = self
                .changed
                .wait_timeout(state, rest)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// One game's forward. Dropping it removes the forward, on the forward's own thread.
struct PortForward {
    id: u64,
    registry: &'static Registry,
    _stop: mpsc::Sender<()>,
}

impl Drop for PortForward {
    fn drop(&mut self) {
        // Before `_stop` closes the channel and wakes the thread.
        self.registry.update(self.id, |e| e.live = false);
    }
}

impl PortForward {
    fn start(registry: &'static Registry, port: u16, discover: Discover) -> Option<Self> {
        let (stop, stopped) = mpsc::channel();
        let id = registry.add(port);
        let spawned = std::thread::Builder::new()
            .name("port-forward".into())
            .spawn(move || {
                run(registry, id, port, &discover, &stopped);
                registry.remove(id);
            });
        if let Err(e) = spawned {
            warn!("port forwarding: {e}");
            registry.remove(id);
            return None;
        }
        Some(Self {
            id,
            registry,
            _stop: stop,
        })
    }
}

/// Forwards the port `endpoint` listens on for as long as the endpoint lives.
pub(crate) fn attach(endpoint: &mut Endpoint, enabled: bool) {
    // A unit test that hosts must not reach the developer's router.
    if !enabled || cfg!(test) {
        return;
    }
    let Some(addr) = endpoint.listen_addr().filter(|a| !a.ip().is_loopback()) else {
        return;
    };
    if let Some(forward) = PortForward::start(&REGISTRY, addr.port(), Box::new(discover)) {
        endpoint.hold_while_open(Box::new(forward));
    }
}

#[cfg(test)]
pub(crate) fn pretend_first_attempt(port: u16) -> impl Drop {
    struct Pretend(u64);
    impl Drop for Pretend {
        fn drop(&mut self) {
            REGISTRY.remove(self.0);
        }
    }
    Pretend(REGISTRY.add(port))
}

/// Whether a game's first attempt at forwarding `port` is still running.
pub(crate) fn first_attempt_pending(port: u16) -> bool {
    REGISTRY.pending(port)
}

/// On drop, gives closed games' forwards a moment to be removed before the process exits.
pub(crate) struct FinishOnExit;

impl Drop for FinishOnExit {
    fn drop(&mut self) {
        REGISTRY.finish(EXIT_WAIT);
    }
}

fn run(registry: &Registry, id: u64, port: u16, discover: &Discover, stopped: &mpsc::Receiver<()>) {
    let mut router: Option<Box<dyn Router>> = None;
    let mut lease = LEASE;
    let mut mapped = false;
    loop {
        let result = attempt(registry, &mut router, port, &mut lease, discover, stopped);
        if result.is_err() && is_stopped(stopped) {
            break;
        }
        let next = match &result {
            Ok(()) => {
                if !mapped {
                    info!("port forwarding: the router now forwards TCP port {port} to this game");
                }
                mapped = true;
                if lease.is_zero() { RECHECK } else { lease / 2 }
            }
            Err(e) => {
                warn!("port forwarding: TCP port {port} isn't forwarded: {e}");
                if *e == Error::Conflict {
                    mapped = false;
                }
                // Look for the router again: it may have restarted with another address.
                if !mapped {
                    router = None;
                }
                RETRY
            }
        };
        registry.update(id, |e| e.pending = false);
        if stopped.recv_timeout(next) != Err(mpsc::RecvTimeoutError::Timeout) {
            break;
        }
    }
    if let (true, Some(router)) = (mapped, router) {
        let _changing = lock(&registry.router);
        if registry.taken_over(id, port) {
            return;
        }
        match router.unmap(port) {
            Ok(()) => info!("port forwarding: removed the forward of TCP port {port}"),
            Err(e) => debug!("port forwarding: removing the forward of TCP port {port}: {e}"),
        }
    }
}

fn is_stopped(stopped: &mpsc::Receiver<()>) -> bool {
    stopped.try_recv() == Err(mpsc::TryRecvError::Disconnected)
}

fn attempt(
    registry: &Registry,
    router: &mut Option<Box<dyn Router>>,
    port: u16,
    lease: &mut Duration,
    discover: &Discover,
    stopped: &mpsc::Receiver<()>,
) -> Result<(), Error> {
    if router.is_none() {
        *router = Some(discover()?);
    }
    let Some(found) = router.as_ref() else {
        return Err(Error::NoRouter);
    };
    let _changing = lock(&registry.router);
    if is_stopped(stopped) {
        return Err(Error::NoRouter);
    }
    match found.map(port, *lease) {
        Err(Error::PermanentOnly) if !lease.is_zero() => {
            *lease = Duration::ZERO;
            found.map(port, *lease)
        }
        other => other,
    }
}

// --- UPnP IGD ---

struct Igd {
    agent: ureq::Agent,
    control: String,
    service: String,
    internal: Ipv4Addr,
}

impl Router for Igd {
    fn map(&self, port: u16, lease: Duration) -> Result<(), Error> {
        let args = format!(
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort>\
             <NewProtocol>TCP</NewProtocol><NewInternalPort>{port}</NewInternalPort>\
             <NewInternalClient>{}</NewInternalClient><NewEnabled>1</NewEnabled>\
             <NewPortMappingDescription>{DESCRIPTION}</NewPortMappingDescription>\
             <NewLeaseDuration>{}</NewLeaseDuration>",
            self.internal,
            lease.as_secs()
        );
        self.call("AddPortMapping", &args).map(drop)
    }

    fn unmap(&self, port: u16) -> Result<(), Error> {
        let args = format!(
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort>\
             <NewProtocol>TCP</NewProtocol>"
        );
        self.call("DeletePortMapping", &args).map(drop)
    }
}

impl Igd {
    fn external_ip(&self) -> Result<Option<Ipv4Addr>, Error> {
        let body = self.call("GetExternalIPAddress", "")?;
        Ok(xml_text(&body, "NewExternalIPAddress").and_then(|t| t.parse().ok()))
    }

    fn call(&self, action: &str, args: &str) -> Result<String, Error> {
        let service = &self.service;
        let envelope = format!(
            "<?xml version=\"1.0\"?>\r\n\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
             <u:{action} xmlns:u=\"{service}\">{args}</u:{action}></s:Body></s:Envelope>\r\n"
        );
        let mut response = self
            .agent
            .post(&self.control)
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPAction", format!("\"{service}#{action}\""))
            .send(envelope)
            .map_err(|e| Error::Http(e.to_string()))?;
        let body = read_body(&mut response)?;
        if response.status().is_success() {
            return Ok(body);
        }
        Err(
            match xml_text(&body, "errorCode").and_then(|t| t.parse().ok()) {
                Some(718) => Error::Conflict,
                Some(725) => Error::PermanentOnly,
                Some(code) => Error::Upnp(code),
                None => Error::Http(format!("{action}: HTTP {}", response.status().as_u16())),
            },
        )
    }
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_idle_connections(0)
        .proxy(None)
        .timeout_global(Some(HTTP_TIMEOUT))
        .user_agent("Mandrake UPnP/1.1")
        .build()
        .new_agent()
}

fn read_body(response: &mut ureq::http::Response<ureq::Body>) -> Result<String, Error> {
    response
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .lossy_utf8(true)
        .read_to_string()
        .map_err(|e| Error::Http(e.to_string()))
}

fn xml_text(body: &str, name: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(body.trim()).ok()?;
    let node = doc.descendants().find(|n| n.tag_name().name() == name)?;
    Some(node.text()?.trim().to_owned())
}

fn discover() -> Result<Box<dyn Router>, Error> {
    let agent = http_agent();
    let found = search()
        .into_iter()
        .flat_map(|location| gateways_at(&agent, &location))
        .collect();
    choose(found).map(|igd| Box::new(igd) as Box<dyn Router>)
}

/// The first gateway with a public internet address, newest service first.
fn choose(mut found: Vec<Igd>) -> Result<Igd, Error> {
    found.sort_by_key(|igd| service_rank(&igd.service));
    let mut failure = Error::NoRouter;
    for igd in found {
        match igd.external_ip() {
            Ok(Some(ip)) if is_public(ip) => return Ok(igd),
            Ok(Some(ip)) if !ip.is_unspecified() => failure = Error::DoubleNat,
            // Not connected: a second WAN service of the same router, usually.
            Ok(_) => {}
            Err(e) if failure == Error::NoRouter => failure = e,
            Err(_) => {}
        }
    }
    Err(failure)
}

fn service_rank(service: &str) -> Option<u8> {
    match service.strip_prefix("urn:schemas-upnp-org:service:")? {
        "WANIPConnection:2" => Some(0),
        "WANIPConnection:1" => Some(1),
        "WANPPPConnection:1" => Some(2),
        _ => None,
    }
}

fn is_public(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let carrier_grade_nat = a == 100 && b & 0xc0 == 64;
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || carrier_grade_nat)
}

/// This machine's address on the route to `to`. The interfaces aren't listed: a machine with wired
/// and wireless on one network has two addresses, and a router in secure mode refuses a forward to
/// any but the one that asks. Connecting a UDP socket sends nothing.
fn local_addr_towards(to: (Ipv4Addr, u16)) -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(to).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(a) if !a.ip().is_unspecified() => Some(*a.ip()),
        _ => None,
    }
}

/// The description addresses of the gateways that answer an SSDP search.
fn search() -> Vec<String> {
    // 192.0.2.1 is a documentation address: it only picks the interface of the default route.
    let from =
        local_addr_towards((Ipv4Addr::new(192, 0, 2, 1), 9)).unwrap_or(Ipv4Addr::UNSPECIFIED);
    let Ok(socket) = UdpSocket::bind((from, 0)) else {
        return Vec::new();
    };
    let _ = socket.set_multicast_ttl_v4(2);
    for target in SSDP_TARGETS {
        let query = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\n\
             MX: 1\r\nST: {target}\r\n\r\n"
        );
        if let Err(e) = socket.send_to(query.as_bytes(), SSDP_ADDR) {
            debug!("port forwarding: searching for the router: {e}");
        }
    }
    let mut until = Instant::now() + SSDP_WAIT;
    let mut found: Vec<String> = Vec::new();
    let mut buf = [0u8; 2048];
    while found.len() < MAX_LOCATIONS {
        let Some(rest) = until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        if socket.set_read_timeout(Some(rest)).is_err() {
            break;
        }
        // A Windows socket reports an unreachable earlier send here; only the deadline ends it.
        let Ok((n, SocketAddr::V4(sender))) = socket.recv_from(&mut buf) else {
            continue;
        };
        let Some(location) = ssdp_location(&buf[..n]) else {
            continue;
        };
        if sender.ip().is_private()
            && http_host(&location).is_some_and(|(ip, _)| ip.is_private())
            && !found.contains(&location)
        {
            found.push(location);
            until = until.min(Instant::now() + SSDP_GRACE);
        }
    }
    found
}

fn ssdp_location(datagram: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(datagram);
    let mut lines = text.lines();
    let mut status = lines.next()?.split_whitespace();
    if !status.next()?.starts_with("HTTP/1.") || status.next()? != "200" {
        return None;
    }
    lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("location")
            .then(|| value.trim().to_owned())
    })
}

/// The literal IPv4 host and the port of a plain `http` address.
fn http_host(url: &str) -> Option<(Ipv4Addr, u16)> {
    let uri: ureq::http::Uri = url.parse().ok()?;
    if uri.scheme_str() != Some("http") {
        return None;
    }
    let IpAddr::V4(ip) = uri.host()?.parse().ok()? else {
        return None;
    };
    Some((ip, uri.port_u16().unwrap_or(80)))
}

fn gateways_at(agent: &ureq::Agent, location: &str) -> Vec<Igd> {
    let Some(host) = http_host(location) else {
        return Vec::new();
    };
    let Some(internal) = local_addr_towards(host) else {
        return Vec::new();
    };
    let body = match agent
        .get(location)
        .call()
        .map_err(|e| Error::Http(e.to_string()))
        .and_then(|mut r| read_body(&mut r))
    {
        Ok(body) => body,
        Err(e) => {
            debug!("port forwarding: reading a gateway's description: {e}");
            return Vec::new();
        }
    };
    control_urls(&body, location)
        .into_iter()
        .map(|(service, control)| Igd {
            agent: agent.clone(),
            control,
            service,
            internal,
        })
        .collect()
}

/// The WAN connection services of a device description: type and control address. A control
/// address on another host than the description's is left out.
fn control_urls(description: &str, location: &str) -> Vec<(String, String)> {
    let Ok(doc) = roxmltree::Document::parse(description.trim()) else {
        return Vec::new();
    };
    let text = |node: roxmltree::Node<'_, '_>, name: &str| {
        node.children()
            .find(|c| c.tag_name().name() == name)
            .and_then(|c| c.text())
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
    };
    let base = text(doc.root_element(), "URLBase")
        .filter(|b| http_host(b).is_some())
        .unwrap_or_else(|| location.to_owned());
    doc.descendants()
        .filter(|n| n.tag_name().name() == "service")
        .filter_map(|n| {
            let service = text(n, "serviceType").filter(|s| service_rank(s).is_some())?;
            let control = resolve(&base, &text(n, "controlURL")?)?;
            let same_host = http_host(&control)?.0 == http_host(location)?.0;
            same_host.then_some((service, control))
        })
        .collect()
}

fn resolve(base: &str, reference: &str) -> Option<String> {
    if http_host(reference).is_some() {
        return Some(reference.to_owned());
    }
    if reference.contains("://") {
        return None;
    }
    let uri: ureq::http::Uri = base.parse().ok()?;
    let root = format!("http://{}", uri.authority()?);
    if reference.starts_with('/') {
        return Some(format!("{root}{reference}"));
    }
    let folder = uri.path().rsplit_once('/').map_or("", |(folder, _)| folder);
    Some(format!("{root}{folder}/{reference}"))
}

#[cfg(test)]
mod tests;

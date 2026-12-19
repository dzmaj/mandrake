use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use super::*;

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<String>>,
    map_errors: Mutex<Vec<Error>>,
}

impl Router for Arc<Fake> {
    fn map(&self, port: u16, lease: Duration) -> Result<(), Error> {
        lock(&self.calls).push(format!("map {port} {}", lease.as_secs()));
        lock(&self.map_errors).pop().map_or(Ok(()), Err)
    }

    fn unmap(&self, port: u16) -> Result<(), Error> {
        lock(&self.calls).push(format!("unmap {port}"));
        Ok(())
    }
}

fn registry() -> &'static Registry {
    Box::leak(Box::new(Registry::new()))
}

fn start(registry: &'static Registry, port: u16, fake: &Arc<Fake>) -> PortForward {
    let fake = fake.clone();
    PortForward::start(
        registry,
        port,
        Box::new(move || Ok(Box::new(fake.clone()) as Box<dyn Router>)),
    )
    .unwrap()
}

fn wait_first(registry: &Registry, port: u16) {
    let until = Instant::now() + Duration::from_secs(5);
    while registry.pending(port) {
        assert!(Instant::now() < until, "the first attempt never finished");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn calls(fake: &Fake) -> Vec<String> {
    lock(&fake.calls).clone()
}

#[test]
fn forwards_while_open_and_removes_on_drop() {
    let (registry, fake) = (registry(), Arc::new(Fake::default()));
    let forward = start(registry, 3453, &fake);
    wait_first(registry, 3453);
    assert_eq!(calls(&fake), ["map 3453 3600"]);
    drop(forward);
    registry.finish(Duration::from_secs(5));
    assert_eq!(calls(&fake), ["map 3453 3600", "unmap 3453"]);
    assert!(lock(&registry.state).1.is_empty());
}

#[test]
fn falls_back_to_a_permanent_lease() {
    let (registry, fake) = (registry(), Arc::new(Fake::default()));
    lock(&fake.map_errors).push(Error::PermanentOnly);
    let forward = start(registry, 3453, &fake);
    wait_first(registry, 3453);
    drop(forward);
    registry.finish(Duration::from_secs(5));
    assert_eq!(calls(&fake), ["map 3453 3600", "map 3453 0", "unmap 3453"]);
}

#[test]
fn leaves_another_devices_forward_alone() {
    let (registry, fake) = (registry(), Arc::new(Fake::default()));
    lock(&fake.map_errors).push(Error::Conflict);
    let forward = start(registry, 3453, &fake);
    wait_first(registry, 3453);
    drop(forward);
    registry.finish(Duration::from_secs(5));
    assert_eq!(calls(&fake), ["map 3453 3600"]);
}

#[test]
fn a_new_game_on_the_port_keeps_its_forward() {
    let (registry, fake) = (registry(), Arc::new(Fake::default()));
    let old = start(registry, 3453, &fake);
    wait_first(registry, 3453);
    let new = start(registry, 3453, &fake);
    drop(old);
    registry.finish(Duration::from_secs(5));
    wait_first(registry, 3453);
    assert!(!calls(&fake).iter().any(|c| c.starts_with("unmap")));
    drop(new);
    registry.finish(Duration::from_secs(5));
    assert_eq!(calls(&fake).last().unwrap(), "unmap 3453");
}

#[test]
fn the_endpoint_owns_the_forward() {
    let (registry, fake) = (registry(), Arc::new(Fake::default()));
    let options = mandrake_net::endpoint::HostOptions {
        player: mandrake_net::player_data::JoinRequest {
            name: b"Host".to_vec(),
            password: Vec::new(),
            player: mandrake_net::player_data::PlayerData::new(b"Host", b"", [0; 8]),
        },
        password: Vec::new(),
        description: mandrake_net::game_description::GameDescription::read(&vec![
            0;
            mandrake_net::game_description::FIXED_SIZE
                + 2
        ])
        .unwrap(),
    };
    let mut endpoint = Endpoint::host_at("127.0.0.1:0".parse().unwrap(), options, 0).unwrap();
    endpoint.hold_while_open(Box::new(start(registry, 3453, &fake)));
    wait_first(registry, 3453);
    endpoint.leave();
    registry.finish(Duration::from_secs(5));
    assert_eq!(calls(&fake), ["map 3453 3600", "unmap 3453"]);
}

#[test]
fn reads_ssdp_answers() {
    let ok = b"HTTP/1.1 200 OK\r\nST: x\r\nLocation: http://192.168.1.1:5000/root.xml\r\n\r\n";
    assert_eq!(
        ssdp_location(ok).as_deref(),
        Some("http://192.168.1.1:5000/root.xml")
    );
    assert_eq!(
        ssdp_location(b"NOTIFY * HTTP/1.1\r\nLOCATION: http://a/\r\n"),
        None
    );
    assert_eq!(
        ssdp_location(b"HTTP/1.1 404 No\r\nLOCATION: http://a/\r\n"),
        None
    );
    assert_eq!(ssdp_location(b""), None);
}

#[test]
fn accepts_only_plain_http_on_an_ipv4_address() {
    let gateway = Ipv4Addr::new(192, 168, 1, 1);
    assert_eq!(http_host("http://192.168.1.1/d.xml"), Some((gateway, 80)));
    assert_eq!(
        http_host("http://192.168.1.1:5000/d"),
        Some((gateway, 5000))
    );
    for bad in [
        "https://192.168.1.1/",
        "http://router.lan/",
        "/d.xml",
        "http://[::1]/",
        "",
    ] {
        assert_eq!(http_host(bad), None, "{bad}");
    }
}

#[test]
fn knows_public_addresses() {
    for (ip, public) in [
        ("203.0.114.7", true),
        ("100.128.0.1", true),
        ("100.64.0.1", false),
        ("10.0.0.2", false),
        ("192.168.0.2", false),
        ("172.16.0.1", false),
        ("169.254.1.1", false),
        ("0.0.0.0", false),
    ] {
        assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
    }
}

#[test]
fn resolves_control_addresses() {
    let base = "http://192.168.1.1:5000/igd/root.xml";
    let of = |r: &str| resolve(base, r);
    assert_eq!(of("/ctl").as_deref(), Some("http://192.168.1.1:5000/ctl"));
    assert_eq!(
        of("ctl").as_deref(),
        Some("http://192.168.1.1:5000/igd/ctl")
    );
    assert_eq!(of("https://192.168.1.1/ctl"), None);
    let service = |control: &str| {
        format!(
            "<root><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1\
             </serviceType><controlURL>{control}</controlURL></service></root>"
        )
    };
    assert_eq!(control_urls(&service("/ctl"), base).len(), 1);
    assert!(control_urls(&service("http://192.168.1.9/ctl"), base).is_empty());
    assert!(control_urls("not xml", base).is_empty());
}

/// A small IGD on loopback: answers the description and the three actions.
fn fake_igd(external: &'static str, map_error: Option<u32>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let location = format!("http://{}/root.xml", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).into_owned();
                let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                    let length = head
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, v)| v.trim().parse().unwrap());
                    body.len() >= length
                });
                if whole || n == 0 {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let (status, body) = if request.starts_with("GET /root.xml") {
                (
                    "200 OK",
                    "<?xml version=\"1.0\"?><root xmlns=\"urn:schemas-upnp-org:device-1-0\"><device>\
                     <serviceList><service><serviceType>urn:schemas-upnp-org:service:\
                     WANIPConnection:1</serviceType><controlURL>/ctl</controlURL></service>\
                     </serviceList></device></root>"
                        .to_owned(),
                )
            } else if request.contains("#GetExternalIPAddress\"") {
                (
                    "200 OK",
                    format!("<r><NewExternalIPAddress>{external}</NewExternalIPAddress></r>"),
                )
            } else if let Some(code) = map_error.filter(|_| request.contains("#AddPortMapping\"")) {
                (
                    "500 Internal Server Error",
                    format!("<f><UPnPError><errorCode>{code}</errorCode></UPnPError></f>"),
                )
            } else {
                ("200 OK", "<r/>".to_owned())
            };
            lock(&log).push(request);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (location, seen)
}

#[test]
fn speaks_to_an_igd() {
    let (location, seen) = fake_igd("203.0.114.7", None);
    let igd = choose(gateways_at(&http_agent(), &location)).unwrap();
    igd.map(3453, LEASE).unwrap();
    igd.unmap(3453).unwrap();
    let seen = lock(&seen);
    let add = seen.iter().find(|r| r.contains("#AddPortMapping")).unwrap();
    for part in [
        "<NewExternalPort>3453</NewExternalPort>",
        "<NewInternalPort>3453</NewInternalPort>",
        "<NewProtocol>TCP</NewProtocol>",
        "<NewInternalClient>127.0.0.1</NewInternalClient>",
        "<NewLeaseDuration>3600</NewLeaseDuration>",
    ] {
        assert!(add.contains(part), "{part}");
    }
    assert!(seen.iter().any(|r| r.contains("#DeletePortMapping")));
}

#[test]
fn reports_router_refusals_and_double_nat() {
    for (code, error) in [
        (718, Error::Conflict),
        (725, Error::PermanentOnly),
        (501, Error::Upnp(501)),
    ] {
        let (location, _) = fake_igd("203.0.114.7", Some(code));
        let igd = choose(gateways_at(&http_agent(), &location)).unwrap();
        assert_eq!(igd.map(3453, LEASE), Err(error));
    }
    let (location, _) = fake_igd("100.64.3.4", None);
    let found = choose(gateways_at(&http_agent(), &location));
    assert_eq!(found.err(), Some(Error::DoubleNat));
    assert_eq!(choose(Vec::new()).err(), Some(Error::NoRouter));
}

/// Against the real router: `cargo test -p mandrake-client --lib -- --ignored live_router`.
#[test]
#[ignore = "changes the local router's port forwards"]
fn live_router() {
    let found = search();
    let gateways = found.iter().flat_map(|l| gateways_at(&http_agent(), l));
    let igd = choose(gateways.collect()).unwrap();
    let entry = || {
        igd.call(
            "GetSpecificPortMappingEntry",
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>34531</NewExternalPort>\
             <NewProtocol>TCP</NewProtocol>",
        )
    };
    igd.map(34531, Duration::from_secs(120)).unwrap();
    let client = xml_text(&entry().unwrap(), "NewInternalClient");
    assert_eq!(client, Some(igd.internal.to_string()));
    igd.unmap(34531).unwrap();
    assert!(entry().is_err(), "the forward was still there");
}

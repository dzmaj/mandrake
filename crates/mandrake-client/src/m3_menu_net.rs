use std::path::{Path, PathBuf};
use std::sync::Arc;

use mandrake_common::FourCC;
use mandrake_net::endpoint::Endpoint;
#[cfg(not(target_arch = "wasm32"))]
use mandrake_net::endpoint::HostMode;
use mandrake_net::game_kind::GameKind;
use mandrake_rec::m3::M3MonsterInitializer;
use mandrake_session::m3::{m3_dir_foundation_checksum, m3_installed_net_plugins, m3_string_lines};
use mandrake_session::net::{NetEvent, NetRequest, Networking};
use mandrake_session::net_game::NetLoop;
use mandrake_session::{GameEvent, Request, Session, Text};
use mandrake_tag::TagArchive;
use tracing::{info, warn};

use crate::args::Args;
use crate::clock::Instant;
use crate::m3::map::M3Map;
use crate::m3::net::{M3NetPlay, M3NetWindow};
use crate::net_menu_common::{AsyncConnect, HeldEndpoint, HeldGameWindow, dispatch_menu_request};
#[cfg(not(target_arch = "wasm32"))]
use crate::net_menu_common::{ConnectError, build_host_options, m3_connect_failure_event};

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) const WEB_M3_PATH: &str = "/myth2-ws/m3";

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn m3_web_direct_server(
    cli_metaserver_host: Option<&str>,
    site_address: &str,
) -> Option<Text> {
    let direct_addr = if site_address.contains('/') {
        site_address.to_owned()
    } else {
        format!("{site_address}{WEB_M3_PATH}")
    };
    crate::metaserver::web_direct_server(cli_metaserver_host, &direct_addr)
}

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn m3_web_join_url(
    text: &str,
    on_metaserver: bool,
    bridge_base: Option<&str>,
    cli_metaserver_host: Option<&str>,
    origin: Option<&crate::metaserver::WebOrigin>,
) -> Result<String, String> {
    if on_metaserver {
        let base = bridge_base
            .or(cli_metaserver_host)
            .unwrap_or(crate::metaserver::DEFAULT_WEB_METASERVER_PATH);
        crate::metaserver::web_bridge_game_url(base, origin, text)
    } else if text.contains('/') {
        Ok(text.to_owned())
    } else {
        Ok(format!("{text}{WEB_M3_PATH}"))
    }
}

impl HeldGameWindow for M3NetWindow {
    fn core_mut(&mut self) -> &mut NetLoop {
        self.play.core_mut()
    }

    fn listen_addr(&self) -> Option<std::net::SocketAddr> {
        self.play.endpoint.listen_addr()
    }

    fn poll_in_menu(&mut self) -> Vec<NetEvent> {
        let tick = self.tick();
        self.play.poll(tick);
        self.play.take_session_events()
    }

    fn leave_game(self) {
        self.leave();
    }
}

pub struct M3MenuNet {
    offered: bool,
    announced: bool,
    connecting: Option<AsyncConnect>,
    #[cfg(not(target_arch = "wasm32"))]
    pending_proxy_peers: Vec<crate::net_game::PendingProxyPeer>,
    #[cfg(not(target_arch = "wasm32"))]
    upnp: bool,
    #[cfg(not(target_arch = "wasm32"))]
    active_proxy_dials: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    cli_metaserver_host: Option<String>,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    metaserver_startup_requested: bool,
    #[cfg(target_arch = "wasm32")]
    bridge_base: Option<String>,
    host_port: u16,
    clock: Instant,
    held: HeldEndpoint<M3NetWindow>,
    sync_counter: i32,
    survivors: Vec<M3MonsterInitializer>,
    foundation_checksum: u32,
    game_dir: PathBuf,
    internal: Vec<Vec<u8>>,
    settings_path: Option<PathBuf>,
    archive: Arc<TagArchive>,
    waker: Option<mandrake_net::transport::Waker>,
    barrier_waiting: Option<i32>,
}

impl M3MenuNet {
    pub fn new(
        game_dir: PathBuf,
        archive: impl Into<Arc<TagArchive>>,
        offered: bool,
        settings_path: Option<PathBuf>,
    ) -> Self {
        Self::new_with_metaserver_host(game_dir, archive, offered, settings_path, None)
    }

    pub fn new_with_metaserver_host(
        game_dir: PathBuf,
        archive: impl Into<Arc<TagArchive>>,
        offered: bool,
        settings_path: Option<PathBuf>,
        cli_metaserver_host: Option<String>,
    ) -> Self {
        let archive = archive.into();
        let internal = m3_string_lines(&archive, FourCC(*b"inns"));
        let foundation_checksum = m3_dir_foundation_checksum(&game_dir);
        Self {
            offered,
            announced: false,
            connecting: None,
            #[cfg(not(target_arch = "wasm32"))]
            pending_proxy_peers: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            upnp: false,
            #[cfg(not(target_arch = "wasm32"))]
            active_proxy_dials: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            cli_metaserver_host,
            metaserver_startup_requested: false,
            #[cfg(target_arch = "wasm32")]
            bridge_base: None,
            host_port: mandrake_session::net::DEFAULT_PORT,
            clock: Instant::now(),
            held: HeldEndpoint::None,
            sync_counter: 0,
            survivors: Vec::new(),
            foundation_checksum,
            game_dir,
            internal,
            settings_path,
            archive,
            waker: None,
            barrier_waiting: None,
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn set_bridge_base(&mut self, base: Option<String>) {
        self.bridge_base = base;
    }

    pub fn host_port(&self) -> u16 {
        self.host_port
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_upnp(&mut self, enabled: bool) {
        self.upnp = enabled;
    }

    pub fn set_metaserver_startup_requested(&mut self, requested: bool) {
        self.metaserver_startup_requested = requested;
    }

    pub fn foundation_checksum(&self) -> u32 {
        self.foundation_checksum
    }

    pub fn has_endpoint(&self) -> bool {
        self.held.has_endpoint()
    }

    pub fn listen_addr(&self) -> Option<std::net::SocketAddr> {
        self.held.listen_addr()
    }

    pub fn set_waker(&mut self, waker: Option<mandrake_net::transport::Waker>) {
        self.waker = waker.clone();
        self.held.set_waker(waker);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn can_accept_proxy_peer(&self) -> bool {
        matches!(
            &self.held,
            HeldEndpoint::Lobby(core)
                if core
                    .endpoint
                    .as_host()
                    .is_some_and(|h| h.topology().accepting())
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn start_proxy_peer(&mut self, host: String, port: u16, allow_private: bool) {
        if !self.can_accept_proxy_peer() {
            return;
        }
        match crate::net_game::PendingProxyPeer::start(
            host,
            port,
            allow_private,
            &self.active_proxy_dials,
            crate::net_game::MAX_PENDING_PROXY_PEERS,
            self.waker.clone(),
        ) {
            Ok(peer) => self.pending_proxy_peers.push(peer),
            Err(err) => warn!("m3 net: reverse-connect rejected: {err}"),
        }
    }

    fn poll_proxy_peers(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !self.can_accept_proxy_peer() {
                self.pending_proxy_peers.clear();
                return;
            }
            if self.pending_proxy_peers.is_empty() {
                return;
            }
            let mut still_pending = Vec::new();
            let mut ready = Vec::new();
            for peer in self.pending_proxy_peers.drain(..) {
                match peer.poll() {
                    Some(Ok(conn)) => ready.push((peer.target, conn)),
                    Some(Err(err)) => {
                        warn!("m3 net: reverse-connect to {} failed: {err}", peer.target);
                    }
                    None => still_pending.push(peer),
                }
            }
            self.pending_proxy_peers = still_pending;
            for (target, conn) in ready {
                if let HeldEndpoint::Lobby(core) = &mut self.held
                    && core
                        .endpoint
                        .as_host()
                        .is_some_and(|h| h.topology().accepting())
                {
                    if let Some(id) = core.endpoint.accept_outbound_peer(conn) {
                        info!("m3 net: accepted reverse-connect peer {target} as id {id}");
                    } else {
                        warn!("m3 net: host rejected reverse-connect peer {target}");
                    }
                }
            }
        }
    }

    pub fn step(&mut self, session: &mut Session) {
        let mut events = Vec::new();
        if !self.announced && self.offered {
            self.announced = true;
            if let Some((mapsets, max_teams)) = session.m3().map(|m| m.net_mapsets()) {
                session.set_m3_net_catalog(self.foundation_checksum, mapsets, max_teams);
            } else {
                session.set_m3_net(self.foundation_checksum);
            }
            let settings = match self.settings_path.as_deref() {
                Some(p) if crate::settings::user_net_profile_path().as_deref() == Some(p) => {
                    crate::settings::load_user_m3_net_settings().ok()
                }
                Some(p) => crate::settings::load_m3_net_settings(p).ok(),
                None => None,
            }
            .unwrap_or_else(crate::settings::net_defaults);
            self.host_port = settings.port;
            let plugins = m3_installed_net_plugins(&self.game_dir);
            info!(
                "m3 net: networking offered (checksum {:#010x}, {} plugins, player {:?})",
                self.foundation_checksum,
                plugins.len(),
                settings.name.to_plain_utf8()
            );
            events.push(NetEvent::Available(Box::new(Networking {
                settings,
                plugins,
                foundation_checksum: self.foundation_checksum,
                allow_downloads: false,
                #[cfg(target_arch = "wasm32")]
                server: if self.metaserver_startup_requested {
                    None
                } else {
                    m3_web_direct_server(
                        self.cli_metaserver_host.as_deref(),
                        &crate::web::site_address(),
                    )
                },
                #[cfg(not(target_arch = "wasm32"))]
                server: None,
            })));
        }
        if let Some(answer) = self.connecting.as_mut().and_then(AsyncConnect::poll) {
            self.connecting = None;
            #[cfg(not(target_arch = "wasm32"))]
            match answer {
                Ok(mut endpoint) => {
                    info!(
                        "m3 net: connected in {} ms",
                        self.clock.elapsed().as_millis()
                    );
                    endpoint.set_internal_messages(self.internal.clone());
                    if let Some(waker) = &self.waker {
                        endpoint.set_waker(Some(waker.clone()));
                    }
                    self.held = HeldEndpoint::Lobby(Box::new(self.new_loop(endpoint)));
                }
                Err(ConnectError::Unresolved(e)) => {
                    warn!("m3 net: {e}");
                    events.push(NetEvent::Unresolved);
                }
                Err(ConnectError::Connect(e)) => {
                    warn!("m3 net: connect failed: {e}");
                    events.push(m3_connect_failure_event(&e));
                }
            }
            #[cfg(target_arch = "wasm32")]
            match answer {
                Ok(mut endpoint) => {
                    info!(
                        "m3 net: connected in {} ms",
                        self.clock.elapsed().as_millis()
                    );
                    endpoint.set_internal_messages(self.internal.clone());
                    if let Some(waker) = &self.waker {
                        endpoint.set_waker(Some(waker.clone()));
                    }
                    self.held = HeldEndpoint::Lobby(Box::new(self.new_loop(endpoint)));
                }
                Err(e) => {
                    warn!("m3 net: connect failed: {e}");
                    events.push(NetEvent::TimedOut);
                }
            }
        }
        self.poll_proxy_peers();
        events.extend(self.poll());
        for e in events {
            session.game_event(GameEvent::Net(e));
        }
    }

    pub fn poll(&mut self) -> Vec<NetEvent> {
        self.held
            .poll("m3 net: host: ", Some(&mut self.barrier_waiting), None)
    }

    fn new_loop(&self, endpoint: Endpoint) -> NetLoop {
        let clock = self.clock;
        NetLoop::new(endpoint, Box::new(move || clock.elapsed()), "m3-net")
    }

    pub fn perform(
        &mut self,
        request: Request,
        game: Option<&mut M3NetWindow>,
        on_metaserver: bool,
    ) -> Vec<NetEvent> {
        let mut out = Vec::new();
        let request = match request {
            Request::SaveNetPlayer(settings) => {
                self.host_port = settings.port;
                if let Some(path) = &self.settings_path {
                    let result = if crate::settings::user_net_profile_path().as_deref()
                        == Some(path.as_path())
                    {
                        crate::settings::save_user_m3_net_settings(&settings, Some(&self.game_dir))
                    } else if crate::settings::is_net_profile_path(path) {
                        crate::settings::save_m3_net_settings_to_profile(
                            path,
                            &settings,
                            Some(&self.game_dir),
                        )
                    } else {
                        crate::settings::save_m3_net_settings(path, &settings)
                    };
                    if let Err(e) = result {
                        warn!(
                            "settings: {}: Myth III net player wasn't saved: {e}",
                            path.display()
                        );
                    }
                }
                return out;
            }
            Request::Net(NetRequest::Join { address, request }) => {
                let text = String::from_utf8_lossy(&address.0).trim().to_owned();
                self.leave();
                #[cfg(not(target_arch = "wasm32"))]
                self.pending_proxy_peers.clear();
                self.clock = Instant::now();
                #[cfg(target_arch = "wasm32")]
                {
                    let origin = crate::web::site_origin();
                    let connecting = m3_web_join_url(
                        &text,
                        on_metaserver,
                        self.bridge_base.as_deref(),
                        self.cli_metaserver_host.as_deref(),
                        origin.as_ref(),
                    )
                    .and_then(|url| {
                        let res = if on_metaserver {
                            AsyncConnect::start_metaserver_as(GameKind::Myth3, &url, *request, None)
                        } else {
                            AsyncConnect::start_as(GameKind::Myth3, &url, *request)
                        };
                        res.map_err(|e| format!("{url}: {e}"))
                    });
                    match connecting {
                        Ok(c) => self.connecting = Some(c),
                        Err(e) => {
                            warn!("m3 net: {e}");
                            out.push(NetEvent::TimedOut);
                        }
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.connecting = Some(AsyncConnect::start_with_greeting(
                        GameKind::Myth3,
                        text,
                        *request,
                        self.waker.clone(),
                        "m3 net",
                        !on_metaserver,
                    ));
                }
                return out;
            }
            #[cfg(target_arch = "wasm32")]
            Request::Net(NetRequest::Host { .. }) => {
                self.connecting = None;
                self.leave();
                out.push(NetEvent::HostFailed(Text(
                    b"Hosting directly is not supported in the browser; join a dedicated server."
                        .to_vec(),
                )));
                return out;
            }
            #[cfg(not(target_arch = "wasm32"))]
            Request::Net(NetRequest::Host {
                port,
                password,
                player,
                description,
            }) => {
                self.leave();
                self.pending_proxy_peers.clear();
                let options = build_host_options(*player, password.0, *description);
                let mode = if on_metaserver {
                    HostMode::METASERVER.with_kind(GameKind::Myth3)
                } else {
                    HostMode::LAN.with_kind(GameKind::Myth3)
                };
                self.clock = Instant::now();
                match Endpoint::host_with_mode(port, options, mode, 0) {
                    Ok(mut endpoint) => {
                        info!("m3 net: hosting on {:?}", endpoint.listen_addr());
                        crate::port_forward::attach(&mut endpoint, self.upnp);
                        endpoint.set_internal_messages(self.internal.clone());
                        if let Some(waker) = &self.waker {
                            endpoint.set_waker(Some(waker.clone()));
                        }
                        self.held = HeldEndpoint::Lobby(Box::new(self.new_loop(endpoint)));
                        out.push(NetEvent::Listening);
                    }
                    Err(e) => {
                        warn!("m3 net: listening on port {port}: {e}");
                        out.push(NetEvent::HostFailed(Text(e.to_string().into_bytes())));
                    }
                }
                return out;
            }
            Request::Net(NetRequest::Leave) => {
                self.connecting = None;
                #[cfg(not(target_arch = "wasm32"))]
                self.pending_proxy_peers.clear();
                self.leave();
                return out;
            }
            Request::Net(NetRequest::Standings) => {
                out.push(NetEvent::Standings(Box::default()));
                return out;
            }
            Request::Net(NetRequest::ReloadPlugins) => {
                let plugins = m3_installed_net_plugins(&self.game_dir);
                out.push(NetEvent::Plugins(plugins));
                return out;
            }
            Request::DescribeNetGame(mut game) => {
                mandrake_session::m3::describe_net_game(&self.archive, &mut game);
                out.push(NetEvent::GameDescribed(game));
                return out;
            }
            Request::Net(NetRequest::TradeUnits(counts)) => {
                match game {
                    Some(w) => w.trade_units(&counts),
                    None => warn!("m3 net: TradeUnits {counts:?} with no active map"),
                }
                return out;
            }
            r @ (Request::Net(_) | Request::NetChatTo(..)) => r,
            other => {
                tracing::debug!(?other, "m3 net: ignored non-network request");
                return out;
            }
        };
        let core = match game {
            Some(w) => w.play.core_mut(),
            None => match self.held.core_mut() {
                Some(core) => core,
                None => {
                    warn!("m3 net: {request:?} with no endpoint");
                    return out;
                }
            },
        };
        dispatch_menu_request(core, request, true, "m3 net");
        out
    }

    pub fn take_game_sim(
        &mut self,
        args: &Args,
        game_dir: &Path,
    ) -> anyhow::Result<(Box<M3NetWindow>, mandrake_m3_sim::M3Sim)> {
        self.take_game(args, game_dir)
            .map(|(w, _map, sim)| (w, sim))
    }

    pub(crate) fn take_game(
        &mut self,
        args: &Args,
        game_dir: &Path,
    ) -> anyhow::Result<(Box<M3NetWindow>, M3Map, mandrake_m3_sim::M3Sim)> {
        #[cfg(not(target_arch = "wasm32"))]
        self.pending_proxy_peers.clear();
        match std::mem::replace(&mut self.held, HeldEndpoint::None) {
            HeldEndpoint::Lobby(core) => {
                let mut play = match M3NetPlay::try_from_loop(
                    *core,
                    self.sync_counter,
                    self.survivors.clone(),
                ) {
                    Ok(play) => play,
                    Err((core, err)) => {
                        self.held = HeldEndpoint::Lobby(core);
                        return Err(err);
                    }
                };
                play.forward_to_session();
                if let Some(waker) = &self.waker {
                    play.set_waker(Some(waker.clone()));
                }
                info!(
                    "m3 net: game starts: net id {}, local player {} of {}, seed {:#x}, map {}",
                    play.local_id,
                    play.header.local_player,
                    play.header.players.len(),
                    play.header.initial_seed,
                    play.header.mesh_tag_id
                );
                let mut window = Box::new(M3NetWindow::new(args, play, self.clock));
                match window.load(game_dir) {
                    Ok((map, sim)) => Ok((window, map, sim)),
                    Err(err) => {
                        self.held = HeldEndpoint::Game(window);
                        Err(err)
                    }
                }
            }
            HeldEndpoint::Game(mut window) => {
                info!("m3 net: starting next map on existing endpoint");
                match window.next_map(game_dir) {
                    Ok((map, sim)) => Ok((window, map, sim)),
                    Err(err) => {
                        self.held = HeldEndpoint::Game(window);
                        Err(err)
                    }
                }
            }
            HeldEndpoint::None => anyhow::bail!("m3 net: game started with no endpoint"),
        }
    }

    pub fn hold(&mut self, window: Box<M3NetWindow>) {
        self.sync_counter = window.play.net.sync_counter();
        self.survivors = window.play.survivors().to_vec();
        self.held = HeldEndpoint::Game(window);
    }

    pub fn leave(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        self.pending_proxy_peers.clear();
        self.barrier_waiting = None;
        self.held.leave("m3 net");
    }
}

#[cfg(test)]
mod web_url_tests {
    use super::*;
    use crate::metaserver::WebOrigin;

    #[test]
    fn m3_web_direct_server_respects_metaserver_mode() {
        assert_eq!(
            m3_web_direct_server(None, "play.example.com"),
            Some(Text(b"play.example.com/myth2-ws/m3".to_vec()))
        );
        assert_eq!(
            m3_web_direct_server(Some("  "), "play.example.com"),
            Some(Text(b"play.example.com/myth2-ws/m3".to_vec()))
        );
        assert_eq!(
            m3_web_direct_server(None, "play.example.com/custom/m3"),
            Some(Text(b"play.example.com/custom/m3".to_vec()))
        );
        assert_eq!(
            m3_web_direct_server(Some("/metaserver-ws"), "play.example.com"),
            None
        );
    }

    #[test]
    fn m3_web_join_url_routes_direct_and_metaserver_joins() {
        let https = WebOrigin::from_location("https:", "play.example.com");
        let http = WebOrigin::from_location("http:", "127.0.0.1:8080");

        assert_eq!(
            m3_web_join_url("play.example.com", false, None, None, Some(&https)).unwrap(),
            "play.example.com/myth2-ws/m3"
        );
        assert_eq!(
            m3_web_join_url(
                "203.0.113.10:3453",
                true,
                Some("wss://bridge.example.com/metaserver-ws"),
                Some("/ignored"),
                Some(&https),
            )
            .unwrap(),
            "wss://bridge.example.com/metaserver-ws/game?target=203.0.113.10%3A3453"
        );
        assert_eq!(
            m3_web_join_url(
                "127.0.0.1:3453",
                true,
                None,
                Some("/m3-meta-ws"),
                Some(&http),
            )
            .unwrap(),
            "ws://127.0.0.1:8080/m3-meta-ws/game?target=127.0.0.1%3A3453"
        );
        assert!(m3_web_join_url("", true, None, None, Some(&https)).is_err());
    }
}

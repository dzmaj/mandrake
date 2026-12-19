use std::path::{Path, PathBuf};

use mandrake_net::endpoint::Endpoint;
#[cfg(not(target_arch = "wasm32"))]
use mandrake_net::endpoint::HostMode;
use mandrake_net::game_kind::GameKind;
use mandrake_net::tfl::TflWireMode;
use mandrake_session::net::{NetEvent, NetRequest, Networking};
use mandrake_session::net_game::NetLoop;
use mandrake_session::{GameEvent, Request, Session, Text};
use tracing::{info, warn};

use super::{TflNetPlay, TflNetWindow};
use crate::args::Args;
use crate::clock::Instant;
use crate::net_menu_common::{
    AsyncConnect, HeldEndpoint, HeldGameWindow, TFL_CONNECT_FAILED, dispatch_menu_request,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::net_menu_common::{ConnectError, build_host_options};

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) const WEB_TFL_PATH: &str = "/myth2-ws/tfl";

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn tfl_web_direct_server(
    cli_metaserver_host: Option<&str>,
    site_address: &str,
) -> Option<Text> {
    let direct_addr = if site_address.contains('/') {
        site_address.to_owned()
    } else {
        format!("{site_address}{WEB_TFL_PATH}")
    };
    crate::metaserver::web_direct_server(cli_metaserver_host, &direct_addr)
}

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn tfl_web_join_url(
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
        Ok(format!("{text}{WEB_TFL_PATH}"))
    }
}

impl HeldGameWindow for TflNetWindow {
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

pub(crate) struct TflMenuNet {
    offered: bool,
    announced: bool,
    connecting: Option<AsyncConnect>,
    #[cfg(not(target_arch = "wasm32"))]
    pending_proxy_peers: Vec<crate::net_game::PendingProxyPeer>,
    #[cfg(not(target_arch = "wasm32"))]
    upnp: bool,
    #[cfg(not(target_arch = "wasm32"))]
    active_proxy_dials: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    cli_metaserver_host: Option<String>,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    metaserver_startup_requested: bool,
    #[cfg(target_arch = "wasm32")]
    bridge_base: Option<String>,
    waker: Option<mandrake_net::transport::Waker>,
    host_port: u16,
    host_game_name: mandrake_session::Text,
    clock: Instant,
    held: HeldEndpoint<TflNetWindow>,
    sync_counter: i32,
    survivors: Vec<mandrake_tfl_sim::MonsterInitializer>,
    carry_serial: u32,
    internal: Vec<Vec<u8>>,
    settings_path: Option<PathBuf>,
    game_dir: Option<PathBuf>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    tfl_wire: TflWireMode,
    base_archive: Option<std::sync::Arc<mandrake_tag::TagArchive>>,
    archive: std::sync::Arc<mandrake_tag::TagArchive>,
    #[cfg(all(test, feature = "slow-tests"))]
    join_answer_timeout_ms: Option<u64>,
}

impl TflMenuNet {
    #[cfg(all(test, feature = "slow-tests"))]
    pub(crate) fn new(
        archive: impl Into<std::sync::Arc<mandrake_tag::TagArchive>>,
        offered: bool,
        settings_path: Option<PathBuf>,
    ) -> Self {
        Self::new_with_options(
            archive,
            offered,
            settings_path,
            None,
            TflWireMode::Mandrake,
            None,
        )
    }

    pub(crate) fn new_with_options(
        archive: impl Into<std::sync::Arc<mandrake_tag::TagArchive>>,
        offered: bool,
        settings_path: Option<PathBuf>,
        game_dir: Option<PathBuf>,
        tfl_wire: TflWireMode,
        cli_metaserver_host: Option<String>,
    ) -> Self {
        let archive = archive.into();
        let id = mandrake_common::FourCC(*b"inns");
        let internal = mandrake_session::tfl::tfl_tag(&archive, b"stli", id)
            .and_then(|(v, d)| mandrake_tag::tfl::menus::TflStringList::from_tag(id, v, &d).ok())
            .map(|l| l.strings)
            .unwrap_or_default();
        Self {
            offered,
            announced: false,
            connecting: None,
            #[cfg(not(target_arch = "wasm32"))]
            pending_proxy_peers: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            upnp: false,
            #[cfg(not(target_arch = "wasm32"))]
            active_proxy_dials: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            cli_metaserver_host,
            metaserver_startup_requested: false,
            #[cfg(target_arch = "wasm32")]
            bridge_base: None,
            waker: None,
            host_port: mandrake_session::net::DEFAULT_PORT,
            host_game_name: mandrake_session::Text::default(),
            clock: Instant::now(),
            held: HeldEndpoint::None,
            sync_counter: 0,
            survivors: Vec::new(),
            carry_serial: 0,
            internal,
            settings_path,
            game_dir,
            tfl_wire,
            base_archive: None,
            archive,
            #[cfg(all(test, feature = "slow-tests"))]
            join_answer_timeout_ms: None,
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn set_bridge_base(&mut self, base: Option<String>) {
        self.bridge_base = base;
    }

    pub(crate) fn set_base_archive(&mut self, base: std::sync::Arc<mandrake_tag::TagArchive>) {
        self.base_archive = Some(base);
    }

    pub(crate) fn set_waker(&mut self, waker: Option<mandrake_net::transport::Waker>) {
        self.waker = waker.clone();
        self.held.set_waker(waker);
    }

    pub(crate) fn host_port(&self) -> u16 {
        self.host_port
    }

    pub(crate) fn host_game_name(&self) -> &mandrake_session::Text {
        &self.host_game_name
    }

    pub(crate) fn set_host_defaults(&mut self, port: u16, game_name: mandrake_session::Text) {
        self.host_port = port;
        self.host_game_name = game_name;
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_upnp(&mut self, enabled: bool) {
        self.upnp = enabled;
    }

    pub(crate) fn set_metaserver_startup_requested(&mut self, requested: bool) {
        self.metaserver_startup_requested = requested;
    }

    pub(crate) fn active_archive(&self) -> &std::sync::Arc<mandrake_tag::TagArchive> {
        &self.archive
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
    pub(crate) fn start_proxy_peer(&mut self, host: String, port: u16, allow_private: bool) {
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
            Err(err) => warn!("TFL net: reverse-connect rejected: {err}"),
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
                        warn!("TFL net: reverse-connect to {} failed: {err}", peer.target);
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
                        info!("TFL net: accepted reverse-connect peer {target} as id {id}");
                    } else {
                        warn!("TFL net: host rejected reverse-connect peer {target}");
                    }
                }
            }
        }
    }

    fn take_solo_survivors(&mut self, session: &Session) {
        let serial = session.tfl_carry_serial();
        if serial == self.carry_serial {
            return;
        }
        self.carry_serial = serial;
        self.survivors = session
            .tfl_carry()
            .and_then(|c| c.as_any().downcast_ref::<crate::tfl_live::TflCarry>())
            .map(|c| c.veterans.clone())
            .unwrap_or_default();
        info!(
            "TFL net: {} survivors of the last solo game for the next network film",
            self.survivors.len()
        );
    }

    pub(crate) fn step(&mut self, session: &mut Session) {
        self.take_solo_survivors(session);
        let mut events = Vec::new();
        if !self.announced && self.offered {
            self.announced = true;
            let settings = match self.settings_path.as_deref() {
                Some(p) if crate::settings::user_net_profile_path().as_deref() == Some(p) => {
                    crate::settings::load_user_tfl_net_settings().ok()
                }
                Some(p) => crate::settings::load_tfl_net_settings(p).ok(),
                None => None,
            }
            .unwrap_or_else(crate::settings::net_defaults);
            self.host_port = settings.port;
            self.host_game_name = crate::metaserver::default_metaserver_game_name(&settings);
            info!(
                "TFL net: networking offered, the player {:?} from [net.tfl]",
                settings.name.to_plain_utf8()
            );
            events.push(NetEvent::Available(Box::new(Networking {
                settings,
                plugins: Vec::new(),
                foundation_checksum: 0,
                allow_downloads: false,
                #[cfg(target_arch = "wasm32")]
                server: if self.metaserver_startup_requested {
                    None
                } else {
                    tfl_web_direct_server(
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
                        "TFL net: connected in {} ms",
                        self.clock.elapsed().as_millis()
                    );
                    endpoint.set_waker(self.waker.clone());
                    endpoint.set_internal_messages(self.internal.clone());
                    #[cfg(all(test, feature = "slow-tests"))]
                    if let Some(ms) = self.join_answer_timeout_ms {
                        endpoint.joiner_mut().set_join_answer_timeout_ms(ms);
                    }
                    self.held = HeldEndpoint::Lobby(Box::new(self.new_loop(endpoint)));
                }
                Err(ConnectError::Unresolved(e)) => {
                    warn!("TFL net: {e}");
                    events.push(NetEvent::Unresolved);
                }
                Err(ConnectError::Connect(e)) => {
                    warn!("TFL net: the connect: {e}");
                    events.push(NetEvent::Unreachable {
                        error: TFL_CONNECT_FAILED,
                    });
                }
            }
            #[cfg(target_arch = "wasm32")]
            match answer {
                Ok(mut endpoint) => {
                    info!(
                        "TFL net: connected in {} ms",
                        self.clock.elapsed().as_millis()
                    );
                    endpoint.set_internal_messages(self.internal.clone());
                    self.held = HeldEndpoint::Lobby(Box::new(self.new_loop(endpoint)));
                }
                Err(e) => {
                    warn!("TFL net: the connect: {e}");
                    events.push(NetEvent::Unreachable {
                        error: TFL_CONNECT_FAILED,
                    });
                }
            }
        }
        self.poll_proxy_peers();
        events.extend(self.poll());
        for e in events {
            session.game_event(GameEvent::Net(e));
        }
    }

    fn poll(&mut self) -> Vec<NetEvent> {
        self.held.poll("TFL net: host: ", None, Some("TFL net"))
    }

    fn new_loop(&self, endpoint: Endpoint) -> NetLoop {
        let clock = self.clock;
        NetLoop::new(endpoint, Box::new(move || clock.elapsed()), "net")
    }

    pub(crate) fn perform(
        &mut self,
        request: Request,
        game: Option<&mut TflNetWindow>,
        on_metaserver: bool,
    ) -> Vec<NetEvent> {
        let mut out = Vec::new();
        let request = match request {
            Request::SaveNetPlayer(settings) => {
                self.host_port = settings.port;
                self.host_game_name = crate::metaserver::default_metaserver_game_name(&settings);
                if let Some(path) = &self.settings_path {
                    let result = if crate::settings::user_net_profile_path().as_deref()
                        == Some(path.as_path())
                    {
                        crate::settings::save_user_tfl_net_settings(
                            &settings,
                            self.game_dir.as_deref(),
                        )
                    } else if crate::settings::is_net_profile_path(path) {
                        crate::settings::save_tfl_net_settings_to_profile(
                            path,
                            &settings,
                            self.game_dir.as_deref(),
                        )
                    } else {
                        crate::settings::save_tfl_net_settings(path, &settings)
                    };
                    if let Err(e) = result {
                        warn!(
                            "settings: {}: the TFL player wasn't saved: {e}",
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
                    let connecting = tfl_web_join_url(
                        &text,
                        on_metaserver,
                        self.bridge_base.as_deref(),
                        self.cli_metaserver_host.as_deref(),
                        origin.as_ref(),
                    )
                    .and_then(|url| {
                        let res = if on_metaserver {
                            AsyncConnect::start_metaserver_as(GameKind::Tfl, &url, *request, None)
                        } else {
                            AsyncConnect::start_as(GameKind::Tfl, &url, *request)
                        };
                        res.map_err(|e| format!("{url}: {e}"))
                    });
                    match connecting {
                        Ok(c) => self.connecting = Some(c),
                        Err(e) => {
                            warn!("TFL net: {e}");
                            out.push(NetEvent::Unreachable {
                                error: TFL_CONNECT_FAILED,
                            });
                        }
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.connecting = Some(AsyncConnect::start_with_greeting(
                        GameKind::Tfl,
                        text,
                        *request,
                        self.waker.clone(),
                        "TFL net",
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
                    HostMode::tfl_metaserver(self.tfl_wire)
                } else {
                    HostMode::tfl(self.tfl_wire)
                };
                self.clock = Instant::now();
                match Endpoint::host_with_mode(port, options, mode, 0) {
                    Ok(mut endpoint) => {
                        info!("TFL net: hosting on {:?}", endpoint.listen_addr());
                        crate::port_forward::attach(&mut endpoint, self.upnp);
                        endpoint.set_waker(self.waker.clone());
                        endpoint.set_internal_messages(self.internal.clone());
                        self.held = HeldEndpoint::Lobby(Box::new(self.new_loop(endpoint)));
                        out.push(NetEvent::Listening);
                    }
                    Err(e) => {
                        warn!("TFL net: listening on port {port}: {e}");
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
            Request::Net(NetRequest::ReloadPlugins) | Request::ReloadPlugins => {
                out.push(NetEvent::Plugins(Vec::new()));
                return out;
            }
            Request::Net(NetRequest::SwitchTflPlugin(checksum)) => {
                if let Some(dir) = &self.game_dir {
                    match super::resolve_plugin_path(dir, checksum) {
                        Some(path) => {
                            match mandrake_tag::tag_files::open_tfl_tags_with_plugin(
                                dir,
                                Some(&path),
                            ) {
                                Ok(archive) => {
                                    if self.base_archive.is_none() {
                                        self.base_archive =
                                            Some(std::sync::Arc::clone(&self.archive));
                                    }
                                    self.archive = std::sync::Arc::new(archive);
                                    info!(
                                        "TFL net: switched active external plugin to {} ({checksum:08x})",
                                        path.display()
                                    );
                                }
                                Err(e) => warn!(
                                    "TFL net: failed to open external plugin {}: {e}",
                                    path.display()
                                ),
                            }
                        }
                        None => {
                            if let Some(base) = self.base_archive.take() {
                                self.archive = base;
                            }
                        }
                    }
                }
                return out;
            }
            Request::DescribeNetGame(mut game) => {
                mandrake_session::tfl::describe_net_game(&self.archive, &mut game);
                out.push(NetEvent::GameDescribed(game));
                return out;
            }
            Request::Net(NetRequest::TradeUnits(counts)) => {
                match game {
                    Some(w) => w.trade_units(&counts),
                    None => warn!("TFL net: untr's trade {counts:?} with no map"),
                }
                return out;
            }
            r @ (Request::Net(_) | Request::NetChatTo(..)) => r,
            other => {
                tracing::debug!(?other, "TFL net: not a network request");
                return out;
            }
        };
        let core = match game {
            Some(w) => w.play.core_mut(),
            None => match self.held.core_mut() {
                Some(core) => core,
                None => {
                    warn!("TFL net: {request:?} with no game");
                    return out;
                }
            },
        };
        dispatch_menu_request(core, request, false, "TFL net");
        out
    }

    pub(crate) fn take_game(
        &mut self,
        args: &Args,
        game_dir: &Path,
    ) -> anyhow::Result<(
        Box<TflNetWindow>,
        crate::tfl_map::TflMap,
        Option<crate::tfl_game::TflReplay>,
    )> {
        #[cfg(not(target_arch = "wasm32"))]
        self.pending_proxy_peers.clear();
        match std::mem::replace(&mut self.held, HeldEndpoint::None) {
            HeldEndpoint::Lobby(core) => {
                let mut play = match TflNetPlay::try_from_loop(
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
                info!(
                    "TFL net: the game starts: net id {}, local player {} of {}, seed {:#x}, map {}",
                    play.local_id,
                    play.new_game.local_player,
                    play.new_game.players.len(),
                    play.new_game.parameters.seed,
                    play.new_game.parameters.mesh
                );
                let mut window = Box::new(TflNetWindow::new(args, play, self.clock));
                match window.load(game_dir) {
                    Ok((map, replay)) => Ok((window, map, replay)),
                    Err(err) => {
                        self.held = HeldEndpoint::Game(window);
                        Err(err)
                    }
                }
            }
            HeldEndpoint::Game(mut window) => {
                info!("TFL net: endi's Restart: the next map");
                match window.next_map(game_dir) {
                    Ok((map, replay)) => Ok((window, map, replay)),
                    Err(err) => {
                        self.held = HeldEndpoint::Game(window);
                        Err(err)
                    }
                }
            }
            HeldEndpoint::None => anyhow::bail!("TFL net: a game started with no endpoint"),
        }
    }

    pub(crate) fn hold(&mut self, window: Box<TflNetWindow>) {
        self.sync_counter = window.play.net.sync_counter();
        self.survivors = window.play.survivors().to_vec();
        self.held = HeldEndpoint::Game(window);
    }

    #[cfg(all(test, feature = "slow-tests"))]
    pub(crate) fn has_endpoint(&self) -> bool {
        self.held.has_endpoint()
    }

    #[cfg(all(test, feature = "slow-tests"))]
    pub(crate) fn set_join_answer_timeout_ms(&mut self, ms: u64) {
        self.join_answer_timeout_ms = Some(ms);
        if let Some(core) = self.held.core_mut() {
            core.endpoint.joiner_mut().set_join_answer_timeout_ms(ms);
        }
    }

    pub(crate) fn leave(&mut self) {
        self.held.leave("TFL net");
    }
}

pub(crate) fn pump(
    session: &mut Session,
    progress: Option<&crate::tfl_menu::ProgressFile>,
    net: &mut TflMenuNet,
    mut game: Option<&mut TflNetWindow>,
) -> Option<crate::tfl_menu::TflLaunch> {
    let mut launch = None;
    for _ in 0..16 {
        let (l, others) = crate::tfl_menu::take_launch_and_others(session, progress);
        launch = l.or(launch);
        if others.is_empty() {
            break;
        }
        for request in others {
            let on_metaserver = session.active_game_is_metaserver();
            for event in net.perform(request, game.as_deref_mut(), on_metaserver) {
                session.game_event(GameEvent::Net(event));
            }
        }
    }
    launch
}

#[cfg(test)]
mod web_url_tests {
    use super::*;
    use crate::metaserver::WebOrigin;

    #[test]
    fn tfl_web_direct_server_respects_metaserver_mode() {
        assert_eq!(
            tfl_web_direct_server(None, "play.example.com"),
            Some(Text(b"play.example.com/myth2-ws/tfl".to_vec()))
        );
        assert_eq!(
            tfl_web_direct_server(Some("  "), "play.example.com"),
            Some(Text(b"play.example.com/myth2-ws/tfl".to_vec()))
        );
        assert_eq!(
            tfl_web_direct_server(None, "play.example.com/custom/tfl"),
            Some(Text(b"play.example.com/custom/tfl".to_vec()))
        );
        assert_eq!(
            tfl_web_direct_server(Some("/metaserver-ws"), "play.example.com"),
            None
        );
        assert_eq!(
            tfl_web_direct_server(
                Some("wss://play.example.com/metaserver-ws"),
                "play.example.com"
            ),
            None
        );
    }

    #[test]
    fn tfl_web_join_url_routes_direct_and_metaserver_joins() {
        let https = WebOrigin::from_location("https:", "play.example.com");
        let http = WebOrigin::from_location("http:", "127.0.0.1:8080");

        assert_eq!(
            tfl_web_join_url("play.example.com", false, None, None, Some(&https)).unwrap(),
            "play.example.com/myth2-ws/tfl"
        );
        assert_eq!(
            tfl_web_join_url(
                "play.example.com/custom-ws",
                false,
                None,
                None,
                Some(&https)
            )
            .unwrap(),
            "play.example.com/custom-ws"
        );
        assert_eq!(
            tfl_web_join_url(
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
            tfl_web_join_url(
                "127.0.0.1:3453",
                true,
                None,
                Some("/tfl-meta-ws"),
                Some(&http),
            )
            .unwrap(),
            "ws://127.0.0.1:8080/tfl-meta-ws/game?target=127.0.0.1%3A3453"
        );
        assert_eq!(
            tfl_web_join_url("127.0.0.1:3453", true, None, None, Some(&https)).unwrap(),
            "wss://play.example.com/metaserver-ws/game?target=127.0.0.1%3A3453"
        );
        assert!(tfl_web_join_url("", true, None, None, Some(&https)).is_err());
    }
}

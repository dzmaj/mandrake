use crate::clock::Instant;
use std::net::{SocketAddr, ToSocketAddrs};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc;
use std::time::Duration;

use mandrake_net::endpoint::{Endpoint, Event, HostEvent, HostMode, HostOptions};
use mandrake_net::game_description::GameDescription;
use mandrake_net::game_kind::GameKind;
use mandrake_net::lobby::{BarrierKind, code};
use mandrake_net::player_data::JoinRequest;
use mandrake_rec::CommandPacket;
use mandrake_rec::writer::NewGameData;
use mandrake_sim::Simulation;
use mandrake_sim::net_game::NetRole;
use tracing::{info, warn};

use crate::args::Args;

#[path = "net_game_download.rs"]
pub(crate) mod download;
#[path = "net_game_orders.rs"]
mod orders;
#[path = "net_game_save.rs"]
pub(crate) mod save;
use crate::game_speed::{GameMode, GameSpeed, NORMAL_INDEX, NetGate};
use mandrake_session::net_game::PollClock;

const LOBBY_LOG: Duration = Duration::from_secs(1);
pub(crate) const NETWORKING_STRINGS: mandrake_common::FourCC = mandrake_common::FourCC(*b"inmn");
pub(crate) const STRING_PLAYER_LEFT: usize = 7;
pub(crate) const INTERNAL_STRINGS: mandrake_common::FourCC = mandrake_common::FourCC(*b"inns");
pub(crate) const STRING_HOST_LOST: usize = 20;
pub(crate) const CATCH_UP_TICKS: u32 = 30;
const READY_AFTER: Duration = Duration::from_millis(250);
const HOST_POSTGAME: Duration = Duration::from_secs(2);

pub(crate) fn join_request_for(args: &Args, kind: GameKind) -> JoinRequest {
    let game_dir = (kind == GameKind::Myth2)
        .then(|| args.archive.parent().and_then(std::path::Path::parent))
        .flatten();
    let persist = crate::conf::persist_imported_profile(args.conf.as_deref(), args.is_headless());
    let loaded = match kind {
        GameKind::Myth2 => crate::settings::load_user_net_settings_with_persist(game_dir, persist),
        GameKind::Tfl => crate::settings::load_user_tfl_net_settings(),
        GameKind::Myth3 => crate::settings::load_user_m3_net_settings(),
    };
    let mut settings = match loaded {
        Ok(s) => s,
        Err(e) => {
            warn!("settings: {e}; the net table is ignored");
            crate::settings::net_defaults()
        }
    };
    if let Some(name) = &args.net_name {
        settings.set_name(&mandrake_session::Text(name.as_bytes().to_vec()));
    }
    JoinRequest {
        name: settings.name_text().0,
        password: args
            .net_password
            .as_ref()
            .map(|p| p.as_bytes().to_vec())
            .unwrap_or_default(),
        player: settings.player_data(),
    }
}

pub(crate) fn resolve(address: &str) -> anyhow::Result<SocketAddr> {
    address
        .to_socket_addrs()
        .map_err(|e| anyhow::anyhow!("{address}: {e}"))?
        .next()
        .ok_or_else(|| anyhow::anyhow!("{address}: no address"))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct Connecting {
    result: mpsc::Receiver<std::io::Result<Endpoint>>,
    pub(crate) host_name: String,
}

#[cfg(not(target_arch = "wasm32"))]
impl Connecting {
    pub(crate) fn resolve_and_start(address: String, request: JoinRequest, now_ms: u64) -> Self {
        let (send, result) = mpsc::channel();
        let host_name = download::host_of(&address).to_string();
        std::thread::spawn(move || {
            let joined = resolve(&address)
                .map_err(std::io::Error::other)
                .and_then(|host| {
                    info!("net: connecting to {host}");
                    Endpoint::join(host, request, now_ms)
                });
            let _ = send.send(joined);
        });
        Self { result, host_name }
    }

    pub(crate) fn resolve_and_start_metaserver(
        address: String,
        request: JoinRequest,
        expected_foundation_checksum: Option<u32>,
        now_ms: u64,
    ) -> Self {
        let (send, result) = mpsc::channel();
        let host_name = download::host_of(&address).to_string();
        std::thread::spawn(move || {
            let joined = resolve(&address)
                .map_err(std::io::Error::other)
                .and_then(|host| {
                    info!("net: connecting (metaserver) to {host}");
                    Endpoint::join_metaserver(host, request, expected_foundation_checksum, now_ms)
                });
            let _ = send.send(joined);
        });
        Self { result, host_name }
    }

    pub(crate) fn poll(&self) -> Option<std::io::Result<Endpoint>> {
        match self.result.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(std::io::Error::other(
                "the connect's thread ended with no answer",
            ))),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) const MAX_PENDING_PROXY_PEERS: usize = 8;

#[cfg(not(target_arch = "wasm32"))]
const MAX_PROXY_DIAL_ADDRS: usize = 4;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn proxy_target_allowed(ip: std::net::IpAddr, allow_private: bool) -> bool {
    allow_private || !mandrake_net::is_private_or_special_ip(ip)
}

#[cfg(not(target_arch = "wasm32"))]
fn normalize_proxy_host(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
}

#[cfg(not(target_arch = "wasm32"))]
struct ActiveProxyDialGuard(std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[cfg(not(target_arch = "wasm32"))]
impl ActiveProxyDialGuard {
    fn try_acquire(
        counter: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
        max: usize,
    ) -> Option<Self> {
        use std::sync::atomic::Ordering;
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(std::sync::Arc::clone(counter)))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ActiveProxyDialGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn dial_proxy_peer(
    host: &str,
    port: u16,
    allow_private: bool,
    timeout: Duration,
) -> std::io::Result<mandrake_net::transport::Connection> {
    let deadline = std::time::Instant::now() + timeout;
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()?
        .take(MAX_PROXY_DIAL_ADDRS)
        .collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!("no addresses resolved for {host}:{port}"),
        ));
    }
    let mut last_err = None;
    let mut blocked_any = false;
    for addr in addrs {
        if !proxy_target_allowed(addr.ip(), allow_private) {
            blocked_any = true;
            continue;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            last_err = Some(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("reverse-connect to {host}:{port} timed out"),
            ));
            break;
        }
        info!("net: opening reverse-connect peer to {addr}");
        match mandrake_net::transport::Connection::connect_outbound_host_peer(addr, remaining) {
            Ok(conn) => return Ok(conn),
            Err(err) => last_err = Some(err),
        }
    }
    if blocked_any && last_err.is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("blocked reverse-connect to private/special address {host}:{port}"),
        ));
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::other(format!("reverse-connect to {host}:{port} failed"))
    }))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct PendingProxyPeer {
    result: mpsc::Receiver<std::io::Result<mandrake_net::transport::Connection>>,
    pub(crate) target: String,
}

#[cfg(not(target_arch = "wasm32"))]
impl PendingProxyPeer {
    pub(crate) fn start(
        host: String,
        port: u16,
        allow_private: bool,
        active_dials: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
        max_dials: usize,
        waker: Option<mandrake_net::transport::Waker>,
    ) -> std::io::Result<Self> {
        Self::start_with_timeout(
            host,
            port,
            allow_private,
            active_dials,
            max_dials,
            mandrake_net::transport::CONNECT_TIMEOUT,
            waker,
        )
    }

    pub(crate) fn start_with_timeout(
        host: String,
        port: u16,
        allow_private: bool,
        active_dials: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
        max_dials: usize,
        timeout: Duration,
        waker: Option<mandrake_net::transport::Waker>,
    ) -> std::io::Result<Self> {
        let normalized = normalize_proxy_host(&host).to_owned();
        if normalized.is_empty() || port == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("malformed reverse-connect target ({host:?}:{port})"),
            ));
        }
        let target = if normalized.contains(':') {
            format!("[{normalized}]:{port}")
        } else {
            format!("{normalized}:{port}")
        };
        if let Ok(ip) = normalized.parse::<std::net::IpAddr>()
            && !proxy_target_allowed(ip, allow_private)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("blocked reverse-connect to private/special address {target}"),
            ));
        }
        let Some(guard) = ActiveProxyDialGuard::try_acquire(active_dials, max_dials) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!("reverse-connect limit ({max_dials}) reached for {target}"),
            ));
        };
        let (send, result) = mpsc::channel();
        std::thread::Builder::new()
            .name("m2-proxy-dial".to_owned())
            .spawn(move || {
                let _guard = guard;
                let connected = dial_proxy_peer(&normalized, port, allow_private, timeout);
                let _ = send.send(connected);
                if let Some(wake) = waker {
                    wake();
                }
            })?;
        Ok(Self { result, target })
    }

    pub(crate) fn poll(&self) -> Option<std::io::Result<mandrake_net::transport::Connection>> {
        match self.result.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(std::io::Error::other(
                "reverse-connect thread ended with no answer",
            ))),
        }
    }
}

pub(crate) use mandrake_session::net_game::NetNews;
use mandrake_session::net_game::{FrameStep, NetFrame, NetLoop};

mandrake_session::net_sim_adapters!(pub(crate), Simulation, GameSpeed, NetGate);

#[derive(Default)]
struct MapStats {
    cost_frames: u32,
    cost_sum: Duration,
    cost_max: Duration,
    frame_cost: Duration,
    in_flight: std::collections::VecDeque<Instant>,
    stamped_own: std::collections::VecDeque<(u32, Instant, Instant)>,
    rtt_count: u32,
    rtt_back_sum: u128,
    rtt_back_max: u128,
    rtt_ran_sum: u128,
    rtt_ran_max: u128,
    last_frame: Option<Instant>,
    frame_count: u32,
    frame_sum: Duration,
    frame_max: Duration,
}

impl MapStats {
    fn record_frame(&mut self, end: Instant) {
        if let Some(last) = self.last_frame {
            let d = end - last;
            self.frame_count += 1;
            self.frame_sum += d;
            self.frame_max = self.frame_max.max(d);
        }
        self.last_frame = Some(end);
    }

    fn take_frames(&mut self) -> (u32, Duration, Duration) {
        let out = (self.frame_count, self.frame_sum, self.frame_max);
        self.frame_count = 0;
        self.frame_sum = Duration::ZERO;
        self.frame_max = Duration::ZERO;
        out
    }

    fn take_cost(&mut self) -> (u128, u128) {
        let frames = std::mem::take(&mut self.cost_frames);
        let sum = std::mem::take(&mut self.cost_sum);
        let most = std::mem::take(&mut self.cost_max);
        (
            sum.as_micros() / u128::from(frames.max(1)),
            most.as_micros(),
        )
    }

    fn take_rtt(&mut self) -> (u32, u128, u128, u128, u128) {
        (
            std::mem::take(&mut self.rtt_count),
            std::mem::take(&mut self.rtt_back_sum),
            std::mem::take(&mut self.rtt_back_max),
            std::mem::take(&mut self.rtt_ran_sum),
            std::mem::take(&mut self.rtt_ran_max),
        )
    }
}

fn game_save_info(game: Option<&NewGameData>) -> (bool, [u8; 4]) {
    let coop = game.is_some_and(|g| g.0.get(7).is_some_and(|o| o & 0x80 != 0));
    let mesh = game
        .and_then(|g| g.0.get(0x0c..0x10)?.try_into().ok())
        .unwrap_or_default();
    (coop, mesh)
}

fn find_local_player(w: &mandrake_sim::engine_rng::EngineWorld, local_id: u8) -> Option<usize> {
    let id = i32::from(local_id);
    w.players
        .players
        .iter()
        .rposition(|p| p.id == id && p.flags & 1 != 0 && p.field_09 == 0)
}

pub(crate) struct NetPlay {
    core: NetLoop,
    pub(crate) gate: NetGate,
    pub(crate) game: Option<NewGameData>,
    pub(crate) local_id: u8,
    pub(crate) role: NetRole,
    forward: bool,
    session_events: Vec<mandrake_session::net::NetEvent>,
    stats: MapStats,
    orders: Option<orders::Orders>,
    forced_end_told: bool,
    game_over_told: bool,
    pub(crate) trading: (bool, bool),
    lobby_logged: Option<Instant>,
    pub(crate) window_occluded: Option<bool>,
    pub(crate) joined_host: String,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) peer_addr: Option<SocketAddr>,
    pub(crate) download: Option<download::Download>,
    waker_set: bool,
    barrier_waiting: Option<i32>,
    pub(crate) postgame: Option<Box<Simulation>>,
    pub(crate) joining: bool,
    asked_at: u32,
    oos_reported: usize,
    pub(crate) restore: Option<save::Restore>,
    pub(crate) host_save: Option<save::HostRestore>,
    save_told: (Option<bool>, Option<u32>),
}

impl std::ops::Deref for NetPlay {
    type Target = NetLoop;
    fn deref(&self) -> &NetLoop {
        &self.core
    }
}

impl NetPlay {
    pub(crate) fn new(endpoint: Endpoint, clock: Instant, forward: bool) -> Self {
        let local_id = endpoint.joiner().local_id().unwrap_or(0);
        let peer_addr = endpoint.peer_addr();
        let role = if endpoint.as_host().is_some() {
            NetRole::Host
        } else {
            NetRole::Joiner
        };
        Self {
            core: NetLoop::new(endpoint, Box::new(move || clock.elapsed()), "net"),
            gate: NetGate::new_map(),
            game: None,
            local_id,
            role,
            forward,
            session_events: Vec::new(),
            stats: MapStats::default(),
            orders: None,
            forced_end_told: false,
            game_over_told: false,
            trading: (false, false),
            lobby_logged: None,
            window_occluded: None,
            joined_host: String::new(),
            peer_addr,
            download: None,
            waker_set: false,
            barrier_waiting: None,
            postgame: None,
            joining: false,
            asked_at: 0,
            oos_reported: 0,
            restore: None,
            host_save: None,
            save_told: (None, None),
        }
    }

    pub(crate) fn is_host(&self) -> bool {
        self.role == NetRole::Host
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn is_host_accepting(&self) -> bool {
        self.core
            .endpoint
            .as_host()
            .is_some_and(|h| h.topology().accepting())
    }

    pub(crate) fn ensure_waker(&mut self, waker: &mandrake_net::transport::Waker) {
        if !self.waker_set {
            self.core.endpoint.set_waker(Some(waker.clone()));
            self.waker_set = true;
        }
    }

    pub(crate) fn host_mut(&mut self) -> Option<&mut mandrake_net::endpoint::Host> {
        self.core.endpoint.as_host_mut()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn accept_outbound_peer(
        &mut self,
        connection: mandrake_net::transport::Connection,
    ) -> Option<u8> {
        self.core.endpoint.accept_outbound_peer(connection)
    }

    pub(crate) fn as_owner(
        &mut self,
        send: impl FnOnce(&mut mandrake_net::endpoint::Joiner) -> bool,
    ) -> bool {
        if self.is_host() || !self.core.endpoint.joiner().is_owner() {
            return false;
        }
        let sent = send(self.core.endpoint.joiner_mut());
        self.core.endpoint.flush();
        sent
    }

    pub(crate) fn set_internal_messages(&mut self, lines: Vec<Vec<u8>>) {
        self.core.endpoint.set_internal_messages(lines);
    }

    pub(crate) fn chat(&mut self, to: mandrake_net::lobby::ChatTo, text: &[u8]) -> bool {
        let sent = self.core.endpoint.joiner_mut().chat(to, text);
        self.core.endpoint.flush();
        sent
    }

    fn host_events(&mut self, tick: Option<u32>) {
        let Some(host) = self.core.endpoint.as_host_mut() else {
            return;
        };
        for e in host.take_events() {
            mandrake_session::net_game::log_host_event("net: host: ", &e, tick);
        }
        self.tell_barrier_waiting();
    }

    fn tell_barrier_waiting(&mut self) {
        let Some(host) = self.core.endpoint.as_host() else {
            return;
        };
        let lobby = host.lobby();
        let waiting = (lobby.barrier() == Some(BarrierKind::End))
            .then(|| {
                host.topology()
                    .joined_ids()
                    .into_iter()
                    .find(|id| !lobby.arrived().contains(id))
            })
            .flatten()
            .map(i32::from);
        if waiting != self.barrier_waiting {
            self.barrier_waiting = waiting;
            if self.forward {
                self.session_events
                    .push(mandrake_session::net::NetEvent::BarrierWaiting(waiting));
            }
        }
    }

    pub(crate) fn begin_map(&mut self, game: Option<NewGameData>) {
        self.game = game.or_else(|| {
            self.core
                .endpoint
                .joiner()
                .new_game_data()
                .and_then(Result::ok)
        });
        self.local_id = self.core.endpoint.joiner().local_id().unwrap_or(0);
        self.core.begin_map();
        self.gate = NetGate::new_map();
        self.stats = MapStats::default();
        self.barrier_waiting = None;
        self.asked_at = 0;
        self.forced_end_told = false;
        self.game_over_told = false;
        self.trading = (false, false);
        self.postgame = None;
        self.joining = self.core.endpoint.joiner().joining_mid_game();
        if self.joining {
            info!("net: joining the game in progress: the history first, muted");
        }
        self.restore = None;
        self.save_told.0 = None;
        let joiner = self.core.endpoint.joiner();
        if joiner.plays_network_save()
            && let Some(saved) = joiner.saved_game()
        {
            let end = saved.ticks;
            self.restore = if self.is_host() {
                self.host_save.clone().map(save::Restore::Host)
            } else {
                Some(save::Restore::Peer { end, told: 0 })
            };
            info!(
                "net: a network save restores to tick {end} ({}), muted",
                if self.is_host() {
                    "we replay it"
                } else {
                    "the host replays it"
                }
            );
        }
    }

    fn tell_save_state(&mut self, sim: &Simulation) {
        use mandrake_session::net::NetEvent;
        let (coop, mesh) = game_save_info(self.game.as_ref());
        let allowed = self.restore.is_none() && save::may_save(sim, self.is_host() && coop, mesh);
        if self.save_told.0 != Some(allowed) {
            self.save_told.0 = Some(allowed);
            self.session_events.push(NetEvent::SaveAllowed(allowed));
        }
        let tick = sim.current_tick;
        match &self.restore {
            Some(restore) if self.save_told.1 != Some(tick) => {
                self.save_told.1 = Some(tick);
                self.session_events.push(NetEvent::SaveRestoring {
                    ticks: tick,
                    end: restore.end(),
                });
            }
            None if self.save_told.1.is_some() => {
                self.save_told.1 = None;
                self.session_events.push(NetEvent::SaveRestored);
            }
            _ => {}
        }
    }

    pub(crate) fn restoring(&self) -> bool {
        self.restore.is_some()
    }

    fn restore_step(&mut self, sim: &Simulation) {
        let tick = sim.current_tick;
        let now = self.core.elapsed().as_millis() as u64;
        let started = self.core.started;
        let entries = match &self.restore {
            Some(save::Restore::Host(_)) => self
                .core
                .endpoint
                .joiner()
                .lobby_new_game_data()
                .and_then(Result::ok)
                .map(|g| save::entries(&g))
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        match &mut self.restore {
            Some(save::Restore::Peer { told, .. }) => {
                if tick > *told
                    && self
                        .core
                        .endpoint
                        .joiner_mut()
                        .send_saved_game_progress(tick)
                {
                    *told = tick;
                }
            }
            Some(save::Restore::Host(h)) if started => {
                let Some(host) = self.core.endpoint.as_host_mut() else {
                    return;
                };
                match h.step(sim, host, &entries, now) {
                    save::HostStep::Sent { batch, last } => tracing::debug!(
                        "net: restore: {batch} of the save's commands sent, to tick {last}"
                    ),
                    save::HostStep::ToEnd => info!(
                        "net: restore: the save's {} commands sent in {} batches; to the end, tick {}",
                        h.sent.0, h.sent.1, h.end
                    ),
                    save::HostStep::Queued { commands } => info!(
                        "net: restore: at tick {tick}, {commands} restore commands and SAVE_LOADED sent for {} players",
                        entries.len()
                    ),
                    save::HostStep::Waiting => {}
                }
            }
            _ => {}
        }
        self.core.endpoint.flush();
    }

    pub(crate) fn catch_up_polls(&self, sim: &Simulation) -> Option<u32> {
        if self.restore.is_some() {
            return Some(
                sim.net_horizon()
                    .unwrap_or(0)
                    .saturating_sub(sim.current_tick)
                    .min(save::RESTORE_TICKS),
            );
        }
        self.joining.then(|| {
            sim.net_horizon()
                .unwrap_or(0)
                .saturating_sub(sim.current_tick)
                .min(CATCH_UP_TICKS)
        })
    }

    pub(crate) fn after_body(&mut self, sim: &mut Simulation) -> bool {
        if self.restore.is_some() {
            return self.after_restore_body(sim);
        }
        if !self.joining {
            return false;
        }
        let w = &mut sim.engine;
        let Some(index) = find_local_player(w, self.local_id) else {
            return false;
        };
        w.local_player = index as i16;
        self.joining = false;
        info!(
            "net: joined the game in progress at tick {}: game player {index}, team {}",
            sim.current_tick,
            w.local_team()
        );
        true
    }

    fn after_restore_body(&mut self, sim: &mut Simulation) -> bool {
        if !sim.save_loaded() {
            return false;
        }
        let Some(restore) = self.restore.take() else {
            return false;
        };
        let tick = sim.current_tick;
        {
            let w = &mut sim.engine;
            if let Some(index) = find_local_player(w, self.local_id) {
                w.local_player = index as i16;
            }
            info!(
                "net: the network save is restored at tick {tick} (its end {}): game player {}, \
                 team {}",
                restore.end(),
                w.local_player,
                w.local_team()
            );
        }
        true
    }

    fn ask_for_more(&mut self, sim: &Simulation) {
        if !self.joining || !self.core.is_loaded() {
            return;
        }
        let (tick, horizon) = (sim.current_tick, sim.net_horizon().unwrap_or(0));
        let due = (horizon <= tick + 1 && tick != self.asked_at) || sim.ticks_stopped();
        if due && self.core.endpoint.joiner_mut().request_more_commands() {
            info!("net: more of the history asked for at tick {tick} (horizon {horizon})");
            self.asked_at = tick;
        }
    }

    pub(crate) fn endpoint_game(&self) -> Option<NewGameData> {
        self.core
            .endpoint
            .joiner()
            .new_game_data()
            .and_then(Result::ok)
    }

    pub(crate) fn is_loaded(&self) -> bool {
        self.core.is_loaded()
    }

    pub(crate) fn set_ready(&mut self, ready: bool) {
        self.core.endpoint.joiner_mut().set_ready(ready);
        self.core.endpoint.flush();
    }

    pub(crate) fn team(&mut self, request: &mandrake_session::net::NetRequest) -> bool {
        use mandrake_session::net::NetRequest;
        let joiner = self.core.endpoint.joiner_mut();
        let sent = match *request {
            NetRequest::TeamButton(chosen) => joiner.team_button(chosen),
            NetRequest::TeamKick(id) => joiner.team_kick(id),
            NetRequest::TeamLock => joiner.team_lock(),
            _ => false,
        };
        self.core.endpoint.flush();
        sent
    }

    pub(crate) fn take_session_events(&mut self) -> Vec<mandrake_session::net::NetEvent> {
        let events = std::mem::take(&mut self.session_events);
        if self.core.ended {
            hosts_loss_in_barrier(events)
        } else {
            events
        }
    }

    pub(crate) fn poll_lobby(&mut self) {
        if self.postgame.is_some() {
            self.poll_postgame();
            return;
        }
        let (_, events) = self.core.poll_events(None, |_| {});
        for event in &events {
            self.note(event);
            if let Event::Commands { commands, .. } = event {
                warn!("net: {} stamped commands with no map", commands.len());
            }
        }
        self.host_events(None);
        self.core.end_poll(None);
        self.log_lobby_polls();
    }

    fn poll_postgame(&mut self) {
        let Some(mut sim) = self.postgame.take() else {
            return;
        };
        let (_, events) = self.core.poll_events(Some(&mut SimNet(&mut sim)), |_| {});
        for event in &events {
            self.note(event);
        }
        self.host_events(None);
        self.core.heartbeat(&mut SimNet(&mut sim));
        let kind = sim.net_postgame_system_commands();
        self.core
            .send_outgoing(&mut SimNet(&mut sim), Vec::new(), |c| {
                info!("net: sent {} in the postgame", c.command_type.name())
            });
        if kind != 0 && !self.forced_end_told {
            self.forced_end_told = true;
            info!("net: the forced end, kind {kind}, came in the postgame");
            if self.forward {
                self.session_events
                    .push(mandrake_session::net::NetEvent::ForcedEnd(kind));
            }
        }
        self.postgame = Some(sim);
        self.core.answer_barriers();
        self.log_lobby_polls();
    }

    pub(crate) fn force_postgame_end(&mut self, kind: i16) -> bool {
        let Some(sim) = self.postgame.as_mut() else {
            return false;
        };
        let queued = sim.force_network_endgame(kind);
        info!("net: the epilogue's forced end, kind {kind} (queued: {queued})");
        true
    }

    pub(crate) fn forwards(&self) -> bool {
        self.forward
    }

    fn log_lobby_polls(&mut self) {
        let end = Instant::now();
        self.stats.record_frame(end);
        if self.lobby_logged.is_some_and(|at| end - at < LOBBY_LOG) {
            return;
        }
        let first = self.lobby_logged.is_none();
        self.lobby_logged = Some(end);
        if first {
            return;
        }
        let (n, sum, most) = self.stats.take_frames();
        let occluded = match self.window_occluded {
            Some(true) => "yes",
            Some(false) => "no",
            None => "no window",
        };
        let pings = match self.core.endpoint.as_host_mut() {
            Some(host) => format!(
                "round trips (player, last, most, shown; ms) {:?}",
                host.take_round_trips()
            ),
            None => {
                let times = self.core.endpoint.take_pong_times();
                format!(
                    "pings answered by the socket in {:?} us, seen by this loop after {:?} us",
                    times.answered_us, times.seen_us
                )
            }
        };
        info!(
            "net: lobby: window hidden: {occluded}; polls {n}, {} us apart, at most {} us; \
             {pings}; latencies {:?}",
            sum.as_micros() / u128::from(n.max(1)),
            most.as_micros(),
            self.core.endpoint.joiner().latencies()
        );
    }

    fn note(&mut self, event: &Event) {
        match event {
            Event::BeginSync { barrier } => info!("net: barrier {barrier} begins"),
            Event::AllSynced { .. } | Event::HostLost => {}
            Event::PlayerLeft { id } => info!("net: player {id} left"),
            Event::Chat { from, chat } => info!(
                "net: chat from {from}: {}",
                String::from_utf8_lossy(&chat.text)
            ),
            Event::Ignored(_)
            | Event::Malformed(_)
            | Event::Undecoded(_)
            | Event::StreamError(_) => {
                warn!("net: {event:?}")
            }
            Event::Commands { .. } => {}
            other => tracing::debug!("net: {other:?}"),
        }
        if self.forward
            && let Some(e) = mandrake_session::net::NetEvent::from_endpoint(event)
        {
            self.session_events.push(e);
        }
    }

    pub(crate) fn film_header(&self) -> Vec<u8> {
        self.game
            .clone()
            .map(|g| mandrake_net::client::film(g, &[], 0, b"Network Game"))
            .unwrap_or_default()
    }

    pub(crate) fn map_loaded(&mut self) {
        self.core.map_loaded();
    }

    pub(crate) fn map_over(&mut self) {
        self.postgame = None;
        self.core.map_over();
    }

    pub(crate) fn end_given_up(&self) -> bool {
        self.core.end_given_up()
    }

    pub(crate) fn poll(&mut self, sim: &mut Simulation) -> NetNews {
        let begun = Instant::now();
        let (local_id, in_flight, stamped_own) = (
            self.local_id,
            &mut self.stats.in_flight,
            &mut self.stats.stamped_own,
        );
        let (news, events) = self.core.poll_events(Some(&mut SimNet(sim)), |c| {
            if c.player == local_id
                && c.kind != mandrake_net::client::COMMAND_NULL
                && let Some(sent) = in_flight.pop_front()
            {
                stamped_own.push_back((c.tick.max(0) as u32, sent, Instant::now()));
            }
        });
        for event in &events {
            self.note(event);
        }
        self.host_events(Some(sim.current_tick));
        self.core.end_poll(Some(&mut SimNet(sim)));
        sim.set_loaded_from_network_save(self.restore.is_some());
        self.stats.frame_cost += begun.elapsed();
        news
    }

    pub(crate) fn frame(
        &mut self,
        sim: &mut Simulation,
        speed: &mut GameSpeed,
        polls: u32,
    ) -> NetFrame {
        self.core.frame(
            &mut SimNet(sim),
            &mut Pace {
                speed,
                gate: &mut self.gate,
            },
            polls,
        )
    }

    pub(crate) fn after_batch(&mut self, sim: &mut Simulation, step: FrameStep) -> bool {
        let begun = Instant::now();
        sim.net_end_of_batch(step.requested);
        if sim.out_of_sync.len() > self.oos_reported {
            self.oos_reported = sim.out_of_sync.len();
            crate::crash_report::record_sim_stop(
                "out_of_sync",
                &format!(
                    "Myth II network game out of sync at tick {} ({} mismatch(es))",
                    sim.current_tick, self.oos_reported
                ),
                None,
            );
        }
        let forced = sim.net.as_ref().map_or(0, |n| n.forced_end);
        if forced != 0 && !self.forced_end_told {
            self.forced_end_told = true;
            info!(
                "net: the forced end, kind {forced}, ran at tick {}",
                sim.current_tick
            );
            if self.forward {
                self.session_events
                    .push(mandrake_session::net::NetEvent::ForcedEnd(forced));
            }
        }
        let over = sim.engine.game.flags & mandrake_sim::game_state::FLAG_GAME_OVER != 0;
        if over && !self.game_over_told {
            self.game_over_told = true;
            if self.forward {
                self.session_events
                    .push(mandrake_session::net::NetEvent::GameOver);
            }
        }
        if self.forward {
            self.tell_save_state(sim);
        }
        let tick = sim.current_tick;
        if self.restore.is_some() {
            self.restore_step(sim);
        } else if self.joining {
            self.ask_for_more(sim);
            self.core.endpoint.flush();
        } else {
            let mut orders = Vec::new();
            if let Some(o) = self.orders.as_mut() {
                for (kind, payload) in o.due(sim, self.local_id) {
                    orders.push(CommandPacket::parse(0, 0xff, kind, &payload));
                }
            }
            let in_flight = &mut self.stats.in_flight;
            self.core.send_outgoing(&mut SimNet(sim), orders, |c| {
                in_flight.push_back(Instant::now());
                info!("net: sent {} at tick {tick}", c.command_type.name());
            });
        }
        let frame = std::mem::take(&mut self.stats.frame_cost) + begun.elapsed();
        self.stats.cost_frames += 1;
        self.stats.cost_sum += frame;
        self.stats.cost_max = self.stats.cost_max.max(frame);
        let end = Instant::now();
        while let Some(&(at, sent, back)) = self.stats.stamped_own.front() {
            if at >= tick {
                break;
            }
            self.stats.stamped_own.pop_front();
            let (b, r) = ((back - sent).as_millis(), (end - sent).as_millis());
            self.stats.rtt_count += 1;
            self.stats.rtt_back_sum += b;
            self.stats.rtt_back_max = self.stats.rtt_back_max.max(b);
            self.stats.rtt_ran_sum += r;
            self.stats.rtt_ran_max = self.stats.rtt_ran_max.max(r);
        }
        self.stats.record_frame(end);
        if self.core.lead_log_due(tick) {
            let (mean, most) = self.stats.take_cost();
            let (n, bs, bm, rs, rm) = self.stats.take_rtt();
            let n1 = u128::from(n.max(1));
            let (fc, fs, fm) = self.stats.take_frames();
            info!(
                "net: LEAD tick {tick} horizon {} fill {} lead {} starvations {}; the polls: \
                 {mean} us a frame, at most {most} us; frames {fc}, {} us apart, at most {} us; \
                 own commands {n}: back in {} ms (at most {bm}), ran in {} ms (at most {rm})",
                sim.net_horizon().unwrap_or(0),
                u8::from(self.gate.fill),
                self.gate.lead,
                self.gate.starvations(),
                fs.as_micros() / u128::from(fc.max(1)),
                fm.as_micros(),
                bs / n1,
                rs / n1,
            );
            return true;
        }
        false
    }

    pub(crate) fn load_orders(&mut self, args: &Args) -> anyhow::Result<()> {
        if let Some(film) = &args.net_orders {
            self.orders = Some(orders::Orders::load(
                film,
                args.net_orders_host.as_deref(),
                self.is_host(),
            )?);
        }
        Ok(())
    }

    pub(crate) fn log_orders(&self) {
        if let Some(o) = &self.orders {
            info!(
                "net-orders: {} of ours sent, {} of the other side's written, all out: {}",
                o.ours,
                o.host,
                o.done()
            );
        }
    }

    pub(crate) fn leave(self) {
        self.core.endpoint.leave();
    }
}

pub(crate) fn join_and_wait(args: &Args) -> anyhow::Result<NetPlay> {
    let Lobbied {
        mut endpoint,
        clock,
        midgame,
    } = join_lobby(args, GameKind::Myth2)?;
    let game = match endpoint.joiner().new_game_data() {
        Some(Ok(g)) => g,
        other => anyhow::bail!("net: no new-game data at the start: {other:?}"),
    };
    let local_id = endpoint.joiner().local_id().unwrap_or(0);
    endpoint.joiner_mut().new_map();
    info!(
        "net: the host starts the game: player {local_id}, seed {:#x}",
        game.seed()
    );
    let mut net = NetPlay::new(endpoint, clock, false);
    if !midgame {
        net.load_orders(args)?;
    }
    net.begin_map(Some(game));
    Ok(net)
}

pub(crate) struct Lobbied {
    pub(crate) endpoint: Endpoint,
    pub(crate) clock: Instant,
    pub(crate) midgame: bool,
}

pub(crate) fn join_lobby(args: &Args, kind: GameKind) -> anyhow::Result<Lobbied> {
    join_lobby_for_game(args, kind, None)
}

pub(crate) fn join_lobby_for_game(
    args: &Args,
    kind: GameKind,
    m3_foundation_checksum: Option<u32>,
) -> anyhow::Result<Lobbied> {
    let address = args
        .net_join
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("no --net-join"))?;
    let host = resolve(address)?;
    let request = join_request_for(args, kind);
    info!(
        "net: joining {host} as \"{}\"",
        String::from_utf8_lossy(&request.name)
    );
    let clock = Instant::now();
    let mut endpoint = Endpoint::join_as(kind, host, request, 0)
        .map_err(|e| anyhow::anyhow!("net: the connect to {host}: {e}"))?;
    endpoint.set_internal_messages(internal_strings(&args.archive));
    info!(
        "net: connected to {host} in {} ms",
        clock.elapsed().as_millis()
    );
    let deadline = Duration::from_secs_f64(args.net_timeout);
    let mut ready = false;
    let game_dir = args
        .archive
        .parent()
        .and_then(std::path::Path::parent)
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let downloads = crate::settings::download_settings();
    if downloads.allow {
        mandrake_tag::tag_files::set_downloads_dir(crate::settings::downloads_dir());
    }
    let mandrake_dir = crate::settings::mandrake_m3_dir_for_conf(args.conf.as_deref());
    let mut m3_catalog = (kind == GameKind::Myth2 && args.experimental_m3_maps_enabled())
        .then(|| {
            let dir = mandrake_dir.as_deref()?;
            let sources = mandrake_m3_in_m2::discover_m3_assets(dir, args.m3_data.as_deref());
            let mut cat = mandrake_m3_in_m2::M3MapsetCatalog::build(sources).ok()?;
            if let Some(bal) = args.m3_balance.as_deref() {
                let _ = crate::m3_in_m2_adapter::register_cli_balance_into_catalog(&mut cat, bal);
            }
            Some(cat)
        })
        .flatten();
    let mut download_url: Option<String> = None;
    let mut download: Option<download::Download> = None;
    let mut downloaded = false;
    let mut described_at: Option<Instant> = None;
    const URL_WAIT: Duration = Duration::from_secs(3);
    let mut all_ready_since: Option<Instant> = None;
    let mut start_sent = false;
    while clock.elapsed() < deadline {
        let now = clock.elapsed().as_millis() as u64;
        for event in endpoint.poll(now) {
            match event {
                Event::Joined { id } => info!("net: joined as player {id}"),
                Event::Description(d) => info!(
                    "net: the game \"{}\": map {:?}, type {}, time limit {}",
                    String::from_utf8_lossy(&d.game_name),
                    String::from_utf8_lossy(&d.parameters.mesh),
                    d.parameters.game_type,
                    d.parameters.time_limit
                ),
                Event::Player { player, new } => info!(
                    "net: {} player {} \"{}\" ready {}",
                    if new { "new" } else { "changed" },
                    player.id,
                    String::from_utf8_lossy(&player.name),
                    player.data.ready
                ),
                Event::Configuration {
                    flags: 0,
                    code: code::START,
                    ..
                } => {
                    return Ok(Lobbied {
                        endpoint,
                        clock,
                        midgame: false,
                    });
                }
                Event::BeginMidgame { start } => {
                    info!(
                        "net: the game is in play: joining it as player {:?} with a start list \
                         of {} players",
                        endpoint.joiner().local_id(),
                        start.len() / mandrake_net::player_data::PLAYER_DATA_SIZE,
                    );
                    return Ok(Lobbied {
                        endpoint,
                        clock,
                        midgame: true,
                    });
                }
                Event::Denied { reason } => {
                    anyhow::bail!(
                        "net: the host said no: {}",
                        String::from_utf8_lossy(&reason)
                    )
                }
                Event::Owner => info!("net: we own this game on our server"),
                Event::Downloads(url) => {
                    let url = String::from_utf8_lossy(&url).into_owned();
                    info!("net: our server's plugins are at {url}");
                    download_url = Some(url);
                }
                Event::JoinTimedOut => anyhow::bail!("net: no answer from the host in 5 s"),
                Event::HostLost => anyhow::bail!("net: the host is gone"),
                other => tracing::debug!("net: {other:?}"),
            }
        }
        if let Some(d) = download.as_mut() {
            if let Some(done) = d.poll().done {
                download = None;
                match done {
                    Ok(()) => {
                        info!("download: done; reloading plugins from disk...");
                        if kind == GameKind::Myth2
                            && args.experimental_m3_maps_enabled()
                            && let Some(dir) = mandrake_dir.as_deref()
                        {
                            let sources =
                                mandrake_m3_in_m2::discover_m3_assets(dir, args.m3_data.as_deref());
                            m3_catalog = mandrake_m3_in_m2::M3MapsetCatalog::build(sources).ok();
                            if let (Some(cat), Some(bal)) =
                                (m3_catalog.as_mut(), args.m3_balance.as_deref())
                            {
                                let _ = crate::m3_in_m2_adapter::register_cli_balance_into_catalog(
                                    cat, bal,
                                );
                            }
                        }
                    }
                    Err(e) => anyhow::bail!("download: failed: {e}"),
                }
            }
        } else if let Some(description) = endpoint.joiner().description()
            && let Err(why) = game_check(
                args,
                kind,
                description,
                m3_foundation_checksum,
                m3_catalog.as_ref(),
                downloads.allow && !downloaded && endpoint.joiner().server_is_ours(),
            )
        {
            endpoint.leave();
            anyhow::bail!("net: can't join: {why}");
        } else if kind == GameKind::Myth2
            && !ready
            && !downloaded
            && let Some(description) = endpoint.joiner().description()
        {
            let missing = missing_plugins(&game_dir, description, m3_catalog.as_ref());
            let ours = endpoint.joiner().server_is_ours();
            let since = *described_at.get_or_insert_with(Instant::now);
            let m3_ctx = args
                .experimental_m3_maps_enabled()
                .then(|| {
                    mandrake_dir
                        .as_ref()
                        .map(|dir| download::M3DownloadContext {
                            m3_maps_dir: dir.join(mandrake_m3_in_m2::M3_MAPS_SUBDIR),
                            base: m3_catalog.as_ref().and_then(|c| c.sources.base.clone()),
                            stock_mp_content_crc: m3_catalog
                                .as_ref()
                                .and_then(|c| c.stock_mp_content_crc),
                            catalog: m3_catalog.clone(),
                        })
                })
                .flatten();
            let all_m3 = !missing.is_empty()
                && missing
                    .iter()
                    .all(mandrake_session::m3_in_m2::is_m3_virtual_net_plugin);
            let target_dir = crate::settings::downloads_dir().or_else(|| {
                all_m3
                    .then(|| m3_ctx.as_ref().map(|c| c.m3_maps_dir.clone()))
                    .flatten()
            });
            match (&download_url, downloads.allow, target_dir) {
                _ if missing.is_empty() => {}
                (None, true, Some(_)) if ours && since.elapsed() < URL_WAIT => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                (Some(url), true, Some(dir)) => {
                    info!(
                        "download: {} plugins from {url}: {:?}",
                        missing.len(),
                        missing
                            .iter()
                            .map(|p| mandrake_common::mac_roman::decode(
                                mandrake_net::player_data::until_nul(&p.name)
                            ))
                            .collect::<Vec<_>>()
                    );
                    download = Some(download::Download::start_with_m3_and_peer(
                        url,
                        download::host_of(address),
                        endpoint.peer_addr(),
                        missing,
                        dir,
                        downloads.max_bytes,
                        m3_ctx,
                    ));
                    downloaded = true;
                    continue;
                }
                _ => {
                    if let Err(refusal) = mandrake_session::m3_in_m2::check_m3_net_plugins(
                        &description.plugins.0,
                        args.experimental_m3_maps_enabled(),
                        m3_catalog.as_ref(),
                    ) {
                        endpoint.leave();
                        anyhow::bail!("net: can't join: {}", refusal.join_notice_str());
                    }
                    warn!("net: {} of the game's plugins are missing", missing.len());
                }
            }
        }
        if download.is_some() {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        let j = endpoint.joiner_mut();
        if !ready
            && j.local_id().is_some()
            && j.description().is_some()
            && described_at.get_or_insert_with(Instant::now).elapsed() >= READY_AFTER
        {
            if downloaded {
                let missing = missing_plugins(
                    &game_dir,
                    j.description().expect("checked"),
                    m3_catalog.as_ref(),
                );
                anyhow::ensure!(
                    missing.is_empty(),
                    "download: {} plugins still missing",
                    missing.len()
                );
                info!("download: the game's plugins are all here now");
            }
            ready = j.set_ready(true);
            info!("net: ready");
        }
        if j.is_owner() && !start_sent {
            let me = j.local_id().map(u16::from);
            let players: Vec<_> = j.players().into_iter().filter(|p| p.id != 0).collect();
            let all = players.len() >= args.net_players
                && players
                    .iter()
                    .all(|p| Some(p.id) == me || p.data.ready != 0 || kind == GameKind::Tfl);
            match (all, all_ready_since) {
                (false, _) => all_ready_since = None,
                (true, None) => all_ready_since = Some(Instant::now()),
                (true, Some(at)) if at.elapsed().as_secs_f64() >= args.net_start_after => {
                    start_sent = j.owner_configure(code::START, 0);
                    info!("net: owner: Start (code 100) to our server");
                }
                (true, Some(_)) => {}
            }
        }
        endpoint.flush();
        endpoint.wait(Duration::from_millis(5));
    }
    anyhow::bail!("net: the host didn't start the game in {deadline:?}")
}

fn game_check(
    args: &Args,
    kind: GameKind,
    description: &GameDescription,
    m3_foundation_checksum: Option<u32>,
    m3_catalog: Option<&mandrake_m3_in_m2::M3MapsetCatalog>,
    may_download_missing: bool,
) -> Result<(), String> {
    let theirs = GameKind::of(description);
    if theirs != kind {
        return Err(
            String::from_utf8_lossy(&mandrake_session::net::other_game_text(theirs).0).into_owned(),
        );
    }
    if kind == GameKind::Myth2
        && let Err(refusal) = mandrake_session::m3_in_m2::check_m3_net_plugins(
            &description.plugins.0,
            args.experimental_m3_maps_enabled(),
            m3_catalog,
        )
    {
        let defer_for_download = may_download_missing
            && matches!(
                refusal,
                mandrake_session::m3_in_m2::M3VirtualRefusal::MissingPlugin { .. }
            );
        if !defer_for_download {
            return Err(refusal.join_notice_str());
        }
    }
    if kind == GameKind::Tfl {
        let tfl_dir = args
            .tfl_data
            .clone()
            .unwrap_or_else(crate::tfl_map::default_tfl_dir);
        let ours = crate::tfl_live::film::checksums(&tfl_dir, None);
        let host_archive = mandrake_net::tfl::archive_checksum(description);
        if host_archive != ours[0] {
            return Err(String::from_utf8_lossy(
                &mandrake_session::net::tfl_data_text(mandrake_net::tfl::DataMismatch::Archive {
                    host: host_archive,
                    ours: ours[0],
                })
                .0,
            )
            .into_owned());
        }
        if description.field_230 != ours[1]
            && description.field_230 != mandrake_net::tfl::NO_PLUGIN
            && mandrake_tag::tag_files::find_tfl_external_plugin_by_checksum(
                &tfl_dir,
                description.field_230,
            )
            .is_none()
        {
            return Err(String::from_utf8_lossy(
                &mandrake_session::net::tfl_data_text(mandrake_net::tfl::DataMismatch::Plugin {
                    host: description.field_230,
                    ours: ours[1],
                })
                .0,
            )
            .into_owned());
        }
    }
    if kind == GameKind::Myth3
        && let Some(checksum) = m3_foundation_checksum
    {
        mandrake_net::m3::check_data(description, checksum).map_err(|m| {
            String::from_utf8_lossy(&mandrake_session::net::m3_data_text(m).0).into_owned()
        })?;
    }
    Ok(())
}

pub(crate) fn host_game_description(args: &Args) -> anyhow::Result<GameDescription> {
    let name = args
        .net_name
        .clone()
        .unwrap_or_else(|| "Network Game".into());
    let password = args.net_password.clone().unwrap_or_default();
    let mut d = match &args.net_description {
        Some(path) => {
            let bytes = std::fs::read(path)
                .map_err(|e| anyhow::anyhow!("--net-description {}: {e}", path.display()))?;
            let m = mandrake_net::wire::Message::decode(&bytes)
                .map_err(|e| anyhow::anyhow!("--net-description {}: {e}", path.display()))?;
            GameDescription::from_body(&m.body)
                .map_err(|e| anyhow::anyhow!("--net-description {}: {e}", path.display()))?
        }
        None => mandrake_session::net::host_description(
            &mandrake_session::Text(name.into_bytes()),
            &mandrake_session::Text(password.as_bytes().to_vec()),
            0,
        ),
    };
    if let Some(m3_query) = &args.m3_map {
        let mandrake_dir = crate::settings::mandrake_m3_dir_for_conf(args.conf.as_deref())
            .ok_or_else(|| {
                anyhow::anyhow!("Cannot resolve Mandrake user directory for Myth III map assets")
            })?;
        let sources = mandrake_m3_in_m2::discover_m3_assets(&mandrake_dir, args.m3_data.as_deref());
        let catalog = mandrake_m3_in_m2::M3MapsetCatalog::build(sources)
            .map_err(|e| anyhow::anyhow!("Myth III map catalog: {e}"))?;
        let (mapset, entry) = if let Some(bal_spec) = args.m3_balance.as_deref() {
            let mapset = crate::m3_in_m2_adapter::resolve_cli_balance_mapset(&catalog, bal_spec)?;
            let entry = crate::m3_in_m2_adapter::find_map_in_mapset(&mapset, m3_query)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "--m3-map {m3_query:?}: Myth III map not found in balance mapset '{}'",
                        mapset.display_name
                    )
                })?;
            (mapset, entry)
        } else {
            let (mapset, entry) = catalog
                .find_map(m3_query)
                .ok_or_else(|| anyhow::anyhow!("--m3-map {m3_query:?}: Myth III map not found"))?;
            (mapset.clone(), entry.clone())
        };
        d.parameters.mesh = entry.id.0;
        let mut map_name = mandrake_rec::mac_roman::encode(&entry.name);
        map_name.truncate(63);
        d.map_name = map_name;
        d.plugins.0 = vec![mandrake_session::m3_in_m2::virtual_plugin_for_mapset(
            &mapset,
        )];
    }
    host_overrides(args, &mut d)?;
    Ok(d)
}

pub(crate) fn host_overrides(args: &Args, d: &mut GameDescription) -> anyhow::Result<()> {
    let password = args.net_password.clone().unwrap_or_default();
    if let Some(mesh) = &args.net_map {
        let b = mesh.as_bytes();
        anyhow::ensure!(
            b.len() == 4,
            "--net-map {mesh}: a mesh tag is four characters"
        );
        d.parameters.mesh.copy_from_slice(b);
    }
    if let Some(t) = args.net_game_type {
        d.parameters.game_type = t;
    }
    if let Some(t) = args.net_time_limit {
        d.parameters.time_limit = t;
    }
    if args.net_coop {
        d.parameters.options |= mandrake_net::game_description::OPTION_COOPERATIVE;
    }
    if password.is_empty() {
        d.flags &= !mandrake_net::game_description::FLAG_PASSWORD;
    } else {
        d.flags |= mandrake_net::game_description::FLAG_PASSWORD;
    }
    anyhow::ensure!(
        d.parameters.mesh != [0; 4],
        "--net-host: no map (--net-description or --net-map)"
    );
    Ok(())
}

pub(crate) fn machine_ticks() -> u32 {
    mandrake_session::net_game::machine_ticks(
        crate::clock::SystemTime::now()
            .duration_since(crate::clock::UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

pub(crate) fn host_and_wait(args: &Args) -> anyhow::Result<NetPlay> {
    let description = host_game_description(args)?;
    let mut host_save = None;
    let Lobbied {
        mut endpoint,
        clock,
        ..
    } = host_lobby(args, description, |endpoint| {
        let Some(path) = &args.net_load_save else {
            return Ok(());
        };
        let (saved, restore) = save::load_save(path)?;
        info!(
            "net: the lobby plays the network save {}: its end tick {}",
            path.display(),
            saved.ticks
        );
        let host = endpoint.as_host_mut().expect("a host");
        host.set_saved_game(Some(saved));
        host_save = Some(restore);
        Ok(())
    })?;
    let game = match endpoint.joiner().new_game_data() {
        Some(Ok(g)) => g,
        other => anyhow::bail!("net: no new-game data at the start: {other:?}"),
    };
    endpoint.joiner_mut().new_map();
    info!("net: the game starts: seed {:#x}", game.seed());
    let mut net = NetPlay::new(endpoint, clock, false);
    net.load_orders(args)?;
    net.host_save = host_save;
    net.begin_map(Some(game));
    Ok(net)
}

pub(crate) fn host_lobby(
    args: &Args,
    description: GameDescription,
    prepare: impl FnOnce(&mut Endpoint) -> anyhow::Result<()>,
) -> anyhow::Result<Lobbied> {
    let kind = GameKind::of(&description);
    let mode = if kind == GameKind::Tfl && args.tfl_15_wire {
        HostMode::tfl(mandrake_net::tfl::TflWireMode::Stock15)
    } else {
        HostMode::LAN
    };
    host_lobby_with_mode(args, description, mode, prepare)
}

pub(crate) fn host_lobby_with_mode(
    args: &Args,
    description: GameDescription,
    mode: HostMode,
    prepare: impl FnOnce(&mut Endpoint) -> anyhow::Result<()>,
) -> anyhow::Result<Lobbied> {
    let port = args
        .net_host
        .ok_or_else(|| anyhow::anyhow!("no --net-host"))?;
    let kind = mode.kind.unwrap_or_else(|| GameKind::of(&description));
    let request = join_request_for(args, kind);
    info!(
        "net: hosting on port {port} as \"{}\": map {:?}, type {}, time limit {}, {} players",
        String::from_utf8_lossy(&request.name),
        String::from_utf8_lossy(&description.parameters.mesh),
        description.parameters.game_type,
        description.parameters.time_limit,
        args.net_players
    );
    let options = HostOptions {
        player: request,
        password: args
            .net_password
            .as_ref()
            .map(|p| p.as_bytes().to_vec())
            .unwrap_or_default(),
        description,
    };
    let clock = Instant::now();
    let mut endpoint = Endpoint::host_with_mode(port, options, mode, 0)
        .map_err(|e| anyhow::anyhow!("net: listening on port {port}: {e}"))?;
    #[cfg(not(target_arch = "wasm32"))]
    if kind == GameKind::Myth2
        && let Some(game_dir) = args.archive.parent().and_then(std::path::Path::parent)
    {
        let peer_hash_cache = mandrake_net::plugin_transfer::HostPluginHashCache::default();
        crate::app::shell_net::sync_host_peer_plugins_with(
            args,
            game_dir,
            &peer_hash_cache,
            &endpoint,
            None,
        );
    }
    endpoint.set_internal_messages(internal_strings(&args.archive));
    info!("net: listening on {:?}", endpoint.listen_addr());
    #[cfg(not(target_arch = "wasm32"))]
    crate::port_forward::attach(&mut endpoint, args.upnp_enabled());
    prepare(&mut endpoint)?;
    let deadline = Duration::from_secs_f64(args.net_timeout);
    let mut ready_since: Option<Instant> = None;
    let mut started = false;
    while clock.elapsed() < deadline {
        let now = clock.elapsed().as_millis() as u64;
        for event in endpoint.poll(now) {
            match event {
                Event::Player { player, new } => info!(
                    "net: {} player {} \"{}\" ready {}",
                    if new { "new" } else { "changed" },
                    player.id,
                    String::from_utf8_lossy(&player.name),
                    player.data.ready
                ),
                Event::Configuration {
                    flags: 0,
                    code: code::START,
                    ..
                } => {
                    return Ok(Lobbied {
                        endpoint,
                        clock,
                        midgame: false,
                    });
                }
                Event::Chat { from, chat } => info!(
                    "net: chat from {from}: {}",
                    String::from_utf8_lossy(&chat.text)
                ),
                other => tracing::debug!("net: {other:?}"),
            }
        }
        let host = endpoint.as_host_mut().expect("a host");
        for e in host.take_events() {
            match e {
                HostEvent::Arrived { .. } | HostEvent::PlayerChanged { .. } => {}
                other => info!("net: host: {other:?}"),
            }
        }
        if !started {
            let players: Vec<_> = host.topology().joined().cloned().collect();
            let ready = players.len() >= args.net_players
                && players.iter().all(|p| p.id == 0 || p.data.ready != 0);
            match (ready, ready_since) {
                (true, None) => {
                    info!("net: {} players in and ready", players.len());
                    ready_since = Some(Instant::now());
                }
                (false, Some(_)) => ready_since = None,
                _ => {}
            }
            if ready_since.is_some_and(|at| at.elapsed().as_secs_f64() >= args.net_start_after) {
                host.start(machine_ticks());
                started = true;
                info!("net: host: Start");
            }
        }
        endpoint.flush();
        endpoint.wait(Duration::from_millis(5));
    }
    anyhow::bail!("net: the players weren't in and ready in {deadline:?}")
}

fn archive_string_list(archive: &std::path::Path, id: mandrake_common::FourCC) -> Vec<Vec<u8>> {
    archive
        .parent()
        .and_then(std::path::Path::parent)
        .map(|game_dir| string_list(game_dir, id))
        .unwrap_or_default()
}

pub(crate) fn networking_strings(archive: &std::path::Path) -> Vec<Vec<u8>> {
    archive_string_list(archive, NETWORKING_STRINGS)
}

pub(crate) fn internal_strings(archive: &std::path::Path) -> Vec<Vec<u8>> {
    archive_string_list(archive, INTERNAL_STRINGS)
}

fn missing_plugins(
    game_dir: &std::path::Path,
    description: &GameDescription,
    m3_catalog: Option<&mandrake_m3_in_m2::M3MapsetCatalog>,
) -> Vec<mandrake_net::game_description::Plugin> {
    let names: Vec<String> = description
        .plugins
        .0
        .iter()
        .filter(|p| !mandrake_session::m3_in_m2::is_m3_virtual_net_plugin(p))
        .map(|p| mandrake_common::mac_roman::decode(mandrake_net::player_data::until_nul(&p.name)))
        .collect();
    let mut installed: Vec<_> = crate::app::recording::plugin_infos(game_dir, &names)
        .into_iter()
        .map(|p| mandrake_net::game_description::Plugin {
            checksum: p.checksum,
            name: mandrake_common::mac_roman::encode(&p.name),
            url: mandrake_common::mac_roman::encode(&p.url),
        })
        .collect();
    if let Some(cat) = m3_catalog {
        installed.extend(
            cat.mapsets
                .iter()
                .map(mandrake_session::m3_in_m2::virtual_plugin_for_mapset),
        );
    }
    mandrake_session::net::missing_plugins(description, &installed)
}

pub(crate) fn string_list(game_dir: &std::path::Path, id: mandrake_common::FourCC) -> Vec<Vec<u8>> {
    string_list_with_metaserver(game_dir, id, None)
}

pub(crate) fn string_list_with_metaserver(
    game_dir: &std::path::Path,
    id: mandrake_common::FourCC,
    metaserver: Option<&str>,
) -> Vec<Vec<u8>> {
    let tags = mandrake_tag::mesh_links::CampaignTags::open_with_options(game_dir, metaserver, &[]);
    tags.base_search()
        .get(mandrake_common::FourCC(*b"stli"), id)
        .map(|raw| crate::unit_info::string_list(&raw))
        .unwrap_or_default()
}

pub(crate) fn networking_string(strings: &[Vec<u8>], index: usize, arg: &[u8]) -> Vec<u8> {
    let text = strings.get(index).cloned().unwrap_or_default();
    match text.windows(2).position(|w| w == b"%s") {
        Some(at) => [&text[..at], arg, &text[at + 2..]].concat(),
        None => text,
    }
}

pub(crate) fn run_headless_join(args: Args) -> anyhow::Result<()> {
    let started = Instant::now();
    let net = join_and_wait(&args)?;
    run_headless_game(args, net, started)
}

pub(crate) fn run_headless_host(args: Args) -> anyhow::Result<()> {
    let started = Instant::now();
    let net = host_and_wait(&args)?;
    run_headless_game(args, net, started)
}

fn hosts_loss_in_barrier(
    mut events: Vec<mandrake_session::net::NetEvent>,
) -> Vec<mandrake_session::net::NetEvent> {
    use mandrake_session::net::NetEvent;
    let synced = events.iter().position(|e| *e == NetEvent::AllSynced);
    let lost = events.iter().rposition(|e| *e == NetEvent::HostLost);
    if let (Some(synced), Some(lost)) = (synced, lost)
        && lost > synced
    {
        let loss = events.remove(lost);
        events.insert(synced, loss);
    }
    events
}

fn run_headless_game(args: Args, mut net: NetPlay, started: Instant) -> anyhow::Result<()> {
    let interface = crate::interface_config::load(args.conf.as_deref(), true)
        .with_menu_art(args.menu_art.clone());
    let start = crate::startup::start_network_level(&args, interface, net.film_header(), net.role)?;
    let names = start.film_names.clone();
    let strings = networking_strings(&args.archive);
    let mut sim = start.sim;
    info!(
        "net: the players by game player: {:?}, local player {}",
        names
            .iter()
            .map(|(n, _)| String::from_utf8_lossy(&n.0).into_owned())
            .collect::<Vec<_>>(),
        sim.local_player()
    );
    info!(
        "net: the map {} is loaded in {} ms",
        start.mesh_name,
        started.elapsed().as_millis()
    );
    sim.recorded_commands = Some(Vec::new());
    net.map_loaded();
    let mut speed = GameSpeed::new(GameMode::Network, false, NORMAL_INDEX);
    let mut clock = PollClock::new(net.elapsed());
    let deadline = Duration::from_secs_f64(args.net_timeout);
    let frame = Duration::from_micros(4167);
    let mut film_written = false;
    while started.elapsed() < deadline {
        let begun = Instant::now();
        let news = net.poll(&mut sim);
        if news.started {
            info!("net: the game begins");
            clock = PollClock::new(net.elapsed());
        }
        if news.host_lost && !net.ended {
            let line = networking_string(&strings, STRING_HOST_LOST, b"");
            println!("{}", String::from_utf8_lossy(&line));
            write_film(&args, &net, &mut sim)?;
            anyhow::bail!("net: the host is gone");
        }
        let clock_polls = if net.started {
            clock.polls(net.elapsed())
        } else {
            0
        };
        let polls = net.catch_up_polls(&sim).unwrap_or(clock_polls);
        let mut bodies = net.frame(&mut sim, &mut speed, polls);
        let step = bodies.step;
        while bodies.next_body(&mut SimNet(&mut sim)) {
            let dropped = dropped_players(&sim);
            let chats = chats(&sim);
            let tick = sim.current_tick;
            crate::film_report::step(&mut sim);
            net.after_body(&mut sim);
            if args.net_save_at == Some(tick) {
                write_net_save(&args, &net, &sim)?;
            }
            if let Some(at) = args.net_detach_at {
                if tick == at {
                    detach_own_units(&mut sim);
                }
                if tick == at || tick == at + 150 {
                    log_owners(&sim);
                }
            }
            for (sender, flags, text) in chats {
                let (shown, _) = chat_shown(&sim, sender, flags);
                info!(
                    "chat from player {sender} (flags {flags}) at tick {tick}: {}{}",
                    String::from_utf8_lossy(&text),
                    if shown {
                        ""
                    } else {
                        " (not shown: another team's)"
                    }
                );
            }
            for player in dropped {
                let name = names.get(player).map(|n| n.0.0.clone()).unwrap_or_default();
                let line = networking_string(&strings, STRING_PLAYER_LEFT, &name);
                info!("console: {}", String::from_utf8_lossy(&line));
            }
        }
        if sim.game_over() {
            sim.end_recording();
        }
        net.after_batch(&mut sim, step);
        if let Some(stop) = &sim.engine_stop {
            warn!("net: the sim stopped at tick {}: {stop}", sim.current_tick);
        }
        let over = sim.engine.game.game_over;
        if over && !film_written {
            film_written = true;
            write_film(&args, &net, &mut sim)?;
            net.map_over();
        }
        if net.ended || (film_written && net.end_given_up()) {
            info!(
                "net: done at tick {}: {} commands received, {} sent, {} out of sync, lead {}",
                sim.current_tick,
                net.received,
                net.sent,
                sim.out_of_sync.len(),
                net.gate.lead
            );
            net.log_orders();
            let oos = sim.out_of_sync.len();
            if net.is_host() {
                let until = Instant::now() + HOST_POSTGAME;
                while Instant::now() < until {
                    net.poll_lobby();
                    net.endpoint.wait(Duration::from_millis(10));
                }
            }
            net.leave();
            if oos > 0 {
                anyhow::bail!("net: {oos} out of sync");
            }
            return Ok(());
        }
        if let Some(rest) = frame.checked_sub(begun.elapsed()) {
            net.endpoint.wait(rest);
        }
    }
    if net.started && !film_written {
        write_film(&args, &net, &mut sim)?;
    }
    anyhow::bail!("net: --net-timeout ran out at tick {}", sim.current_tick)
}

fn detach_own_units(sim: &mut Simulation) {
    let w = &sim.engine;
    let local = w.local_player;
    let selection: Vec<usize> = (0..w.monsters.len())
        .filter(|&i| w.monsters[i].owner == local && w.monsters[i].identifier != -1)
        .collect();
    let target = match sim.detach_units(&selection) {
        mandrake_sim::net_game::DetachUnits::To(t) => Some(t),
        mandrake_sim::net_game::DetachUnits::Choose(rows) => rows.first().copied(),
        mandrake_sim::net_game::DetachUnits::Nothing => None,
    };
    info!(
        "net-detach: player {local} gives {} units at tick {} to {target:?} (teammates {:?})",
        selection.len(),
        sim.current_tick,
        sim.teammates()
    );
    if let Some(t) = target {
        sim.queue_detach(&selection, t, false);
    }
}

fn log_owners(sim: &Simulation) {
    let w = &sim.engine;
    let mut owners = std::collections::BTreeMap::<i16, usize>::new();
    for m in &w.monsters {
        if m.identifier != -1 {
            *owners.entry(m.owner).or_default() += 1;
        }
    }
    let captain = usize::try_from(w.local_player)
        .ok()
        .and_then(|p| w.players.players.get(p))
        .and_then(|p| usize::try_from(p.team).ok())
        .and_then(|t| w.players.teams.get(t))
        .map(|t| t.player);
    info!(
        "net-detach: monsters by owner at tick {}: {owners:?} (local player {}, its team's captain {captain:?})",
        sim.current_tick, w.local_player
    );
}

pub(crate) fn dropped_players(sim: &Simulation) -> Vec<usize> {
    sim.commands_by_tick
        .get(&sim.current_tick)
        .into_iter()
        .flatten()
        .filter(|c| c.command_type == mandrake_rec::CommandType::DropPlayer)
        .map(|c| usize::from(sim.command_player(c.player_index)))
        .collect()
}

pub(crate) fn chats(sim: &Simulation) -> Vec<(i16, u16, Vec<u8>)> {
    sim.commands_by_tick
        .get(&sim.current_tick)
        .into_iter()
        .flatten()
        .filter(|c| c.command_type == mandrake_rec::CommandType::Chat)
        .filter_map(|c| {
            let (flags, text) = crate::command_bar::chat_command_parts(&c.raw_payload)?;
            let player = sim.command_player(c.player_index);
            Some((i16::from(player as i8), flags, text.to_vec()))
        })
        .collect()
}

pub(crate) fn chat_shown(sim: &Simulation, sender: i16, flags: u16) -> (bool, Option<u16>) {
    let mode = sim.engine.mode;
    let local_team = sim.engine.local_team();
    let sender_team = usize::try_from(sender)
        .ok()
        .and_then(|s| sim.engine.players.players.get(s))
        .map_or(-1, |p| i16::from(p.team));

    let team = flags & 1 != 0;
    let shown = !team || mode == 0 || (mode == 1 && local_team == -1) || sender_team == local_team;
    if !shown {
        return (false, None);
    }
    let options = sim.game_setup.as_ref().map_or(0, |g| g.options);
    let sound = (mode != 0).then(|| {
        let tfl_co_op =
            mandrake_common::game_options::TFL | mandrake_common::game_options::COOPERATIVE;
        if options & tfl_co_op == tfl_co_op && mode == 1 {
            0x15
        } else {
            0x15 + u16::from(team)
        }
    });
    (true, sound)
}

fn write_net_save(args: &Args, net: &NetPlay, sim: &Simulation) -> anyhow::Result<()> {
    let Some(path) = &args.net_save else {
        return Ok(());
    };
    let Some(game) = &net.game else {
        anyhow::bail!("net: no new-game data for the save");
    };
    let (is_coop, mesh) = game_save_info(Some(game));
    let coop = net.is_host() && is_coop;
    if !save::may_save(sim, coop, mesh) {
        warn!(
            "net: no save at tick {}: only the co-op host saves (can_save_game)",
            sim.current_tick
        );
        return Ok(());
    }
    let commands = sim.recorded_commands.clone().unwrap_or_default();
    let header = mandrake_rec::saved_game::SavedGameHeader {
        snapshot_width: mandrake_rec::saved_game::SNAPSHOT_WIDTH as i16,
        snapshot_height: mandrake_rec::saved_game::SNAPSHOT_HEIGHT as i16,
        snapshot_format: mandrake_rec::saved_game::SNAPSHOT_FORMAT_32_BIT,
        observer_x: 0,
        observer_y: 0,
        observer_facing: 0,
        observer_zoom: 0x10000,
        console: vec![
            mandrake_rec::saved_game::ConsoleLine {
                kind: 0,
                text: Vec::new(),
            };
            mandrake_rec::saved_game::CONSOLE_LINES
        ],
        console_count: 0,
    };
    let data = save::saved_game_file(game, &commands, sim.current_tick, &header);
    let name = b"Network Save";
    let file = mandrake_rec::writer::save_file(
        name,
        mandrake_rec::writer::subgroup_for_name(name, &[]),
        &data,
    );
    std::fs::write(path, file)?;
    info!(
        "net: saved the game at tick {} with {} commands: {}",
        sim.current_tick,
        commands.len(),
        path.display()
    );
    Ok(())
}

fn write_film(args: &Args, net: &NetPlay, sim: &mut Simulation) -> anyhow::Result<()> {
    let commands = sim.recorded_commands.clone().unwrap_or_default();
    let Some(game) = &net.game else {
        anyhow::bail!("net: no new-game data for the film");
    };
    let data = crate::app::recording::network_film(game, &commands, sim.current_tick);
    info!(
        "net: the film ends at tick {} with {} commands",
        sim.current_tick,
        commands.len()
    );
    if let Some(mut file) = crate::app::recording::FilmFile::for_archive(&args.archive) {
        file.write(&data);
    }
    if let Some(path) = &args.net_film {
        let name = b"Last Recording";
        let file = mandrake_rec::writer::film_file(
            name,
            mandrake_rec::writer::subgroup_for_name(name, &[]),
            &data,
        );
        std::fs::write(path, file)?;
        info!("net: wrote {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mandrake_session::net::NetEvent;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_join_looks_up_its_host_on_the_connect_thread() {
        let request = JoinRequest {
            name: b"Joiner\0".to_vec(),
            password: vec![0],
            player: crate::settings::net_defaults().player_data(),
        };
        let connecting = Connecting::resolve_and_start("no port here".to_owned(), request, 0);
        assert_eq!(connecting.host_name, "no port here");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let answer = loop {
            if let Some(answer) = connecting.poll() {
                break answer;
            }
            assert!(std::time::Instant::now() < deadline, "no answer");
            std::thread::yield_now();
        };
        let error = answer.expect_err("an address with no port can't connect");
        assert!(error.to_string().contains("no port here"), "{error}");
    }

    #[test]
    fn a_team_line_has_its_own_sound() {
        let mut sim = Simulation::new(1);
        let mut w = mandrake_sim::engine_rng::EngineWorld::default();
        w.mode = 1;
        w.players.players = vec![mandrake_sim::players::Player {
            flags: 0,
            field_09: 0,
            team: 0,
            field_0b: 0,
            id: 0,
        }];
        w.local_player = 0;
        sim.set_engine_world(w);
        let setup = |options| mandrake_sim::players::GameSetup {
            options,
            team_seed: 0,
            maximum_teams: 0,
            local_player: 0,
            players: Vec::new(),
            complete: true,
        };
        sim.game_setup = Some(setup(0x4000));
        assert_eq!(chat_shown(&sim, 0, 0), (true, Some(0x15)));
        assert_eq!(chat_shown(&sim, 0, 1), (true, Some(0x16)));
        let tfl_co_op =
            mandrake_common::game_options::TFL | mandrake_common::game_options::COOPERATIVE;
        assert_eq!(tfl_co_op, 0x200080);
        sim.game_setup = Some(setup(tfl_co_op));
        assert_eq!(chat_shown(&sim, 0, 0), (true, Some(0x15)));
        assert_eq!(chat_shown(&sim, 0, 1), (true, Some(0x15)));
        sim.engine.mode = 0;
        sim.game_setup = Some(setup(0x4000));
        assert_eq!(chat_shown(&sim, 0, 1), (true, None));
    }

    #[test]
    fn a_loss_with_the_barriers_end_goes_before_it() {
        let lost = NetEvent::HostLost;
        let left = NetEvent::PlayerLeft { id: 1 };
        assert_eq!(
            hosts_loss_in_barrier(vec![left.clone(), NetEvent::AllSynced, lost.clone()]),
            [left.clone(), lost.clone(), NetEvent::AllSynced]
        );
        let kept = vec![lost.clone(), NetEvent::AllSynced];
        assert_eq!(hosts_loss_in_barrier(kept.clone()), kept);
        assert_eq!(
            hosts_loss_in_barrier(vec![left.clone(), lost.clone()]),
            [left, lost]
        );
    }

    #[test]
    fn a_networking_string_takes_the_name() {
        let strings = vec![b"zero".to_vec(), b"\xd2%s\xd3 has left the game.".to_vec()];
        assert_eq!(
            networking_string(&strings, 1, b"Host"),
            b"\xd2Host\xd3 has left the game."
        );
        assert_eq!(networking_string(&strings, 0, b"Host"), b"zero");
        assert!(networking_string(&strings, STRING_HOST_LOST, b"").is_empty());
    }

    #[test]
    fn game_save_info_handles_short_new_game_data() {
        let short = NewGameData(vec![0; 4]);
        assert_eq!(game_save_info(Some(&short)), (false, [0; 4]));
        assert_eq!(game_save_info(None), (false, [0; 4]));
        let mut full = vec![0u8; 16];
        full[7] = 0x80;
        full[0x0c..0x10].copy_from_slice(b"le3e");
        assert_eq!(game_save_info(Some(&NewGameData(full))), (true, *b"le3e"));
    }

    #[test]
    fn headless_join_request_without_conf_does_not_persist_imported_profile() {
        use clap::Parser;
        let root = std::env::temp_dir().join(format!(
            "mandrake-headless-net-profile-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cfg_dir = root.join("config");
        let game_dir = root.join("game");
        let tags_dir = game_dir.join("tags");
        let prefs_dir = game_dir.join("preferences");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&tags_dir).unwrap();
        std::fs::create_dir_all(&prefs_dir).unwrap();

        let mut net_pref = vec![0u8; 0x40 + 0x64c];
        net_pref[0x24..0x28].copy_from_slice(b"pref");
        net_pref[0x28..0x2c].copy_from_slice(b"netw");
        net_pref[0x2c..0x30].copy_from_slice(&0x40u32.to_be_bytes());
        net_pref[0x38..0x3a].copy_from_slice(&3u16.to_be_bytes());
        net_pref[0x3c..0x40].copy_from_slice(b"mth2");
        net_pref[0x40 + 0x2f4..0x40 + 0x2fd].copy_from_slice(b"Headless\0");
        std::fs::write(prefs_dir.join("networking"), &net_pref).unwrap();

        let conf_file = cfg_dir.join("mandrake.toml");
        let profile = cfg_dir.join(crate::settings::NET_PROFILE_NAME);
        let _guard = crate::conf::TestInUseGuard::set(Some(conf_file));

        let archive = tags_dir.join("international");
        let args = Args::try_parse_from([
            "mandrake",
            "--headless",
            "--archive",
            archive.to_str().unwrap(),
        ])
        .unwrap();
        assert!(args.is_headless());
        assert!(args.conf.is_none());

        let req = join_request_for(&args, GameKind::Myth2);

        assert_eq!(req.name, b"Headless");
        assert!(
            !profile.exists(),
            "headless run without --conf must not persist net_profile.toml"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

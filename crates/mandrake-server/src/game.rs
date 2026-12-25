use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use mandrake_common::game_options::{CARRY_VETERANS, COOPERATIVE, TEAMS, VETERANS};
use mandrake_common::{FourCC, NativeVfs};
use mandrake_m3_in_m2::M3MapsetCatalog;
use mandrake_net::endpoint::{Endpoint, Event, HostEvent, HostMode, HostOptions};
use mandrake_net::game_description::{FLAG_CLOSED, FLAG_PASSWORD, GameDescription};
use mandrake_net::game_kind::GameKind;
use mandrake_net::lobby::{ChatTo, chat as lobby_chat, code};
use mandrake_net::ours::{Ours, is_any_bot_record, is_bot_record};
use mandrake_net::player_data::{JoinRequest, PlayerData};
use mandrake_rec::Recording;
use mandrake_rec::writer::NewGameData;
use mandrake_session::net_game::{FrameStep, NetLoop, PollClock, log_host_event, machine_ticks};
use mandrake_sim::engine_rng::GameParameters;
use mandrake_sim::game_speed::{GameMode, GameSpeed, NORMAL_INDEX, NetGate};
use mandrake_sim::net_game::NetRole;
use mandrake_sim::{MapSource, Simulation};
use mandrake_tag::{MeshTag, TagArchive, engine_tag_files};
use tracing::{info, warn};

use crate::autohost::{self, Action, Autohost, Seat};
use crate::config::Config;
use crate::control::{self, Command, Control};
use crate::metaserver_host::DedicatedMetaserver;
use crate::owner::{Owner, Policy, PolicyKind};

const INITIAL_METASERVER_LOGIN_WAIT: Duration = Duration::from_secs(2);

const COLORS: [u16; 8] = [0; 8];
const POSTGAME: Duration = Duration::from_secs(2);
const OWNER_POSTGAME: Duration = Duration::from_secs(30 * 60);
pub const AUTOHOST_RESTART: Duration = Duration::from_secs(30);
pub(crate) const AUTOHOST_RESTART_LINE: &[u8] = b"Game will restart in 30 seconds.";
const ENDI_LINE_DELAY: Duration = Duration::from_millis(250);
const AUTOHOST_LINE_WAIT: Duration = Duration::from_millis(500);
const FORCED_RESTART: i16 = 3;
pub(crate) const FRAME: Duration = Duration::from_micros(4167);
const LOBBY_POLL: Duration = Duration::from_millis(5);
const POSTGAME_POLL: Duration = Duration::from_millis(10);
const PASSWORD_MAX: usize = 31;
const LATENCY_LOG: Duration = Duration::from_secs(10);
const STOP_END_WAIT: Duration = Duration::from_millis(500);
const STOP_FORCED_END_WAIT: Duration = Duration::from_secs(5);
const STOP_FORCED_END_KIND: i16 = 2;

const BOT_NAMES: [&[u8]; 15] = [
    b"[Bot] Mauriac",
    b"[Bot] Rabican",
    b"[Bot] Turgeis",
    b"[Bot] Cruniac",
    b"[Bot] Skrael",
    b"[Bot] Murdoch",
    b"[Bot] Mayer",
    b"[Bot] Durak",
    b"[Bot] Alric",
    b"[Bot] Shiver",
    b"[Bot] Connacht",
    b"[Bot] Damas",
    b"[Bot] Myrdred",
    b"[Bot] Balor",
    b"[Bot] Mazzarin",
];

const BOT_COLORS: [[u16; 8]; 15] = [
    [0xd800, 0x2400, 0x2400, 0, 0xf000, 0xc800, 0x3000, 0],
    [0x2000, 0x5800, 0xd800, 0, 0xd800, 0xd800, 0xe800, 0],
    [0x2400, 0xa800, 0x3400, 0, 0xe000, 0xd000, 0x6000, 0],
    [0xe800, 0xb800, 0x1800, 0, 0x3800, 0x2800, 0x1800, 0],
    [0x8800, 0x2800, 0xc800, 0, 0xe000, 0xc000, 0xf800, 0],
    [0x1800, 0xb800, 0xb800, 0, 0x1000, 0x3800, 0x4800, 0],
    [0xe800, 0x6800, 0x1800, 0, 0x4000, 0x2000, 0x1000, 0],
    [0x9800, 0x9800, 0xa800, 0, 0x3000, 0x3000, 0x4000, 0],
    [0x6800, 0xb800, 0x2000, 0, 0x2800, 0x4800, 0x1000, 0],
    [0xc800, 0x3000, 0x8800, 0, 0xf800, 0xc800, 0xe000, 0],
    [0x4800, 0x8800, 0xe800, 0, 0x1800, 0x2800, 0x5800, 0],
    [0xa800, 0x6800, 0x3000, 0, 0xe800, 0xd000, 0xa000, 0],
    [0x3800, 0x3800, 0x4800, 0, 0xc800, 0x2800, 0x2800, 0],
    [0xb800, 0x1800, 0x1800, 0, 0x2000, 0x2000, 0x2000, 0],
    [0xd800, 0xd800, 0xc000, 0, 0x2800, 0x5800, 0x9800, 0],
];

pub struct Server {
    pub config: Config,
    pub game_dir: PathBuf,
    pub description: GameDescription,
    pub games: u32,
    pub stop_at_tick: Option<u32>,
    pub max_games: Option<u32>,
    pub autohost_restart: Duration,
    pub ownerless: bool,
    table: Vec<mandrake_rec::header::MonsterInitializer>,
    pub(crate) tfl_sync_counter: i32,
    pub(crate) tfl_survivors: Vec<mandrake_tfl_sim::MonsterInitializer>,
    pub(crate) last_players: Vec<i16>,
    pub(crate) m3_foundation_checksum: u32,
    pub(crate) m3_sync_counter: i32,
    pub(crate) m3_veterans: Vec<mandrake_rec::m3::M3MonsterInitializer>,
    pub m3_in_m2_catalog: Option<Arc<M3MapsetCatalog>>,
    pub metaserver: Option<DedicatedMetaserver>,
    pub film_prefix: Option<String>,
    pub room_signal: Option<Arc<RoomSignal>>,
    pub room_invite: Option<RoomInviteInfo>,
    pub bot_difficulty: crate::bot::BotDifficulty,
    /// The program that owns the game in place of a player.
    pub control: Option<Control>,
    peer_hash_cache: mandrake_net::plugin_transfer::HostPluginHashCache,
    rotation_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomInviteInfo {
    pub room: String,
    pub public_host: Option<String>,
}

impl RoomInviteInfo {
    pub fn chat_line(&self) -> String {
        format_room_invite_chat(&self.room, self.public_host.as_deref())
    }
}

pub const BOT_WELCOME_CHAT: &str = "AI Bots: type \".bot <num> (easy/normal/hard) (team/ffa)\" (or \"!bot ...\") in chat (.bot 0 to clear).";
pub const BOT_USAGE_CHAT: &str = "Usage: .bot <num> (easy/normal/hard) (team/ffa)";
pub const LOBBY_HELP_CHAT: &str = "Commands: .bot <num/max> (easy/normal/hard) (team/ffa), .mode <bc/koth/lmoth/stb/ter/ctf/...>, .map <4cc>, .next (or !bot, !mode, !map, !next).";

fn format_bot_status_chat(
    count: usize,
    max_bots: usize,
    diff: crate::bot::BotDifficulty,
    teamed: bool,
) -> String {
    let mode = if teamed { "team" } else { "ffa" };
    format!(
        "Bots in lobby: {count} / {max_bots} ({}, {mode}). Use .bot <num> (easy/normal/hard) (team/ffa).",
        diff.as_str()
    )
}

pub fn format_room_invite_chat(room: &str, public_host: Option<&str>) -> String {
    match public_host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(host) => format!("Room \"{room}\" - invite friends: https://{host}/join/{room}"),
        None => format!("Room \"{room}\" - share room code \"{room}\" (/join/{room})"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomPluginRef {
    pub name: String,
    pub checksum: u32,
}

#[derive(Debug, Default)]
pub struct RoomSignal {
    pub stop: AtomicBool,
    pub ready: AtomicBool,
    pub active_players: AtomicUsize,
    pub bound_port: AtomicU16,
    pub max_players: AtomicU16,
    pub exited: AtomicBool,
    pub active_plugins: std::sync::Mutex<Vec<RoomPluginRef>>,
}

pub(crate) enum Next {
    Leave,
    Lobby {
        endpoint: Endpoint,
        vets: Vec<u8>,
        start_now: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameResult {
    pub film: Option<PathBuf>,
    pub end_tick: u32,
    pub out_of_sync: usize,
    pub owner_left: bool,
    pub stopped: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hosted {
    pub games: Vec<GameResult>,
    pub timed_out: bool,
    pub refused: Vec<String>,
}

enum LobbyEnd {
    Start(NewGameData, Option<Box<Simulation>>),
    StartTfl(mandrake_rec::tfl::TflNewGame),
    StartM3(Box<mandrake_rec::m3::M3RecordingHeader>),
    TimedOut,
    OwnerLeft,
    Shutdown,
    Refused(String),
}

#[derive(Default)]
struct LobbyCarry {
    vets: Option<Vec<u8>>,
    start_now: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlayPhase {
    Active,
    ForcedEnding,
    Barrier { deserted: bool },
}

impl Server {
    pub fn new(config: Config) -> anyhow::Result<Server> {
        let game_dir = config.game_dir()?;
        Self::new_with_prepared_dir(config, game_dir)
    }

    pub fn new_with_prepared_dir(mut config: Config, game_dir: PathBuf) -> anyhow::Result<Server> {
        let mut description = config.description()?;
        let mut m3_foundation_checksum = 0;
        let mut m3_in_m2_catalog: Option<Arc<M3MapsetCatalog>> = None;
        match config.kind {
            GameKind::Tfl => {
                config.tfl_data_words = mandrake_net::tfl::film_checksums(&description);
                let name = crate::tfl_game::check_description_with_name(
                    &game_dir,
                    config.tfl_data_words,
                    &description,
                )
                .map_err(|e| anyhow!("[game]: {e} ({})", game_dir.display()))?;
                description.map_name = name;
            }
            GameKind::Myth2 => {
                let has_configured_map =
                    config.game.map.is_some() || !config.game.rotation.is_empty();
                if config.game.description_file.is_none()
                    && has_configured_map
                    && !description
                        .plugins
                        .0
                        .iter()
                        .any(mandrake_session::m3_in_m2::is_m3_virtual_net_plugin)
                    && crate::owner::check_description_with_name(&game_dir, &description).is_err()
                {
                    let mesh = FourCC::new(description.parameters.mesh);
                    let files =
                        engine_tag_files(&game_dir, &[mandrake_session::catalog::DEFAULT_MAPS]);
                    if files.missing_plugins.is_empty()
                        && let Some(path) = files.paths.last()
                        && let Ok(file) = std::fs::File::open(path)
                        && let Ok(archive) = TagArchive::from_reader(Box::new(file))
                        && archive
                            .find_tag_by_id(FourCC::new(*b"mesh"), mesh)
                            .is_some()
                    {
                        let header = archive.header();
                        let plugin_name = mandrake_tag::tag_files::plugin_name(path)
                            .map(|n| mandrake_rec::mac_roman::encode(&n))
                            .unwrap_or_else(|| {
                                mandrake_session::catalog::DEFAULT_MAPS.as_bytes().to_vec()
                            });
                        let default_maps_plugin = mandrake_net::game_description::Plugin {
                            checksum: u32::from_be_bytes(header.checksum),
                            name: plugin_name,
                            url: mandrake_net::player_data::until_nul(&header.description).to_vec(),
                        };
                        description.plugins =
                            mandrake_net::game_description::PluginList::for_entry_point(
                                Some(mandrake_common::game_options::GAMEPLAY_1_8_5 as i16),
                                &[default_maps_plugin],
                            );
                        description.parameters.plugin_count = description.plugins.0.len() as u16;
                    }
                }
                if config.experimental_m3_maps {
                    let mut sources = mandrake_m3_in_m2::discover_m3_assets_with_dirs(
                        Some(&config.m3_assets_dir),
                        Some(&config.m3_maps_dir),
                        config.myth3_data.as_deref(),
                    );
                    if config.myth3_data.is_none()
                        && sources.base.is_none()
                        && let Some(env_dir) = std::env::var_os("MYTH3_DATA_DIR")
                        && !env_dir.is_empty()
                    {
                        let env_path = PathBuf::from(env_dir);
                        sources = mandrake_m3_in_m2::discover_m3_assets_with_dirs(
                            Some(&config.m3_assets_dir),
                            Some(&config.m3_maps_dir),
                            Some(&env_path),
                        );
                    }
                    let catalog = M3MapsetCatalog::build(sources)
                        .map_err(|e| anyhow!("Myth III map catalog: {e}"))?;
                    info!(
                        "server: experimental Myth III maps enabled ({} mapset(s) indexed)",
                        catalog.mapsets.len()
                    );
                    if config.game.description_file.is_none()
                        && has_configured_map
                        && !description
                            .plugins
                            .0
                            .iter()
                            .any(mandrake_session::m3_in_m2::is_m3_virtual_net_plugin)
                        && crate::owner::check_description_with_name(&game_dir, &description)
                            .is_err()
                    {
                        let mesh = FourCC::new(description.parameters.mesh);
                        if let Some((mapset, map_entry)) = catalog
                            .mapsets
                            .iter()
                            .find_map(|ms| ms.maps.iter().find(|m| m.id == mesh).map(|m| (ms, m)))
                        {
                            description.map_name = mandrake_rec::mac_roman::encode(&map_entry.name);
                            let virtual_plugin =
                                mandrake_session::m3_in_m2::virtual_plugin_for_mapset(mapset);
                            description.plugins =
                                mandrake_net::game_description::PluginList::for_entry_point(
                                    Some(mandrake_common::game_options::GAMEPLAY_1_8_5 as i16),
                                    &[virtual_plugin],
                                );
                            description.parameters.plugin_count =
                                description.plugins.0.len() as u16;
                        }
                    }
                    m3_in_m2_catalog = Some(Arc::new(catalog));
                }
                let checksum =
                    mandrake_tag::tagset::foundation_checksum_with_metaserver(&game_dir, None)
                        .ok()
                        .flatten()
                        .unwrap_or(0);
                if config.game.description_file.is_none() || description.foundation_checksum == 0 {
                    description.foundation_checksum = checksum;
                }
                let name = crate::owner::check_description_with_name_and_m3(
                    &game_dir,
                    &description,
                    m3_in_m2_catalog.as_deref(),
                )
                .map_err(|e| anyhow!("[game]: {e} ({})", game_dir.display()))?;
                if !name.is_empty() && (has_configured_map || description.map_name.is_empty()) {
                    description.map_name = name;
                }
            }
            GameKind::Myth3 => {
                let checksum = mandrake_session::m3::m3_dir_foundation_checksum(&game_dir);
                if config.game.description_file.is_none() {
                    description.foundation_checksum = checksum;
                }
                let name =
                    crate::m3_game::check_description_with_name(&game_dir, checksum, &description)
                        .map_err(|e| anyhow!("[game]: {e} ({})", game_dir.display()))?;
                description.map_name = name;
                m3_foundation_checksum = checksum;
            }
        }
        std::fs::create_dir_all(&config.films_dir)
            .with_context(|| format!("films_dir {}", config.films_dir.display()))?;
        let metaserver = config
            .metaserver
            .clone()
            .map(|meta_cfg| DedicatedMetaserver::new(meta_cfg, &config.name, config.kind));
        Ok(Server {
            config,
            game_dir,
            description,
            games: 0,
            stop_at_tick: None,
            max_games: None,
            autohost_restart: AUTOHOST_RESTART,
            ownerless: false,
            table: Vec::new(),
            tfl_sync_counter: 0,
            tfl_survivors: Vec::new(),
            last_players: Vec::new(),
            m3_foundation_checksum,
            m3_sync_counter: 0,
            m3_veterans: Vec::new(),
            m3_in_m2_catalog,
            metaserver,
            film_prefix: None,
            room_signal: None,
            room_invite: None,
            bot_difficulty: crate::bot::BotDifficulty::Normal,
            control: None,
            peer_hash_cache: mandrake_net::plugin_transfer::HostPluginHashCache::default(),
            rotation_index: 0,
        })
    }

    pub(crate) fn update_room_players(&self, endpoint: &Endpoint) {
        if let Some(signal) = &self.room_signal {
            let count = human_player_count(endpoint);
            signal.active_players.store(count, Ordering::Release);
        }
    }

    fn sync_host_plugins(&self, endpoint: &Endpoint, description: &GameDescription) {
        let max_bytes = self.config.plugins.max_download_bytes();
        endpoint.set_peer_plugin_config(mandrake_net::plugin_transfer::PeerPluginServerConfig {
            allow_peer_uploads: self.config.plugins.allow_peer_uploads,
            max_plugin_bytes: max_bytes,
            ..mandrake_net::plugin_transfer::PeerPluginServerConfig::default()
        });
        let mut room_refs = Vec::new();
        let mut peer_shared = Vec::new();
        let offered = self.config.plugins.offered_plugins.as_deref();
        let mut active_list = description.plugins.clone();
        active_list.remove_gameplay_versions();
        for p in &active_list.0 {
            if p.checksum == 0
                || p.checksum == u32::MAX
                || mandrake_session::net::is_built_in_plugin_name(p.checksum, &p.name)
            {
                continue;
            }
            let raw_name =
                mandrake_rec::mac_roman::decode(mandrake_net::player_data::until_nul(&p.name));
            let Ok(clean_name) =
                mandrake_common::plugin_registry::sanitize_peer_plugin_filename(&raw_name)
            else {
                continue;
            };
            if let Some(allow) = offered
                && !allow.iter().any(|a| a.eq_ignore_ascii_case(&clean_name))
            {
                continue;
            }
            room_refs.push(RoomPluginRef {
                name: clean_name.clone(),
                checksum: p.checksum,
            });
            if self.config.plugins.allow_peer_uploads
                && !mandrake_session::m3_in_m2::is_m3_virtual_net_plugin(p)
                && self.config.kind == GameKind::Myth2
            {
                let files = engine_tag_files(&self.game_dir, &[clean_name.as_str()]);
                if files.missing_plugins.is_empty()
                    && let Some(path) = files.paths.last()
                    && let Ok(file) = std::fs::File::open(path)
                    && mandrake_tag::plugin_catalog::verify_myth2_plugin_reader(
                        Box::new(file),
                        &clean_name,
                        Some(p.checksum),
                        max_bytes,
                    )
                    .is_ok()
                    && let Ok(shared) = self.peer_hash_cache.load_shared_plugin(
                        clean_name,
                        p.checksum,
                        path.clone(),
                        max_bytes,
                    )
                {
                    peer_shared.push(shared);
                }
            }
        }
        if let Some(signal) = &self.room_signal {
            *signal
                .active_plugins
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = room_refs;
        }
        endpoint.set_peer_shared_plugins(peer_shared);
    }

    pub(crate) fn room_should_stop(&self) -> bool {
        self.room_signal
            .as_ref()
            .is_some_and(|signal| signal.stop.load(Ordering::Acquire))
    }

    pub(crate) fn film_name(&self) -> String {
        match &self.film_prefix {
            Some(prefix) => format!("Server Game {prefix} {}", self.games),
            None => format!("Server Game {}", self.games),
        }
    }

    fn policy(&self) -> Policy {
        Policy {
            password: self.config.game.password.as_bytes().to_vec(),
            max_players: self.description.parameters.max_players,
            kind: match self.config.kind {
                GameKind::Myth2 => PolicyKind::Myth2,
                GameKind::Tfl => PolicyKind::Tfl(self.config.tfl_data_words),
                GameKind::Myth3 => PolicyKind::Myth3(self.m3_foundation_checksum),
            },
            m3_in_m2_catalog: self.m3_in_m2_catalog.clone(),
        }
    }

    fn options(&self) -> HostOptions {
        let name = self.config.name.as_bytes();
        let mut player = PlayerData::new(name, name, COLORS);
        player.field_22 = mandrake_net::ours::SERVER_MARK;
        match self.config.kind {
            GameKind::Tfl => {
                player.version = mandrake_net::player_data::TFL_PLAYER_VERSION;
            }
            GameKind::Myth3 => {
                player.version = mandrake_net::player_data::M3_PLAYER_VERSION;
                player.build = mandrake_net::player_data::M3_BUILD_NUMBER;
            }
            GameKind::Myth2 => {}
        }
        if let Some(meta) = &self.metaserver {
            player.metaserver = 1;
            player.metaserver_id = meta.user_id().unwrap_or(0) as i32;
        }
        HostOptions {
            player: JoinRequest {
                name: name.to_vec(),
                password: Vec::new(),
                player,
            },
            password: self.config.game.password.as_bytes().to_vec(),
            description: self.description.clone(),
        }
    }

    pub fn host_one(
        &mut self,
        addr: SocketAddr,
        lobby_timeout: Option<Duration>,
    ) -> anyhow::Result<Hosted> {
        let clock = Instant::now();
        if let Some(meta) = &mut self.metaserver {
            meta.wait_initial_login(INITIAL_METASERVER_LOGIN_WAIT);
        }
        let mode = if self.config.kind == GameKind::Tfl {
            HostMode::tfl(self.config.tfl_wire)
        } else if self.metaserver.is_some() {
            HostMode::METASERVER.with_kind(self.config.kind)
        } else {
            HostMode::LAN.with_kind(self.config.kind)
        };
        let mut endpoint = Endpoint::host_at_with_mode(addr, self.options(), mode, 0)
            .map_err(|e| anyhow!("listening on {addr}: {e}"))?;
        anyhow::ensure!(
            endpoint.as_host().is_some_and(|h| h.is_dedicated()),
            "the host isn't a dedicated server's"
        );
        let d = &self.description;
        info!(
            "lobby: listening on {:?}: \"{}\", map {:?}, type {}, time limit {}, at most {} players",
            endpoint.listen_addr(),
            String::from_utf8_lossy(&d.game_name),
            String::from_utf8_lossy(&d.parameters.mesh),
            d.parameters.game_type,
            d.parameters.time_limit,
            d.parameters.max_players
        );
        let options = d.parameters.options;
        let own = endpoint.joiner().local_record().flags;
        info!("lobby: the server is player 0, record flags {own:#x}, game options {options:#x}");
        let mut owner = Owner::default();
        let mut hosted = Hosted::default();
        let mut carry = LobbyCarry::default();
        let bound_port = endpoint.listen_addr().map_or(addr.port(), |a| a.port());
        if let Some(signal) = &self.room_signal {
            signal.bound_port.store(bound_port, Ordering::Release);
            signal.max_players.store(
                u16::try_from(d.parameters.max_players.max(0)).unwrap_or(16),
                Ordering::Release,
            );
            signal
                .active_players
                .store(human_player_count(&endpoint), Ordering::Release);
            signal.ready.store(true, Ordering::Release);
        }
        let init_policy = self.policy();
        if let Some(meta) = &mut self.metaserver {
            let port = meta.advertised_port(bound_port);
            let (desc, locked) =
                metaserver_game_snapshot(endpoint.as_host().expect("a host"), &owner, &init_policy);
            meta.on_lobby_open(port, desc, locked);
        }
        loop {
            let end = self.lobby(
                &mut endpoint,
                clock,
                lobby_timeout,
                &mut owner,
                &carry,
                &mut hosted.refused,
            )?;
            let (game, preloaded) = match end {
                LobbyEnd::Start(game, sim) => (game, sim),
                LobbyEnd::StartTfl(game) => {
                    self.games += 1;
                    let (result, next) = self.play_tfl(endpoint, clock, game, &mut owner)?;
                    hosted.games.push(result);
                    match next {
                        Next::Lobby {
                            endpoint: e,
                            start_now: now,
                            ..
                        } => {
                            endpoint = e;
                            if !now
                                && owner.id().is_none()
                                && self.control.is_none()
                                && !self.config.game.rotation.is_empty()
                            {
                                self.auto_advance_rotation(&mut endpoint);
                            }
                            carry = LobbyCarry {
                                vets: Some(Vec::new()),
                                start_now: false,
                            };
                            continue;
                        }
                        Next::Leave => return Ok(hosted),
                    }
                }
                LobbyEnd::StartM3(game) => {
                    let start_policy = self.policy();
                    let lobby_players: Vec<PlayerData> = endpoint
                        .as_host()
                        .expect("a host")
                        .topology()
                        .joined()
                        .map(|p| p.data.clone())
                        .collect();
                    if let Some(meta) = &mut self.metaserver {
                        let host = endpoint.as_host().expect("a host");
                        let (desc, locked) = metaserver_game_snapshot(host, &owner, &start_policy);
                        let player_ids = metaserver_player_ids(host);
                        meta.on_game_start(desc, locked, player_ids);
                    }
                    self.games += 1;
                    let (result, next) =
                        self.play_m3(endpoint, clock, *game, lobby_players, &mut owner)?;
                    hosted.games.push(result);
                    match next {
                        Next::Lobby {
                            endpoint: e,
                            vets: v,
                            start_now: now,
                        } => {
                            endpoint = e;
                            if !now
                                && owner.id().is_none()
                                && self.control.is_none()
                                && !self.config.game.rotation.is_empty()
                            {
                                self.auto_advance_rotation(&mut endpoint);
                            }
                            let lobby_policy = self.policy();
                            if let Some(meta) = &mut self.metaserver {
                                let (desc, locked) = metaserver_game_snapshot(
                                    endpoint.as_host().expect("a host"),
                                    &owner,
                                    &lobby_policy,
                                );
                                meta.on_return_to_lobby(desc, locked);
                            }
                            carry = LobbyCarry {
                                vets: Some(v),
                                start_now: now,
                            };
                            continue;
                        }
                        Next::Leave => {
                            if let Some(meta) = &mut self.metaserver {
                                meta.on_lobby_close();
                            }
                            return Ok(hosted);
                        }
                    }
                }
                LobbyEnd::TimedOut => {
                    info!("lobby: no start in {lobby_timeout:?}");
                    hosted.timed_out = true;
                    if let Some(meta) = &mut self.metaserver {
                        meta.on_lobby_close();
                    }
                    endpoint.leave();
                    return Ok(hosted);
                }
                LobbyEnd::OwnerLeft => {
                    info!("lobby: the owner left: the game ends for everyone");
                    if let Some(meta) = &mut self.metaserver {
                        meta.on_lobby_close();
                    }
                    endpoint.leave();
                    return Ok(hosted);
                }
                LobbyEnd::Shutdown => {
                    info!("lobby: room stopped by manager");
                    if let Some(meta) = &mut self.metaserver {
                        meta.on_lobby_close();
                    }
                    endpoint.leave();
                    return Ok(hosted);
                }
                LobbyEnd::Refused(why) => {
                    if let Some(meta) = &mut self.metaserver {
                        meta.on_lobby_close();
                    }
                    endpoint.leave();
                    hosted.games.push(GameResult::refused(why));
                    return Ok(hosted);
                }
            };
            let start_policy = self.policy();
            if let Some(meta) = &mut self.metaserver {
                let host = endpoint.as_host().expect("a host");
                let (desc, locked) = metaserver_game_snapshot(host, &owner, &start_policy);
                let player_ids = metaserver_player_ids(host);
                meta.on_game_start(desc, locked, player_ids);
            }
            self.games += 1;
            let (result, next) = self.play(endpoint, clock, game, preloaded, &mut owner)?;
            hosted.games.push(result);
            match next {
                Next::Lobby {
                    endpoint: e,
                    vets: v,
                    start_now: now,
                } => {
                    endpoint = e;
                    if !now
                        && owner.id().is_none()
                        && self.control.is_none()
                        && !self.config.game.rotation.is_empty()
                    {
                        self.auto_advance_rotation(&mut endpoint);
                    }
                    let lobby_policy = self.policy();
                    if let Some(meta) = &mut self.metaserver {
                        let (desc, locked) = metaserver_game_snapshot(
                            endpoint.as_host().expect("a host"),
                            &owner,
                            &lobby_policy,
                        );
                        meta.on_return_to_lobby(desc, locked);
                    }
                    carry = LobbyCarry {
                        vets: Some(v),
                        start_now: now,
                    };
                }
                Next::Leave => {
                    if let Some(meta) = &mut self.metaserver {
                        meta.on_lobby_close();
                    }
                    return Ok(hosted);
                }
            }
        }
    }

    fn lobby(
        &mut self,
        endpoint: &mut Endpoint,
        clock: Instant,
        lobby_timeout: Option<Duration>,
        owner: &mut Owner,
        carry: &LobbyCarry,
        refused: &mut Vec<String>,
    ) -> anyhow::Result<LobbyEnd> {
        let vets = &carry.vets;
        let opened = clock.elapsed();
        let policy = self.policy();
        let cooperative = endpoint
            .as_host()
            .is_some_and(|h| h.lobby().description().parameters.options & COOPERATIVE != 0);
        let mut rule = Autohost::new(opened.as_millis() as u64);
        let mut started = false;
        let mut preloaded: Option<(NewGameData, Box<Simulation>)> = None;
        let kind = self.config.kind;
        if carry.start_now {
            let host = endpoint.as_host_mut().expect("a host");
            info!(
                "lobby: Restart: the next game starts at once (vets {} bytes)",
                vets.as_ref().map_or(0, Vec::len)
            );
            match self.start_loaded(host, vets) {
                Ok(loaded) => {
                    preloaded = loaded;
                    started = true;
                }
                Err(why) => refuse_start(host, owner, why, refused),
            }
            endpoint.flush();
        }
        let mut autohost_start: Option<(Vec<i32>, Instant, bool)> = None;
        let mut latencies_logged = Instant::now();
        {
            let host = endpoint.as_host_mut().expect("a host");
            if !carry.start_now {
                if crate::owner::human_count_on_host(host) == 0 && !host.bot_ids().is_empty() {
                    for id in host.bot_ids() {
                        host.remove_bot(id);
                    }
                    host.set_bot_evict_cap(None);
                    host.set_bot_team_mode(false);
                    self.bot_difficulty = crate::bot::BotDifficulty::Normal;
                } else {
                    let current_desc = host.lobby().description().clone();
                    crate::owner::reconcile_bots_for_description(
                        host,
                        &self.game_dir,
                        &current_desc,
                        &policy,
                        false,
                    );
                }
            }
        }
        let desc = endpoint
            .as_host()
            .expect("a host")
            .lobby()
            .description()
            .clone();
        self.sync_host_plugins(endpoint, &desc);
        loop {
            let now = clock.elapsed().as_millis() as u64;
            self.update_room_players(endpoint);
            if self.room_should_stop() {
                return Ok(LobbyEnd::Shutdown);
            }
            if lobby_timeout.is_some_and(|t| clock.elapsed() - opened > t) {
                return Ok(LobbyEnd::TimedOut);
            }
            for event in endpoint.poll(now) {
                match event {
                    Event::Configuration {
                        flags: 0,
                        code: code::START,
                        ..
                    } if started && kind == GameKind::Tfl => {
                        return Ok(match endpoint.joiner().tfl_new_game() {
                            Some(Ok(g)) => LobbyEnd::StartTfl(g),
                            other => {
                                let why = format!("no TFL new-game data at the start: {other:?}");
                                warn!(
                                    "lobby: the start is refused, every player is dropped: {why}"
                                );
                                LobbyEnd::Refused(why)
                            }
                        });
                    }
                    Event::Configuration {
                        flags: 0,
                        code: code::START,
                        ..
                    } if started && kind == GameKind::Myth3 => {
                        return Ok(match endpoint.joiner().m3_new_game() {
                            Some(Ok(g)) => LobbyEnd::StartM3(Box::new(g)),
                            other => {
                                let why =
                                    format!("no Myth III new-game data at the start: {other:?}");
                                warn!(
                                    "lobby: the start is refused, every player is dropped: {why}"
                                );
                                LobbyEnd::Refused(why)
                            }
                        });
                    }
                    Event::Configuration {
                        flags: 0,
                        code: code::START,
                        ..
                    } if started => {
                        let game = match endpoint.joiner().new_game_data() {
                            Some(Ok(g)) => g,
                            other => {
                                let why = format!("no new-game data at the start: {other:?}");
                                warn!(
                                    "lobby: the start is refused, every player is dropped: {why}"
                                );
                                return Ok(LobbyEnd::Refused(why));
                            }
                        };
                        endpoint.joiner_mut().new_map();
                        info!("game: starts, seed {:#x}", game.seed());
                        let sim = match preloaded.take() {
                            Some((g, sim)) if g == game => Some(sim),
                            Some(_) => {
                                warn!(
                                    "game: the start's new-game data isn't the one the map was \
                                     loaded from: it is loaded again"
                                );
                                None
                            }
                            None => None,
                        };
                        return Ok(LobbyEnd::Start(game, sim));
                    }
                    Event::Chat { ref chat, .. }
                        if mandrake_net::player_data::until_nul(&chat.name) == autohost::NAME =>
                    {
                        if let Some((_, _, back)) = &mut autohost_start {
                            *back = true;
                        }
                        log_event(&event);
                    }
                    other => log_event(&other),
                }
            }
            let mut meta_dirty = false;
            let mut plugins_dirty = false;
            let host = endpoint.as_host_mut().expect("a host");
            for e in host.take_events() {
                match e {
                    HostEvent::Ours {
                        from,
                        ours: Ours::Game { kind },
                    } => owner.game(from, kind),
                    HostEvent::Ours {
                        from,
                        ours: Ours::Hello { version },
                    } => {
                        let in_lobby = !started
                            && autohost_start.is_none()
                            && !self.ownerless
                            && self.control.is_none();
                        owner.hello(host, from, version, in_lobby, self.config.kind);
                        if owner.id().is_some()
                            && let Some(Action::Say(text)) = rule.abort()
                        {
                            info!("lobby: Autohost: {text}");
                            host.chat_as(autohost::NAME, text.as_bytes());
                        }
                        if let Some(url) = self.config.effective_download_url() {
                            host.send_ours(from, Ours::Downloads(url.as_bytes().to_vec()));
                        }
                    }
                    HostEvent::Ours { from, ours } => {
                        if owner.request(host, &self.game_dir, &policy, from, ours) {
                            meta_dirty = true;
                            plugins_dirty = true;
                        }
                    }
                    HostEvent::ConfigurationRequest {
                        from,
                        code: code::START,
                        ..
                    } if owner.is(from) && !started => {
                        let kind = self.config.kind;
                        let unready: Vec<u8> = host
                            .topology()
                            .joined()
                            .filter(|p| {
                                p.id != 0
                                    && p.id != u16::from(from)
                                    && !autohost::counts_ready(kind, p.data.ready)
                            })
                            .map(|p| p.id as u8)
                            .collect();
                        if unready.is_empty() {
                            info!(
                                "lobby: the owner's Start (after a game: {}, vets {} bytes)",
                                vets.is_some(),
                                vets.as_ref().map_or(0, Vec::len)
                            );
                            match self.start_loaded(host, vets) {
                                Ok(loaded) => {
                                    preloaded = loaded;
                                    started = true;
                                }
                                Err(why) => refuse_start(host, owner, why, refused),
                            }
                        } else {
                            warn!("lobby: the owner's Start refused: {unready:?} aren't ready");
                        }
                    }
                    HostEvent::Joined { id, .. } => {
                        meta_dirty = true;
                        if !started {
                            self.send_lobby_welcome(host, id);
                            if id != 0 && !host.is_bot(id) && !host.bot_ids().is_empty() {
                                let current_desc = host.lobby().description().clone();
                                crate::owner::reconcile_bots_for_description(
                                    host,
                                    &self.game_dir,
                                    &current_desc,
                                    &policy,
                                    true,
                                );
                            }
                        }
                        log_host_event("", &e, None);
                    }
                    HostEvent::PlayerChanged { id } => {
                        if !started && id != 0 && !host.is_bot(id) && !host.bot_ids().is_empty() {
                            let current_desc = host.lobby().description().clone();
                            if crate::owner::reconcile_bots_for_description(
                                host,
                                &self.game_dir,
                                &current_desc,
                                &policy,
                                true,
                            ) {
                                meta_dirty = true;
                            }
                        }
                        log_host_event("", &e, None);
                    }
                    HostEvent::PlayerLeft { id, joined, .. } => {
                        let was_owner = owner.left(id);
                        log_host_event("", &e, None);
                        if was_owner {
                            return Ok(LobbyEnd::OwnerLeft);
                        }
                        if joined {
                            meta_dirty = true;
                            if !started && id != 0 && !host.bot_ids().is_empty() {
                                let current_desc = host.lobby().description().clone();
                                crate::owner::reconcile_bots_for_description(
                                    host,
                                    &self.game_dir,
                                    &current_desc,
                                    &policy,
                                    false,
                                );
                            }
                        }
                    }
                    HostEvent::Chat { from, ref chat } => {
                        if !started
                            && autohost_start.is_none()
                            && let Some(arg) = parse_bot_chat_command(chat)
                        {
                            if let Some(control) = &self.control {
                                // The controller decides who may: it answers with Command::Bots.
                                // Clients whisper .bot to the server, so it goes on whoever it was to.
                                control.chat(from, &chat.text);
                            } else if self.handle_lobby_bot_chat(host, owner, Some(from), &arg, now)
                            {
                                meta_dirty = true;
                            }
                        } else if !started
                            && autohost_start.is_none()
                            && self.control.is_none()
                            && parse_help_chat_command(chat)
                        {
                            self.handle_lobby_help_chat(host, from);
                        } else if !started
                            && autohost_start.is_none()
                            && self.control.is_none()
                            && let Some(arg) = parse_mode_chat_command(chat)
                        {
                            if self.handle_lobby_mode_chat(host, owner, &mut rule, from, &arg) {
                                meta_dirty = true;
                                plugins_dirty = true;
                            }
                        } else if !started
                            && autohost_start.is_none()
                            && self.control.is_none()
                            && let Some(arg) = parse_map_chat_command(chat)
                        {
                            if self.handle_lobby_map_chat(host, owner, &mut rule, from, &arg) {
                                meta_dirty = true;
                                plugins_dirty = true;
                            }
                        } else if !started
                            && autohost_start.is_none()
                            && self.control.is_none()
                            && parse_next_chat_command(chat)
                        {
                            if self.handle_lobby_next_chat(host, owner, &mut rule, from) {
                                meta_dirty = true;
                                plugins_dirty = true;
                            }
                        } else {
                            log_host_event("", &e, None);
                            if let Some(control) = &self.control {
                                lobby_chat(control, from, chat);
                            }
                        }
                    }
                    other => log_host_event("", &other, None),
                }
            }
            if !started
                && crate::owner::human_count_on_host(host) == 0
                && !host.bot_ids().is_empty()
            {
                for bot_id in host.bot_ids() {
                    host.remove_bot(bot_id);
                }
                host.set_bot_evict_cap(None);
                host.set_bot_team_mode(false);
                self.bot_difficulty = crate::bot::BotDifficulty::Normal;
                let _ = rule.abort();
                autohost_start = None;
                meta_dirty = true;
            }
            if host.bot_ids().is_empty() && host.bot_evict_cap().is_some() {
                host.set_bot_evict_cap(None);
            }
            while let Some(request) = self.control.as_mut().and_then(Control::next_request) {
                let result = match &request.command {
                    Command::Start { drop_unready } if !started => {
                        match unready_players(host, self.config.kind) {
                            ids if !ids.is_empty() && !drop_unready => {
                                Err(format!("players {ids:?} aren't ready"))
                            }
                            ids => {
                                for id in ids {
                                    info!("lobby: player {id} isn't ready: removed");
                                    host.kick(id);
                                }
                                match self.start_loaded(host, vets) {
                                    Ok(loaded) => {
                                        info!("lobby: the controller's Start");
                                        preloaded = loaded;
                                        started = true;
                                        Ok(serde_json::Value::Null)
                                    }
                                    Err(why) => {
                                        warn!("lobby: the controller's Start refused: {why}");
                                        Err(why)
                                    }
                                }
                            }
                        }
                    }
                    Command::Bots { player, arg } if !started => {
                        if self.handle_lobby_bot_chat(host, &Owner::default(), *player, arg, now) {
                            meta_dirty = true;
                        }
                        Ok(serde_json::Value::Null)
                    }
                    Command::Close if !started => {
                        if let Some(control) = &mut self.control {
                            control.closed = true;
                            control.reply(&request, Ok(serde_json::Value::Null));
                        }
                        return Ok(LobbyEnd::Shutdown);
                    }
                    _ if started => Err("the game is starting".to_owned()),
                    command => {
                        let changed = matches!(
                            command,
                            Command::Game(_) | Command::Lock { .. } | Command::Password { .. }
                        );
                        let result = self.lobby_command(host, owner, command);
                        if changed && result.is_ok() {
                            meta_dirty = true;
                            plugins_dirty = true;
                        }
                        result
                    }
                };
                if let Some(control) = &self.control {
                    control.reply(&request, result);
                }
            }
            let password = !self.config.game.password.is_empty();
            if let Some(control) = &mut self.control {
                let phase = if started { "starting" } else { "lobby" };
                control.update(meta_dirty, || {
                    control::state(host, phase, self.games, password)
                });
            }
            let line_passed_on = autohost_start
                .as_ref()
                .is_some_and(|(_, said, back)| *back || said.elapsed() >= AUTOHOST_LINE_WAIT);
            if line_passed_on && let Some((unready, _, _)) = autohost_start.take() {
                for id in unready {
                    info!("lobby: player {id} isn't ready: removed");
                    host.kick(id as u8);
                }
                match self.start_loaded(host, vets) {
                    Ok(loaded) => {
                        preloaded = loaded;
                        started = true;
                        info!("lobby: Start");
                    }
                    Err(why) => {
                        refuse_start(host, owner, why, refused);
                        rule = Autohost::new(clock.elapsed().as_millis() as u64);
                    }
                }
            } else if owner.id().is_none()
                && !started
                && autohost_start.is_none()
                && self.control.is_none()
            {
                let seats: Vec<Seat> = host
                    .topology()
                    .joined()
                    .map(|p| Seat {
                        id: i32::from(p.id),
                        team: p.data.team,
                        ready: autohost::counts_ready(self.config.kind, p.data.ready),
                        bot: is_any_bot_record(&p.data),
                    })
                    .collect();
                for action in rule.poll(now, &seats, 0, cooperative) {
                    match action {
                        Action::Say(text) => {
                            info!("lobby: Autohost: {text}");
                            host.chat_as(autohost::NAME, text.as_bytes());
                        }
                        Action::Start { unready } => {
                            autohost_start = Some((unready, Instant::now(), false))
                        }
                    }
                }
            }
            if plugins_dirty {
                let updated_desc = endpoint
                    .as_host()
                    .expect("a host")
                    .lobby()
                    .description()
                    .clone();
                self.sync_host_plugins(endpoint, &updated_desc);
            }
            if let Some(meta) = &mut self.metaserver {
                let (accepting, update) = {
                    let host = endpoint.as_host().expect("a host");
                    let accepting = !started && host.topology().accepting();
                    let update = meta_dirty.then(|| metaserver_game_snapshot(host, owner, &policy));
                    (accepting, update)
                };
                if let Some((desc, locked)) = update {
                    meta.update_game(desc, locked);
                }
                meta.poll(Some(endpoint), accepting);
            }
            endpoint.flush();
            if latencies_logged.elapsed() >= LATENCY_LOG {
                latencies_logged = Instant::now();
                log_round_trips(endpoint);
            }
            endpoint.wait(LOBBY_POLL);
        }
    }

    fn play(
        &mut self,
        endpoint: Endpoint,
        clock: Instant,
        game: NewGameData,
        preloaded: Option<Box<Simulation>>,
        owner: &mut Owner,
    ) -> anyhow::Result<(GameResult, Next)> {
        self.record_last_players(&endpoint);
        let options = endpoint
            .as_host()
            .map_or(0, |h| h.lobby().description().parameters.options);
        let carry_vets = (options & CARRY_VETERANS) != 0 && (options & VETERANS) != 0;
        if !carry_vets {
            self.table.clear();
        }
        let mut sim = match preloaded {
            Some(sim) => *sim,
            None => {
                let header = mandrake_net::client::film(game.clone(), &[], 0, b"Network Game");
                let loading = Instant::now();
                match start_sim_with_m3(
                    &header,
                    &self.game_dir,
                    &self.table,
                    self.m3_in_m2_catalog.as_deref(),
                ) {
                    Ok(sim) => {
                        info!(
                            "game: the map is loaded in {} ms",
                            loading.elapsed().as_millis()
                        );
                        sim
                    }
                    Err(e) => {
                        let why = format!("{e:#}");
                        warn!("game: the start is refused, every player is dropped: {why}");
                        endpoint.leave();
                        return Ok((GameResult::refused(why), Next::Leave));
                    }
                }
            }
        };
        sim.recorded_commands = Some(Vec::new());
        if let Some(meta) = &mut self.metaserver {
            meta.on_sim_loaded(&sim, &game, &self.table);
        }
        let mut net = Net::new(endpoint, clock);
        net.core.map_loaded();
        let bot_ids = net.endpoint().bot_ids();
        let bot_overrides = if bot_ids.is_empty() {
            crate::bot::BotOverrides::default()
        } else {
            let header = mandrake_net::client::film(game.clone(), &[], 0, b"Network Game");
            let (mesh_id, plugin_paths) = match Recording::from_bytes(&header) {
                Ok(rec) => {
                    let plugins: Vec<&str> = rec
                        .header
                        .active_plugins
                        .iter()
                        .filter(|p| !mandrake_m3_in_m2::is_m3_virtual_url(&p.url))
                        .map(|p| p.name.as_str())
                        .collect();
                    let paths = if plugins.is_empty() {
                        Vec::new()
                    } else {
                        let base_len = engine_tag_files(&self.game_dir, &[]).paths.len();
                        engine_tag_files(&self.game_dir, &plugins)
                            .paths
                            .into_iter()
                            .skip(base_len)
                            .collect()
                    };
                    (rec.header.mesh_tag_id, paths)
                }
                Err(_) => (FourCC::new([0; 4]), Vec::new()),
            };
            crate::bot::resolve_bot_overrides(
                &self.game_dir,
                mesh_id,
                &plugin_paths,
                self.config.bot_params.as_deref(),
                self.config.bot_policy.as_deref(),
            )
        };
        let mut bot_roster = crate::bot::BotMatchRoster::from_world_view_with_overrides(
            &crate::bot::Myth2WorldView::new(&sim),
            game.seed(),
            &bot_ids,
            GameKind::Myth2,
            self.bot_difficulty,
            &bot_overrides,
        );
        let mut next_bot_tick = 0u32;
        let mut speed = GameSpeed::new(GameMode::Network, false, NORMAL_INDEX);
        let mut polls_clock = PollClock::new(net.core.elapsed());
        let mut film: Option<PathBuf> = None;
        let mut phase = PlayPhase::Active;
        let mut stop = Stop::default();
        let mut owner_notified = false;
        let mut close = false;
        let password = !self.config.game.password.is_empty();
        let make_result = |sim: &Simulation,
                           film: Option<PathBuf>,
                           owner_left: bool,
                           stopped: Option<String>| GameResult {
            film,
            end_tick: sim.current_tick,
            out_of_sync: sim.out_of_sync.len(),
            owner_left,
            stopped,
        };
        loop {
            let begun = Instant::now();
            if net.poll(&mut sim, owner) {
                info!("game: begins");
                polls_clock = PollClock::new(net.core.elapsed());
                if net.step_bots_for_tick(
                    &mut bot_roster,
                    &mut next_bot_tick,
                    &sim,
                    phase,
                    self.stop_at_tick,
                    self.room_should_stop(),
                ) {
                    let _ = net.poll(&mut sim, owner);
                }
            }
            if let Some(kind) = net.force_end.take() {
                net.owner_force_end(&mut sim, owner, kind, stop.why.is_some());
            }
            if let Some(control) = &mut self.control {
                for (player, text) in net.said.drain(..) {
                    control.chat(player, &text);
                }
                while let Some(request) = control.next_request() {
                    let result = match &request.command {
                        Command::State => {
                            control.resend();
                            Ok(serde_json::Value::Null)
                        }
                        Command::Say {
                            text, player: None, ..
                        } => net.say(text),
                        Command::Boot { player } => net.boot(*player),
                        Command::End => net
                            .controller_end(&mut sim)
                            .then_some(serde_json::Value::Null)
                            .ok_or_else(|| "the game can't be ended now".to_owned()),
                        Command::Close => {
                            close = true;
                            control.closed = true;
                            Ok(serde_json::Value::Null)
                        }
                        _ => Err("not in a game".to_owned()),
                    };
                    control.reply(&request, result);
                }
                control.update(false, || {
                    control::state(net.host(), "game", self.games, password)
                });
            }
            let polls = if net.core.started {
                polls_clock.polls(net.core.elapsed())
            } else {
                0
            };
            let mut frame = net.core.frame(
                &mut SimNet(&mut sim),
                &mut Pace {
                    speed: &mut speed,
                    gate: &mut net.gate,
                },
                polls,
            );
            let mut bot_sent = false;
            while frame.next_body(&mut SimNet(&mut sim)) {
                if net.step_bots_for_tick(
                    &mut bot_roster,
                    &mut next_bot_tick,
                    &sim,
                    phase,
                    self.stop_at_tick,
                    self.room_should_stop(),
                ) {
                    bot_sent = true;
                }
                log_tick_commands(&sim);
                sim.step();
                if net.step_bots_for_tick(
                    &mut bot_roster,
                    &mut next_bot_tick,
                    &sim,
                    phase,
                    self.stop_at_tick,
                    self.room_should_stop(),
                ) {
                    bot_sent = true;
                }
            }
            let step = frame.step;
            net.after_batch(&mut sim, step);
            if bot_sent {
                let _ = net.poll(&mut sim, owner);
            }
            self.update_room_players(&net.core.endpoint);
            if let Some(meta) = &mut self.metaserver {
                if let Some(cmds) = sim.recorded_commands.as_deref() {
                    meta.on_sim_commands(cmds);
                }
                meta.poll(None, false);
            }
            if (close || self.room_should_stop()) && stop.why.is_none() {
                stop.why = Some("room stopped".to_owned());
                let end = sim.current_tick;
                film = self.write_film(&game, &mut sim, end);
                if let Some(meta) = &mut self.metaserver {
                    meta.on_game_end(&sim, &game, end);
                }
                log_out_of_sync(&sim);
                net.core.endpoint.leave();
                return Ok((
                    make_result(&sim, film, net.owner_left, stop.why),
                    Next::Leave,
                ));
            }
            if self.stop_at_tick.is_some_and(|t| sim.current_tick >= t) && sim.engine_stop.is_none()
            {
                sim.engine_stop = Some(mandrake_sim::engine_rng::Unmodelled::new(
                    0,
                    "a stop given by the test (stop_at_tick)",
                ));
            }
            let game_over = sim.engine.game.game_over;
            let in_barrier = matches!(phase, PlayPhase::Barrier { .. });
            if let (Some(why), None, false) = (&sim.engine_stop, &stop.why, game_over || in_barrier)
            {
                let why = why.to_string();
                warn!(
                    "game: the sim stopped at {why}, tick {}: the game ends for everyone",
                    sim.current_tick
                );
                let sent = phase == PlayPhase::ForcedEnding
                    || (net.core.started && stop.send_forced_end(&mut net));
                stop.why = Some(why);
                if sent {
                    phase = PlayPhase::ForcedEnding;
                } else {
                    warn!("game: no forced end can be sent: every player is dropped");
                    let end = sim.current_tick;
                    film = self.write_film(&game, &mut sim, end);
                    if let Some(meta) = &mut self.metaserver {
                        meta.on_game_end(&sim, &game, end);
                    }
                    log_out_of_sync(&sim);
                    net.core.endpoint.leave();
                    return Ok((make_result(&sim, film, false, stop.why), Next::Leave));
                }
            }
            if phase == PlayPhase::ForcedEnding
                && stop.due(net.forced_end_stamped)
                && !net.core.is_over()
            {
                let end = net
                    .forced_end_tick
                    .map_or(sim.current_tick, |t| t.max(sim.current_tick));
                film = self.write_film(&game, &mut sim, end);
                if let Some(meta) = &mut self.metaserver {
                    meta.on_game_end(&sim, &game, end);
                }
                net.core.map_over();
                phase = PlayPhase::Barrier { deserted: false };
            }
            if net.owner_left && !owner_notified {
                owner_notified = true;
                info!(
                    "game: the owner left at tick {}: the game ends for everyone",
                    sim.current_tick
                );
                if !game_over
                    && phase == PlayPhase::Active
                    && net.core.started
                    && stop.send_forced_end(&mut net)
                {
                    info!("game: the forced end goes out for the owner's leaving");
                    phase = PlayPhase::ForcedEnding;
                }
            }
            if owner_notified && !game_over && phase == PlayPhase::Active {
                let end = sim.current_tick;
                film = self.write_film(&game, &mut sim, end);
                if let Some(meta) = &mut self.metaserver {
                    meta.on_game_end(&sim, &game, end);
                }
                log_out_of_sync(&sim);
                net.core.endpoint.leave();
                return Ok((make_result(&sim, film, true, stop.why), Next::Leave));
            }
            if !matches!(phase, PlayPhase::Barrier { .. }) {
                let deserted =
                    phase == PlayPhase::Active && net.core.started && alone(&net.core.endpoint);
                if game_over || deserted {
                    if deserted {
                        info!(
                            "game: every player has left at tick {}: the game ends",
                            sim.current_tick
                        );
                    }
                    let end = sim.current_tick;
                    film = self.write_film(&game, &mut sim, end);
                    if let Some(meta) = &mut self.metaserver {
                        meta.on_game_end(&sim, &game, end);
                    }
                    net.core.map_over();
                    phase = PlayPhase::Barrier { deserted };
                }
            }
            let done = net.core.ended
                || matches!(
                    phase,
                    PlayPhase::Barrier { deserted }
                        if net.core.end_given_up()
                            || deserted
                            || (stop.sent.is_some() && alone(&net.core.endpoint))
                );
            if done {
                let oos = sim.out_of_sync.len();
                info!(
                    "game: done at tick {}: {} commands received, {} sent, {} out of sync",
                    sim.current_tick, net.core.received, net.core.sent, oos
                );
                log_out_of_sync(&sim);
                let owner_left = net.owner_left;
                let result = make_result(&sim, film, owner_left, stop.why);
                let forced = sim.net.as_ref().map_or(0, |n| n.forced_end);
                let more = self.max_games.is_none_or(|n| self.games < n);
                let close_requested = should_skip_postgame_for_close(
                    close,
                    self.control.as_ref().is_some_and(|c| c.closed),
                    self.room_should_stop(),
                );
                let (restart, start_now) = if close_requested {
                    (false, false)
                } else if !owner_left
                    && !alone(&net.core.endpoint)
                    && more
                    && forced == FORCED_RESTART
                {
                    info!("game: Restart: no endi, the next game starts at once");
                    (true, true)
                } else {
                    let mut post = Myth2Postgame {
                        net: &mut net,
                        metaserver: self.metaserver.as_mut(),
                        room_signal: self.room_signal.as_deref(),
                    };
                    if let Some(control) = &mut self.control {
                        control.event(serde_json::json!({
                            "event": "game_end",
                            "film": result.film,
                            "ticks": result.end_tick,
                            "out_of_sync": result.out_of_sync,
                            "stopped": result.stopped,
                        }));
                    }
                    let restart = match &mut self.control {
                        Some(control) if more && !alone(post.endpoint()) => {
                            postgame_with_controller(
                                &mut post, control, owner, self.games, password,
                            )
                        }
                        _ => run_postgame(
                            &mut post,
                            owner,
                            owner_left,
                            more,
                            self.games,
                            self.autohost_restart,
                        ),
                    };
                    (restart, false)
                };
                self.table = sim.monster_initializers();
                if restart {
                    let vets = mandrake_rec::writer::initializer_block(&self.table);
                    return Ok((
                        result,
                        Next::Lobby {
                            endpoint: net.core.endpoint,
                            vets,
                            start_now,
                        },
                    ));
                }
                net.core.endpoint.leave();
                return Ok((result, Next::Leave));
            }
            if let Some(rest) = FRAME.checked_sub(begun.elapsed()) {
                net.core.endpoint.wait(rest);
            }
        }
    }

    fn set_password_flag(&mut self) {
        if self.config.game.password.is_empty() {
            self.description.flags &= !FLAG_PASSWORD;
        } else {
            self.description.flags |= FLAG_PASSWORD;
        }
    }

    fn lobby_command(
        &mut self,
        host: &mut mandrake_net::endpoint::Host,
        owner: &mut Owner,
        command: &Command,
    ) -> Result<serde_json::Value, String> {
        match command {
            Command::State => {
                if let Some(control) = &mut self.control {
                    control.resend();
                }
            }
            Command::Game(change) => {
                let mut d = change.apply(host.lobby().description(), &self.game_dir)?;
                d.map_name = crate::owner::check_description_with_name_and_m3(
                    &self.game_dir,
                    &d,
                    self.m3_in_m2_catalog.as_deref(),
                )?;
                info!(
                    "lobby: the controller's game: map {:?}, type {}, time limit {}",
                    String::from_utf8_lossy(&d.parameters.mesh),
                    d.parameters.game_type,
                    d.parameters.time_limit
                );
                self.description = d;
                self.set_password_flag();
                host.set_options(self.description.clone());
                let policy = self.policy();
                crate::owner::reconcile_bots_for_description(
                    host,
                    &self.game_dir,
                    &self.description,
                    &policy,
                    true,
                );
            }
            Command::Boot { player } => {
                boot(host, *player)?;
            }
            Command::Lock { locked } => host.set_accepting(!locked),
            Command::Password { password } => {
                if !password.is_ascii() || password.len() > PASSWORD_MAX {
                    return Err(format!(
                        "password: at most {PASSWORD_MAX} characters, ASCII only"
                    ));
                }
                self.config.game.password.clone_from(password);
                self.set_password_flag();
                owner.set_password(host, password.clone().into_bytes());
            }
            Command::Say { text, player, name } => {
                say(host, text, *player, name.as_deref())?;
            }
            Command::Anonymous { aliases } => {
                let aliases = crate::control::AliasSpec::to_aliases(aliases)?;
                info!(
                    "lobby: the controller's anonymous: {}",
                    aliases.as_ref().map_or(0, Vec::len)
                );
                host.set_aliases(aliases);
            }
            Command::End | Command::Lobby => return Err("no game is running".to_owned()),
            Command::Maps | Command::Start { .. } | Command::Close | Command::Bots { .. } => {
                return Err("not now".to_owned());
            }
        }
        Ok(serde_json::Value::Null)
    }

    pub(crate) fn record_last_players(&mut self, endpoint: &Endpoint) {
        self.last_players = endpoint
            .as_host()
            .map(|h| {
                h.topology()
                    .joined()
                    .filter(|p| p.id != 0)
                    .map(|p| p.id as i16)
                    .collect()
            })
            .unwrap_or_default();
    }

    fn prepare_start_veterans(
        &self,
        host: &mut mandrake_net::endpoint::Host,
        vets: &Option<Vec<u8>>,
    ) {
        let cooperative = host.lobby().description().parameters.options & COOPERATIVE != 0;
        let roster_sensitive = self.config.kind == GameKind::Tfl || !cooperative;
        let mut after_game = vets.is_some();
        let mut carried_vets = vets.clone();
        if after_game && roster_sensitive {
            let mut now: Vec<i16> = host
                .topology()
                .joined()
                .filter(|p| p.id != 0)
                .map(|p| p.id as i16)
                .collect();
            let mut last = self.last_players.clone();
            now.sort_unstable();
            last.sort_unstable();
            if now != last {
                info!(
                    "lobby: the players aren't the last game's ({last:?}, now {now:?}): no veterans"
                );
                after_game = false;
                carried_vets = None;
            }
        }
        host.set_after_game(after_game);
        host.set_vets(carried_vets);
    }

    fn start_loaded(
        &self,
        host: &mut mandrake_net::endpoint::Host,
        vets: &Option<Vec<u8>>,
    ) -> Result<Option<(NewGameData, Box<Simulation>)>, String> {
        self.prepare_start_veterans(host, vets);
        let ticks = machine_ticks(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default(),
        );
        if self.config.kind == GameKind::Tfl {
            crate::tfl_game::check_description(
                &self.game_dir,
                self.config.tfl_data_words,
                host.lobby().description(),
            )?;
            host.start(ticks);
            return Ok(None);
        }
        if self.config.kind == GameKind::Myth3 {
            crate::m3_game::check_description(
                &self.game_dir,
                self.m3_foundation_checksum,
                host.lobby().description(),
            )?;
            match host.m3_start_preview(ticks) {
                Some(Ok(_)) => {}
                other => {
                    return Err(format!(
                        "no Myth III new-game data for the start: {other:?}"
                    ));
                }
            }
            host.start(ticks);
            return Ok(None);
        }
        let game = match host.start_preview(ticks) {
            Some(Ok(g)) => g,
            other => return Err(format!("no new-game data for the start: {other:?}")),
        };
        let header = mandrake_net::client::film(game.clone(), &[], 0, b"Network Game");
        let loading = Instant::now();
        let options = host.lobby().description().parameters.options;
        let carry_vets = (options & CARRY_VETERANS) != 0 && (options & VETERANS) != 0;
        let carried: &[mandrake_rec::header::MonsterInitializer] =
            if carry_vets { &self.table } else { &[] };
        let sim = start_sim_with_m3(
            &header,
            &self.game_dir,
            carried,
            self.m3_in_m2_catalog.as_deref(),
        )
        .map_err(|e| format!("{e:#}"))?;
        info!(
            "lobby: the map is loaded in {} ms, before the Start",
            loading.elapsed().as_millis()
        );
        host.start(ticks);
        Ok(Some((game, Box::new(sim))))
    }

    fn write_film(
        &self,
        game: &NewGameData,
        sim: &mut Simulation,
        end_tick: u32,
    ) -> Option<PathBuf> {
        let commands = sim.recorded_commands.clone().unwrap_or_default();
        let mut recorder = mandrake_rec::writer::Recorder::new(game.clone(), &self.table);
        for c in &commands {
            recorder.record_packet(c);
        }
        let data = recorder.finish(end_tick);
        let name = self.film_name();
        let file = mandrake_rec::writer::film_file(
            name.as_bytes(),
            mandrake_rec::writer::subgroup_for_name(name.as_bytes(), &[]),
            &data,
        );
        let path = self.save_film("m2rec", &file, end_tick, commands.len())?;
        let ended_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let film_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let map_name = crate::stats::decode_myth2_text(&self.description.map_name);
        let summary = crate::stats::build_match_summary(
            sim,
            Some(game),
            crate::stats::MatchSummaryMeta {
                film: film_name,
                ended_unix,
                game_name: &self.config.name,
                map_tag: None,
                map_name: (!map_name.is_empty()).then_some(map_name.as_str()),
                bot_difficulty: Some(self.bot_difficulty.as_str()),
            },
        );
        if let Err(e) = crate::stats::write_match_summary(&path, &summary) {
            warn!(
                "game: could not write match stats sidecar for {}: {e}",
                path.display()
            );
        }
        Some(path)
    }

    pub(crate) fn save_film(
        &self,
        ext: &str,
        data: &[u8],
        end_tick: u32,
        commands: usize,
    ) -> Option<PathBuf> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let file_name = match &self.film_prefix {
            Some(prefix) => format!("{prefix}-{:03}-{stamp}.{ext}", self.games),
            None => format!("{:03}-{stamp}.{ext}", self.games),
        };
        let path = self.config.films_dir.join(file_name);
        match std::fs::write(&path, data) {
            Ok(()) => {
                info!(
                    "game: the film ends at tick {end_tick} with {commands} commands: {}",
                    path.display()
                );
                Some(path)
            }
            Err(e) => {
                warn!("game: could not write film {}: {e}", path.display());
                None
            }
        }
    }

    fn send_lobby_welcome(&self, host: &mut mandrake_net::endpoint::Host, id: u8) {
        if id == 0 || host.is_bot(id) {
            return;
        }
        let to = ChatTo::Player(u16::from(id));
        if let Some(invite) = &self.room_invite {
            let line = invite.chat_line();
            info!("lobby: room invite to player {id}: {line}");
            host.chat_as_to(crate::owner::SERVER_NAME, to, line.as_bytes());
        }
        if crate::owner::bots_supported_for_kind(self.config.kind) {
            host.chat_as_to(crate::owner::SERVER_NAME, to, BOT_WELCOME_CHAT.as_bytes());
        }
        if let Some(msg) = &self.config.lobby_message {
            let encoded = mandrake_rec::mac_roman::encode(msg);
            host.chat_as_to(crate::owner::SERVER_NAME, to, &encoded);
        }
    }

    fn check_lobby_description(&self, d: &GameDescription) -> Result<Vec<u8>, String> {
        match self.config.kind {
            GameKind::Myth2 => crate::owner::check_description_with_name_and_m3(
                &self.game_dir,
                d,
                self.m3_in_m2_catalog.as_deref(),
            ),
            GameKind::Tfl => crate::tfl_game::check_description_with_name(
                &self.game_dir,
                self.config.tfl_data_words,
                d,
            ),
            GameKind::Myth3 => crate::m3_game::check_description_with_name(
                &self.game_dir,
                self.m3_foundation_checksum,
                d,
            ),
        }
    }

    fn handle_lobby_help_chat(&self, host: &mut mandrake_net::endpoint::Host, from: u8) {
        let is_human = host
            .topology()
            .player(from)
            .is_some_and(|p| p.id != 0 && !is_bot_record(&p.data));
        if !is_human {
            return;
        }
        host.chat_as_to(
            crate::owner::SERVER_NAME,
            ChatTo::Player(u16::from(from)),
            LOBBY_HELP_CHAT.as_bytes(),
        );
    }

    fn handle_lobby_mode_chat(
        &mut self,
        host: &mut mandrake_net::endpoint::Host,
        owner: &Owner,
        autohost: &mut Autohost,
        from: u8,
        arg: &str,
    ) -> bool {
        let is_human = host
            .topology()
            .player(from)
            .is_some_and(|p| p.id != 0 && !is_bot_record(&p.data));
        if !is_human {
            return false;
        }
        let whisper = ChatTo::Player(u16::from(from));
        let trimmed = arg.trim();
        if trimmed.is_empty() || is_bot_help_token(trimmed) {
            let current =
                crate::bot::trace::game_type_name(host.lobby().description().parameters.game_type);
            let line = format!(
                "Current mode: {current}. Modes: bc, stb, lmoth, scav, rally, ctf, bop, ter, cap, koth, stampede, ass, hunt."
            );
            host.chat_as_to(crate::owner::SERVER_NAME, whisper, line.as_bytes());
            return false;
        }
        if owner.id().is_some() && !owner.is(from) {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                b"Only the game owner can change the game mode.",
            );
            return false;
        }
        let Some(mode_id) = parse_game_mode(trimmed) else {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                b"Unknown mode. Modes: bc, stb, lmoth, scav, rally, ctf, bop, ter, cap, koth, stampede, ass, hunt (or 0-12).",
            );
            return false;
        };
        let mut d = host.lobby().description().clone();
        d.parameters.game_type = mode_id;
        match self.check_lobby_description(&d) {
            Ok(map_name) => {
                if !map_name.is_empty() {
                    d.map_name = map_name;
                }
                self.description = d;
                self.set_password_flag();
                host.set_options(self.description.clone());
                let policy = self.policy();
                crate::owner::reconcile_bots_for_description(
                    host,
                    &self.game_dir,
                    &self.description,
                    &policy,
                    true,
                );
                if let Some(Action::Say(text)) = autohost.abort() {
                    info!("lobby: Autohost: {text}");
                    host.chat_as(autohost::NAME, text.as_bytes());
                }
                let name = crate::bot::trace::game_type_name(mode_id);
                let line = format!("Game type set to {name}.");
                info!("lobby: player {from} set mode to {name} ({mode_id})");
                host.chat_as(crate::owner::SERVER_NAME, line.as_bytes());
                true
            }
            Err(err) => {
                let line = format!("Cannot set mode: {err}");
                let encoded = mandrake_rec::mac_roman::encode(&line);
                host.chat_as_to(crate::owner::SERVER_NAME, whisper, &encoded);
                false
            }
        }
    }

    fn handle_lobby_map_chat(
        &mut self,
        host: &mut mandrake_net::endpoint::Host,
        owner: &Owner,
        autohost: &mut Autohost,
        from: u8,
        arg: &str,
    ) -> bool {
        let is_human = host
            .topology()
            .player(from)
            .is_some_and(|p| p.id != 0 && !is_bot_record(&p.data));
        if !is_human {
            return false;
        }
        let whisper = ChatTo::Player(u16::from(from));
        let trimmed = arg.trim();
        if trimmed.is_empty() || is_bot_help_token(trimmed) {
            let desc = host.lobby().description();
            let fourcc = String::from_utf8_lossy(&desc.parameters.mesh);
            let map_name = crate::stats::decode_myth2_text(&desc.map_name);
            let line = if map_name.is_empty() {
                format!("Current map: {fourcc}. Use .map <4cc> (e.g. 85gi, 10ph, 50gu, 87lb).")
            } else {
                format!(
                    "Current map: {map_name} ({fourcc}). Use .map <4cc> (e.g. 85gi, 10ph, 50gu, 87lb)."
                )
            };
            let encoded = mandrake_rec::mac_roman::encode(&line);
            host.chat_as_to(crate::owner::SERVER_NAME, whisper, &encoded);
            return false;
        }
        if owner.id().is_some() && !owner.is(from) {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                b"Only the game owner can change the map.",
            );
            return false;
        }
        let Some(fourcc) = parse_map_fourcc(trimmed) else {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                b"Usage: .map <4cc> (4-character map tag, e.g. 85gi, 10ph, 50gu, 87lb).",
            );
            return false;
        };
        let mut d = host.lobby().description().clone();
        d.parameters.mesh = fourcc;
        d.map_name = Vec::new();
        match self.check_lobby_description(&d) {
            Ok(map_name) => {
                d.map_name = map_name;
                let display_name = crate::stats::decode_myth2_text(&d.map_name);
                let tag_str = String::from_utf8_lossy(&fourcc).into_owned();
                self.description = d;
                self.set_password_flag();
                host.set_options(self.description.clone());
                let policy = self.policy();
                crate::owner::reconcile_bots_for_description(
                    host,
                    &self.game_dir,
                    &self.description,
                    &policy,
                    true,
                );
                if let Some(Action::Say(text)) = autohost.abort() {
                    info!("lobby: Autohost: {text}");
                    host.chat_as(autohost::NAME, text.as_bytes());
                }
                let line = if display_name.is_empty() {
                    format!("Map set to {tag_str}.")
                } else {
                    format!("Map set to {display_name} ({tag_str}).")
                };
                info!("lobby: player {from} set map to {display_name} ({tag_str})");
                let encoded = mandrake_rec::mac_roman::encode(&line);
                host.chat_as(crate::owner::SERVER_NAME, &encoded);
                true
            }
            Err(err) => {
                let line = format!("Cannot set map: {err}");
                let encoded = mandrake_rec::mac_roman::encode(&line);
                host.chat_as_to(crate::owner::SERVER_NAME, whisper, &encoded);
                false
            }
        }
    }

    fn advance_rotation(
        &mut self,
        host: &mut mandrake_net::endpoint::Host,
    ) -> Result<String, String> {
        let len = self.config.game.rotation.len();
        if len == 0 {
            return Err("No map rotation is configured.".to_owned());
        }
        self.rotation_index = (self.rotation_index + 1) % len;
        let entry = self.config.game.rotation[self.rotation_index].clone();
        let game_type = entry
            .game_type
            .or(self.config.game.game_type)
            .unwrap_or(crate::config::DEFAULT_MYTH2_GAME_TYPE);
        let time_limit_minutes = entry
            .time_limit_minutes
            .or(self.config.game.time_limit_minutes)
            .unwrap_or(crate::config::DEFAULT_MYTH2_TIME_LIMIT_MINUTES);
        let mut d = host.lobby().description().clone();
        d.parameters.mesh = entry.map;
        d.parameters.game_type = game_type;
        d.parameters.time_limit = time_limit_minutes.saturating_mul(1800);
        d.map_name = Vec::new();
        let map_name = self.check_lobby_description(&d)?;
        d.map_name = map_name;
        let display_name = crate::stats::decode_myth2_text(&d.map_name);
        let tag_str = String::from_utf8_lossy(&entry.map).into_owned();
        let mode_name = crate::bot::trace::game_type_name(game_type);
        self.description = d;
        self.set_password_flag();
        host.set_options(self.description.clone());
        let policy = self.policy();
        crate::owner::reconcile_bots_for_description(
            host,
            &self.game_dir,
            &self.description,
            &policy,
            true,
        );
        let summary = if display_name.is_empty() {
            format!("Next map: {tag_str}, {mode_name}.")
        } else {
            format!("Next map: {display_name} ({tag_str}), {mode_name}.")
        };
        Ok(summary)
    }

    fn auto_advance_rotation(&mut self, endpoint: &mut Endpoint) {
        let len = self.config.game.rotation.len();
        if len == 0 {
            return;
        }
        let host = endpoint.as_host_mut().expect("a host");
        for _ in 0..len {
            match self.advance_rotation(host) {
                Ok(summary) => {
                    info!("lobby: rotation: {summary}");
                    let encoded = mandrake_rec::mac_roman::encode(&summary);
                    host.chat_as(crate::owner::SERVER_NAME, &encoded);
                    return;
                }
                Err(err) => {
                    warn!(
                        "lobby: rotation entry {} failed validation: {err}",
                        self.rotation_index
                    );
                }
            }
        }
    }

    fn handle_lobby_next_chat(
        &mut self,
        host: &mut mandrake_net::endpoint::Host,
        owner: &Owner,
        autohost: &mut Autohost,
        from: u8,
    ) -> bool {
        let is_human = host
            .topology()
            .player(from)
            .is_some_and(|p| p.id != 0 && !is_bot_record(&p.data));
        if !is_human {
            return false;
        }
        let whisper = ChatTo::Player(u16::from(from));
        if owner.id().is_some() && !owner.is(from) {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                b"Only the game owner can advance the map rotation.",
            );
            return false;
        }
        if self.config.game.rotation.is_empty() {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                b"No map rotation is configured.",
            );
            return false;
        }
        match self.advance_rotation(host) {
            Ok(summary) => {
                if let Some(Action::Say(text)) = autohost.abort() {
                    info!("lobby: Autohost: {text}");
                    host.chat_as(autohost::NAME, text.as_bytes());
                }
                info!("lobby: player {from} advanced rotation: {summary}");
                let encoded = mandrake_rec::mac_roman::encode(&summary);
                host.chat_as(crate::owner::SERVER_NAME, &encoded);
                true
            }
            Err(err) => {
                let line = format!("Cannot advance rotation: {err}");
                let encoded = mandrake_rec::mac_roman::encode(&line);
                host.chat_as_to(crate::owner::SERVER_NAME, whisper, &encoded);
                false
            }
        }
    }

    fn handle_lobby_bot_chat(
        &mut self,
        host: &mut mandrake_net::endpoint::Host,
        owner: &Owner,
        from: Option<u8>,
        arg: &str,
        now_ms: u64,
    ) -> bool {
        // None: the controlling program's own, as a host setting; the answers go to everyone.
        let is_human = |from| {
            host.topology()
                .player(from)
                .is_some_and(|p| p.id != 0 && !is_bot_record(&p.data))
        };
        if from.is_some_and(|f| !is_human(f)) {
            return false;
        }
        info!("lobby: bot command from player {from:?}: {arg:?}");
        let whisper = from.map_or(ChatTo::All, |f| ChatTo::Player(u16::from(f)));
        if !crate::owner::bots_supported_for_kind(self.config.kind) {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                crate::owner::BOTS_MYTH2_ONLY_LINE,
            );
            return false;
        }
        let desc = host.lobby().description().clone();
        let before = host.bot_ids().len();
        let supported = crate::owner::bots_mode_supported(&desc);
        let policy = self.policy();
        let humans = crate::owner::human_count_on_host(host);
        let current_max_bots = crate::owner::max_bots_for_lobby(
            host,
            &self.game_dir,
            &desc,
            &policy,
            host.bot_team_mode(),
        );
        let tokens: Vec<&str> = arg.split_whitespace().collect();
        if tokens.is_empty() || (tokens.len() == 1 && is_bot_help_token(tokens[0])) {
            let line = format_bot_status_chat(
                before,
                current_max_bots,
                self.bot_difficulty,
                host.bot_team_mode(),
            );
            host.chat_as_to(crate::owner::SERVER_NAME, whisper, line.as_bytes());
            return false;
        }
        if owner.id().is_some() && !from.is_some_and(|f| owner.is(f)) {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                crate::owner::BOTS_OWNER_ONLY_LINE,
            );
            return false;
        }

        let mut count_arg: Option<BotCountArg> = None;
        let mut requested_diff: Option<crate::bot::BotDifficulty> = None;
        let mut requested_team: Option<BotTeamArg> = None;
        for &tok in &tokens {
            if let Some(c) = BotCountArg::parse(tok) {
                if count_arg.replace(c).is_some() {
                    host.chat_as_to(
                        crate::owner::SERVER_NAME,
                        whisper,
                        BOT_USAGE_CHAT.as_bytes(),
                    );
                    return false;
                }
            } else if let Some(d) = crate::bot::BotDifficulty::parse(tok) {
                if requested_diff.replace(d).is_some() {
                    host.chat_as_to(
                        crate::owner::SERVER_NAME,
                        whisper,
                        BOT_USAGE_CHAT.as_bytes(),
                    );
                    return false;
                }
            } else if let Some(t) = BotTeamArg::parse(tok) {
                if requested_team.replace(t).is_some() {
                    host.chat_as_to(
                        crate::owner::SERVER_NAME,
                        whisper,
                        BOT_USAGE_CHAT.as_bytes(),
                    );
                    return false;
                }
            } else {
                host.chat_as_to(
                    crate::owner::SERVER_NAME,
                    whisper,
                    BOT_USAGE_CHAT.as_bytes(),
                );
                return false;
            }
        }

        let wants_clear_only =
            matches!(count_arg, Some(BotCountArg::Clear | BotCountArg::Exact(0)))
                && requested_diff.is_none()
                && requested_team.is_none();
        if !supported && !wants_clear_only {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                crate::owner::BOTS_UNSUPPORTED_MODE_LINE,
            );
            return false;
        }

        let teams_enabled = desc.parameters.options & TEAMS != 0;
        if requested_team == Some(BotTeamArg::Team) && !teams_enabled {
            host.chat_as_to(
                crate::owner::SERVER_NAME,
                whisper,
                crate::owner::BOTS_TEAMS_DISABLED_LINE,
            );
            return false;
        }

        let prev_team_mode = host.bot_team_mode();
        let new_team_mode = match requested_team {
            Some(BotTeamArg::Team) => true,
            Some(BotTeamArg::Ffa) => false,
            None => prev_team_mode,
        };
        let max_bots =
            crate::owner::max_bots_for_lobby(host, &self.game_dir, &desc, &policy, new_team_mode);

        let requested = match count_arg {
            Some(BotCountArg::Exact(n)) => n,
            Some(BotCountArg::Max) => max_bots,
            Some(BotCountArg::Clear) => 0,
            Some(BotCountArg::Add(delta)) => before.saturating_add(delta),
            Some(BotCountArg::Sub(delta)) => before.saturating_sub(delta),
            None => {
                if before == 0 && requested_diff.is_some() && max_bots >= 1 {
                    1
                } else {
                    before
                }
            }
        };

        let prev_diff = self.bot_difficulty;
        if let Some(d) = requested_diff {
            self.bot_difficulty = d;
        }
        let diff_changed = self.bot_difficulty != prev_diff;
        host.set_bot_team_mode(new_team_mode);
        let team_changed = host.bot_team_mode() != prev_team_mode;

        let target = requested.min(max_bots);
        if target > 0 {
            host.set_bot_evict_cap(Some(1 + humans + max_bots));
        }
        while host.bot_ids().len() < target {
            let (name, colors) = next_bot_appearance(host);
            if host.add_bot(name, colors, now_ms).is_none() {
                break;
            }
        }
        while host.bot_ids().len() > target {
            let Some(&id) = host.bot_ids().last() else {
                break;
            };
            host.remove_bot(id);
        }
        let actual = host.bot_ids().len();
        if actual == 0 {
            host.set_bot_evict_cap(None);
        } else {
            host.set_bot_evict_cap(Some(1 + humans + max_bots));
        }

        let teamed = host.bot_team_mode();
        let mode_str = if teamed { "team" } else { "ffa" };
        if requested > max_bots {
            let line = if teamed || team_changed {
                format!(
                    "Bots set to {actual} ({}, {mode_str}, clamped to max {max_bots}).",
                    self.bot_difficulty.as_str()
                )
            } else if requested_diff.is_some() {
                format!(
                    "Bots set to {actual} ({}, clamped to max {max_bots}).",
                    self.bot_difficulty.as_str()
                )
            } else {
                format!("Bots set to {actual} (clamped to max {max_bots}).")
            };
            if actual != before || diff_changed || team_changed {
                host.chat_as(crate::owner::SERVER_NAME, line.as_bytes());
            } else {
                host.chat_as_to(crate::owner::SERVER_NAME, whisper, line.as_bytes());
            }
        } else if actual != before {
            let line = if actual == 0 {
                String::from("Bots set to 0.")
            } else if teamed || team_changed {
                format!(
                    "Bots set to {actual} ({}, {mode_str}).",
                    self.bot_difficulty.as_str()
                )
            } else {
                format!("Bots set to {actual} ({}).", self.bot_difficulty.as_str())
            };
            host.chat_as(crate::owner::SERVER_NAME, line.as_bytes());
        } else if team_changed && diff_changed {
            let line = format!(
                "Bots set to {}, {mode_str} ({actual} / {max_bots} bots).",
                self.bot_difficulty.as_str()
            );
            host.chat_as(crate::owner::SERVER_NAME, line.as_bytes());
        } else if team_changed {
            let line = format!("Bot teams set to {mode_str} ({actual} / {max_bots} bots).");
            host.chat_as(crate::owner::SERVER_NAME, line.as_bytes());
        } else if diff_changed {
            let line = format!(
                "Bot difficulty set to {} ({actual} / {max_bots} bots).",
                self.bot_difficulty.as_str()
            );
            host.chat_as(crate::owner::SERVER_NAME, line.as_bytes());
        } else {
            let line = format_bot_status_chat(actual, max_bots, self.bot_difficulty, teamed);
            host.chat_as_to(crate::owner::SERVER_NAME, whisper, line.as_bytes());
        }
        actual != before || team_changed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BotTeamArg {
    Team,
    Ffa,
}

impl BotTeamArg {
    fn parse(raw: &str) -> Option<Self> {
        let cleaned = raw.trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | ',')
        });
        if cleaned.eq_ignore_ascii_case("team") || cleaned.eq_ignore_ascii_case("teams") {
            Some(Self::Team)
        } else if cleaned.eq_ignore_ascii_case("ffa") || cleaned.eq_ignore_ascii_case("solo") {
            Some(Self::Ffa)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BotCountArg {
    Exact(usize),
    Max,
    Clear,
    Add(usize),
    Sub(usize),
}

impl BotCountArg {
    fn parse(raw: &str) -> Option<Self> {
        let cleaned = raw.trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | ',')
        });
        if cleaned.is_empty() {
            return None;
        }
        if let Some(rest) = cleaned.strip_prefix('+') {
            if rest.is_empty() {
                return Some(Self::Add(1));
            }
            if rest.bytes().all(|b| b.is_ascii_digit())
                && let Ok(delta) = rest.parse::<usize>()
            {
                return Some(Self::Add(delta));
            }
            return None;
        }
        if let Some(rest) = cleaned.strip_prefix('-') {
            if rest.is_empty() {
                return Some(Self::Sub(1));
            }
            if rest.bytes().all(|b| b.is_ascii_digit())
                && let Ok(delta) = rest.parse::<usize>()
            {
                return Some(Self::Sub(delta));
            }
            return None;
        }
        if cleaned.eq_ignore_ascii_case("max")
            || cleaned.eq_ignore_ascii_case("fill")
            || cleaned.eq_ignore_ascii_case("full")
        {
            return Some(Self::Max);
        }
        if cleaned.eq_ignore_ascii_case("clear")
            || cleaned.eq_ignore_ascii_case("off")
            || cleaned.eq_ignore_ascii_case("none")
        {
            return Some(Self::Clear);
        }
        if cleaned.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = cleaned.parse::<usize>()
        {
            return Some(Self::Exact(n));
        }
        None
    }
}

fn is_bot_help_token(raw: &str) -> bool {
    let cleaned = raw.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | ',' | '.')
    });
    cleaned == "?" || cleaned.eq_ignore_ascii_case("help")
}

fn strip_myth2_font_codes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let a = bytes[i];
        let b = bytes.get(i + 1).copied().unwrap_or(0);
        if a == b'|' && b != 0 && b != b'\r' {
            i += 2;
            if b == b'|' {
                out.push(b'|');
            }
            continue;
        }
        out.push(a);
        i += 1;
    }
    out
}

fn next_bot_appearance(host: &mandrake_net::endpoint::Host) -> (&'static [u8], [u16; 8]) {
    for (idx, &candidate) in BOT_NAMES.iter().enumerate() {
        let taken = host.topology().joined().any(|p| {
            mandrake_net::player_data::until_nul(&p.data.appearance.name) == candidate
                || p.name.as_slice() == candidate
        });
        if !taken {
            return (candidate, BOT_COLORS[idx]);
        }
    }
    let idx = host.bot_ids().len() % BOT_NAMES.len();
    (BOT_NAMES[idx], BOT_COLORS[idx])
}

fn extract_server_chat_text(chat: &mandrake_net::wire::Chat) -> Option<String> {
    let mode = chat.words[5];
    let target = chat.words[6];
    let to_server = mode == lobby_chat::PLAYER && target == 0;
    let to_all = mode == lobby_chat::ALL;
    if !to_server && !to_all {
        return None;
    }
    let raw = mandrake_net::player_data::until_nul(&chat.text);
    let cleaned = strip_myth2_font_codes(raw);
    let decoded = mandrake_rec::mac_roman::decode(&cleaned);
    Some(decoded.trim().to_owned())
}

fn parse_dot_bang_command(trimmed: &str, command: &str) -> Option<String> {
    let first = trimmed.as_bytes().first().copied()?;
    if first != b'.' && first != b'!' {
        return None;
    }
    let after_prefix = &trimmed[1..];
    let cmd_len = command.len();
    let head = after_prefix.get(..cmd_len)?;
    if !head.eq_ignore_ascii_case(command) {
        return None;
    }
    let rest = &after_prefix[cmd_len..];
    if let Some(ch) = rest.chars().next()
        && !ch.is_whitespace()
    {
        return None;
    }
    Some(rest.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn parse_bot_chat_command(chat: &mandrake_net::wire::Chat) -> Option<String> {
    let text = extract_server_chat_text(chat)?;
    parse_dot_bang_command(&text, "bot")
}

fn parse_help_chat_command(chat: &mandrake_net::wire::Chat) -> bool {
    extract_server_chat_text(chat)
        .and_then(|t| parse_dot_bang_command(&t, "help"))
        .is_some()
}

fn parse_mode_chat_command(chat: &mandrake_net::wire::Chat) -> Option<String> {
    let text = extract_server_chat_text(chat)?;
    parse_dot_bang_command(&text, "mode")
}

fn parse_map_chat_command(chat: &mandrake_net::wire::Chat) -> Option<String> {
    let text = extract_server_chat_text(chat)?;
    parse_dot_bang_command(&text, "map")
}

fn parse_next_chat_command(chat: &mandrake_net::wire::Chat) -> bool {
    extract_server_chat_text(chat)
        .and_then(|t| parse_dot_bang_command(&t, "next"))
        .is_some()
}

fn parse_game_mode(raw: &str) -> Option<i16> {
    let token = raw.trim().to_ascii_lowercase();
    match token.as_str() {
        "0" | "bc" | "bodycount" => Some(0),
        "1" | "stb" | "bacon" => Some(1),
        "2" | "lmoth" => Some(2),
        "3" | "scav" => Some(3),
        "4" | "rally" => Some(4),
        "5" | "ctf" => Some(5),
        "6" | "bop" | "balls" => Some(6),
        "7" | "ter" | "territories" => Some(7),
        "8" | "cap" | "captures" => Some(8),
        "9" | "koth" => Some(9),
        "10" | "stampede" => Some(10),
        "11" | "ass" | "assassin" => Some(11),
        "12" | "hunt" | "hunting" => Some(12),
        _ => None,
    }
}

fn parse_map_fourcc(raw: &str) -> Option<[u8; 4]> {
    let bytes = raw.as_bytes();
    if bytes.len() != 4
        || !raw.is_ascii()
        || bytes
            .iter()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    Some([bytes[0], bytes[1], bytes[2], bytes[3]])
}

impl GameResult {
    pub(crate) fn refused(why: String) -> GameResult {
        GameResult {
            film: None,
            end_tick: 0,
            out_of_sync: 0,
            owner_left: false,
            stopped: Some(why),
        }
    }
}

fn unready_players(host: &mandrake_net::endpoint::Host, kind: GameKind) -> Vec<u8> {
    host.topology()
        .joined()
        .filter(|p| p.id != 0 && !autohost::counts_ready(kind, p.data.ready))
        .map(|p| p.id as u8)
        .collect()
}

/// Passes on what a player says to everyone; whispers and team chat stay the players' own.
fn lobby_chat(control: &Control, from: u8, chat: &mandrake_net::wire::Chat) {
    if chat.words[5] == mandrake_net::lobby::chat::ALL {
        control.chat(from, &chat.text);
    }
}

fn refuse_start(
    host: &mut mandrake_net::endpoint::Host,
    owner: &Owner,
    why: String,
    refused: &mut Vec<String>,
) {
    warn!("lobby: the start is refused, the players stay in the lobby: {why}");
    const LINE: &[u8] = b"Cannot start: the map doesn't load on the server.";
    match owner.id() {
        Some(id) => host.chat_as_to(
            crate::owner::SERVER_NAME,
            mandrake_net::lobby::ChatTo::Player(u16::from(id)),
            LINE,
        ),
        None => host.chat_as(autohost::NAME, LINE),
    }
    refused.push(why);
}

#[derive(Default)]
struct Stop {
    why: Option<String>,
    sent: Option<Instant>,
}

impl Stop {
    fn send_forced_end(&mut self, net: &mut Net) -> bool {
        let [hi, lo] = STOP_FORCED_END_KIND.to_be_bytes();
        let sent = net
            .core
            .endpoint
            .joiner_mut()
            .send_command(mandrake_sim::net_game::FORCED_ENDGAME, vec![hi, lo, 0, 0]);
        if sent {
            self.sent = Some(Instant::now());
            net.core.endpoint.flush();
        }
        sent
    }

    fn due(&self, stamped: Option<Instant>) -> bool {
        match (self.sent, stamped) {
            (Some(_), Some(at)) => at.elapsed() >= STOP_END_WAIT,
            (Some(sent), None) => sent.elapsed() >= STOP_FORCED_END_WAIT,
            (None, _) => false,
        }
    }
}

mandrake_session::net_sim_adapters!(pub, Simulation, GameSpeed, NetGate);

struct Net {
    core: NetLoop,
    gate: NetGate,
    owner_left: bool,
    forced_end_stamped: Option<Instant>,
    forced_end_tick: Option<u32>,
    force_end: Option<i16>,
    said: Vec<(u8, Vec<u8>)>,
}

impl Net {
    fn new(endpoint: Endpoint, clock: Instant) -> Net {
        Net {
            core: NetLoop::new(endpoint, Box::new(move || clock.elapsed()), "game"),
            gate: NetGate::new_map(),
            owner_left: false,
            forced_end_stamped: None,
            forced_end_tick: None,
            force_end: None,
            said: Vec::new(),
        }
    }

    /// Says a line to everyone in the running game, as its host's own player does.
    fn say(&mut self, text: &str) -> Result<serde_json::Value, String> {
        let mut payload = 0u16.to_be_bytes().to_vec();
        payload.extend(control::chat_text(text));
        payload.push(0);
        let sent = self.core.started
            && self
                .core
                .endpoint
                .joiner_mut()
                .send_command(mandrake_rec::CommandType::Chat.to_u8(), payload);
        sent.then_some(serde_json::Value::Null)
            .ok_or_else(|| "the game isn't running".to_owned())
    }

    fn boot(&mut self, id: u8) -> Result<serde_json::Value, String> {
        boot(self.host(), id)
    }

    fn controller_end(&mut self, sim: &mut Simulation) -> bool {
        let queued =
            self.core.started && !sim.engine.game.game_over && sim.force_network_endgame(2);
        info!(
            "game: the controller's forced end at tick {} (queued: {queued})",
            sim.current_tick
        );
        queued
    }

    fn host_events(&mut self, owner: &mut Owner, tick: Option<u32>) {
        for e in self.host().take_events() {
            match e {
                HostEvent::PlayerLeft { id, .. } => {
                    if owner.left(id) {
                        self.owner_left = true;
                    }
                }
                HostEvent::Ours {
                    from,
                    ours: Ours::ForceEnd { kind },
                } if tick.is_some() => {
                    if owner.is(from) && matches!(kind, 2 | 3) {
                        info!("game: the owner's forced end, kind {kind}, at tick {tick:?}");
                        self.force_end = Some(kind);
                    } else {
                        warn!("game: player {from}'s forced end, kind {kind}, ignored");
                    }
                    continue;
                }
                _ => {}
            }
            log_host_event("", &e, tick);
        }
    }

    fn owner_force_end(&mut self, sim: &mut Simulation, owner: &Owner, kind: i16, stopped: bool) {
        let over = sim.engine.game.game_over;
        let queued = self.core.started && !over && !stopped && sim.force_network_endgame(kind);
        info!(
            "game: the owner's forced end, kind {kind}, at tick {} (queued: {queued})",
            sim.current_tick
        );
        if !queued && let Some(id) = owner.id() {
            let line: &[u8] = if kind == 2 {
                b"Cannot rehost at this time."
            } else {
                b"Cannot restart at this time."
            };
            self.host().chat_as_to(
                crate::owner::SERVER_NAME,
                mandrake_net::lobby::ChatTo::Player(u16::from(id)),
                line,
            );
        }
    }

    fn host(&mut self) -> &mut mandrake_net::endpoint::Host {
        self.core.endpoint.as_host_mut().expect("a host")
    }

    fn poll(&mut self, sim: &mut Simulation, owner: &mut Owner) -> bool {
        let (forced_stamped, forced_tick) =
            (&mut self.forced_end_stamped, &mut self.forced_end_tick);
        let said = &mut self.said;
        let (news, events) = self.core.poll_events(Some(&mut SimNet(sim)), |c| {
            if c.kind == mandrake_rec::CommandType::Chat.to_u8()
                && c.player != 0
                && let [0, 0, text @ ..] = c.payload.as_slice()
            {
                said.push((c.player, text.to_vec()));
            }
            if c.kind == mandrake_sim::net_game::FORCED_ENDGAME {
                info!(
                    "game: forced end from player {} stamped tick {}",
                    c.player, c.tick
                );
                forced_stamped.get_or_insert_with(Instant::now);
                forced_tick.get_or_insert(c.tick.max(0) as u32);
            }
        });
        for event in &events {
            if !matches!(event, Event::Commands { .. } | Event::AllSynced { .. }) {
                log_event(event);
            }
        }
        self.host_events(owner, Some(sim.current_tick));
        self.core.end_poll(Some(&mut SimNet(sim)));
        news.started
    }

    fn after_batch(&mut self, sim: &mut Simulation, step: FrameStep) {
        sim.net_end_of_batch(step.requested);
        let tick = sim.current_tick;
        self.core.send_outgoing(&mut SimNet(sim), Vec::new(), |c| {
            tracing::debug!("game: sent {} at tick {tick}", c.command_type.name())
        });
        if self.core.lead_log_due(tick) {
            info!(
                "game: tick {tick} horizon {} lead {} fill {} starvations {}",
                sim.net_horizon().unwrap_or(0),
                self.gate.lead,
                u8::from(self.gate.fill),
                self.gate.starvations()
            );
        }
    }

    fn step_bots_for_tick(
        &mut self,
        bot_roster: &mut crate::bot::BotMatchRoster,
        next_bot_tick: &mut u32,
        sim: &Simulation,
        phase: PlayPhase,
        stop_at_tick: Option<u32>,
        room_stopped: bool,
    ) -> bool {
        if bot_roster.is_empty()
            || !self.core.started
            || phase != PlayPhase::Active
            || self.owner_left
            || room_stopped
            || alone(self.endpoint())
            || sim.ticks_stopped()
            || sim.engine.game.game_over
            || sim.engine_stop.is_some()
            || stop_at_tick.is_some_and(|t| sim.current_tick >= t)
            || sim.current_tick < *next_bot_tick
        {
            return false;
        }
        *next_bot_tick = sim.current_tick + 1;
        let mut sent = false;
        for (bot_net_id, kind, payload) in bot_roster.tick_wire(sim) {
            sent |= self
                .endpoint_mut()
                .send_bot_command(bot_net_id, kind, payload);
        }
        sent
    }
}

impl Postgame for Net {
    fn poll(&mut self) -> Vec<HostEvent> {
        let (_, events) = self.core.poll_events(None, |_| {});
        for event in &events {
            log_event(event);
        }
        let host_events = self.host().take_events();
        self.core.end_poll(None);
        host_events
    }

    fn endpoint(&self) -> &Endpoint {
        &self.core.endpoint
    }

    fn endpoint_mut(&mut self) -> &mut Endpoint {
        &mut self.core.endpoint
    }
}

struct Myth2Postgame<'a> {
    net: &'a mut Net,
    metaserver: Option<&'a mut DedicatedMetaserver>,
    room_signal: Option<&'a RoomSignal>,
}

impl Postgame for Myth2Postgame<'_> {
    fn poll(&mut self) -> Vec<HostEvent> {
        let events = <Net as Postgame>::poll(self.net);
        if let Some(signal) = self.room_signal {
            signal
                .active_players
                .store(human_player_count(self.endpoint()), Ordering::Release);
        }
        if let Some(meta) = self.metaserver.as_deref_mut() {
            meta.poll(None, false);
        }
        events
    }

    fn should_stop(&self) -> bool {
        self.room_signal
            .is_some_and(|signal| signal.stop.load(Ordering::Acquire))
    }

    fn endpoint(&self) -> &Endpoint {
        self.net.endpoint()
    }

    fn endpoint_mut(&mut self) -> &mut Endpoint {
        self.net.endpoint_mut()
    }
}

pub fn metaserver_game_snapshot(
    host: &mandrake_net::endpoint::Host,
    owner: &Owner,
    policy: &Policy,
) -> (GameDescription, bool) {
    let mut desc = host.lobby().description().clone();
    let non_bot_count = host
        .topology()
        .joined()
        .filter(|p| !is_bot_record(&p.data))
        .count()
        .max(1);
    desc.player_count = non_bot_count.min(u8::MAX as usize) as u8;
    if owner.has_password(policy) {
        desc.flags |= FLAG_PASSWORD;
    } else {
        desc.flags &= !FLAG_PASSWORD;
    }
    let has_open_or_replaceable_seat = non_bot_count < host.topology().effective_limit();
    let locked = !host.topology().accepting() || !has_open_or_replaceable_seat;
    if locked {
        desc.flags |= FLAG_CLOSED;
    } else {
        desc.flags &= !FLAG_CLOSED;
    }
    (desc, locked)
}

pub fn metaserver_player_ids(host: &mandrake_net::endpoint::Host) -> Vec<u32> {
    host.topology()
        .joined()
        .filter(|p| !is_bot_record(&p.data) && p.data.metaserver != 0 && p.data.metaserver_id > 0)
        .map(|p| p.data.metaserver_id as u32)
        .collect()
}

pub(crate) trait Postgame {
    fn poll(&mut self) -> Vec<HostEvent>;
    fn should_stop(&self) -> bool {
        false
    }
    fn endpoint(&self) -> &Endpoint;
    fn endpoint_mut(&mut self) -> &mut Endpoint;
}

pub fn human_player_count(endpoint: &Endpoint) -> usize {
    endpoint
        .as_host()
        .map_or(0, crate::owner::human_count_on_host)
}

pub fn alone(endpoint: &Endpoint) -> bool {
    endpoint
        .as_host()
        .is_some_and(|h| crate::owner::human_count_on_host(h) == 0)
}

pub(crate) fn run_postgame(
    net: &mut impl Postgame,
    owner: &mut Owner,
    owner_left: bool,
    more_games: bool,
    games: u32,
    autohost_restart: Duration,
) -> bool {
    if owner_left || net.should_stop() {
        info!("game: the owner has left: the server leaves");
        return false;
    }
    if alone(net.endpoint()) || !more_games {
        if !more_games {
            info!("game: the last of {games} games: the server leaves");
        }
        let until = Instant::now() + POSTGAME;
        while Instant::now() < until {
            if net.should_stop() {
                return false;
            }
            for e in net.poll() {
                if let HostEvent::PlayerLeft { id, .. } = e {
                    owner.left(id);
                }
                log_host_event("", &e, None);
            }
            net.endpoint_mut().wait(POSTGAME_POLL);
        }
        return false;
    }
    if owner.id().is_some() {
        postgame_with_owner(net, owner)
    } else {
        postgame_autohost(net, owner, autohost_restart)
    }
}

fn postgame_autohost(net: &mut impl Postgame, owner: &mut Owner, wait: Duration) -> bool {
    let until = Instant::now() + wait;
    let say_at = Instant::now() + ENDI_LINE_DELAY.min(wait);
    let mut said = false;
    while Instant::now() < until {
        if net.should_stop() {
            return false;
        }
        if !said && Instant::now() >= say_at {
            said = true;
            info!(
                "lobby: Autohost: {}",
                String::from_utf8_lossy(AUTOHOST_RESTART_LINE)
            );
            net.endpoint_mut()
                .as_host_mut()
                .expect("a host")
                .chat_as(autohost::NAME, AUTOHOST_RESTART_LINE);
        }
        for e in net.poll() {
            match e {
                HostEvent::PlayerLeft { id, .. } => {
                    owner.left(id);
                    log_host_event("", &e, None);
                }
                HostEvent::Chat { from, ref chat } if parse_bot_chat_command(chat).is_some() => {
                    net.endpoint_mut()
                        .as_host_mut()
                        .expect("a host")
                        .chat_as_to(
                            crate::owner::SERVER_NAME,
                            ChatTo::Player(u16::from(from)),
                            b"Bots can only be changed in the lobby.",
                        );
                }
                other => log_host_event("", &other, None),
            }
        }
        if alone(net.endpoint()) {
            info!("game: every player has left endi");
            return false;
        }
        net.endpoint_mut().wait(POSTGAME_POLL);
    }
    info!("game: the autohost's Restart Game: everyone back to the lobby");
    net.endpoint_mut()
        .as_host_mut()
        .expect("a host")
        .restart_game();
    net.endpoint_mut().flush();
    true
}

fn boot(host: &mut mandrake_net::endpoint::Host, id: u8) -> Result<serde_json::Value, String> {
    if id == 0 || host.topology().player(id).is_none() {
        return Err(format!("no player {id}"));
    }
    info!("the controller boots player {id}");
    host.boot(id);
    Ok(serde_json::Value::Null)
}

fn should_skip_postgame_for_close(close: bool, control_closed: bool, room_stop: bool) -> bool {
    close || control_closed || room_stop
}

/// Everyone waits in the postgame for the controller's Lobby; without a controller they go back
/// to the lobby as an ownerless game's players do.
fn postgame_with_controller(
    net: &mut impl Postgame,
    control: &mut Control,
    owner: &mut Owner,
    games: u32,
    password: bool,
) -> bool {
    if net.should_stop() || control.closed {
        return false;
    }
    info!("game: endi: waiting for the controller");
    let began = Instant::now();
    loop {
        if net.should_stop() || control.closed {
            return false;
        }
        for e in net.poll() {
            match e {
                HostEvent::PlayerLeft { id, .. } => {
                    owner.left(id);
                    log_host_event("", &e, None);
                }
                HostEvent::Chat { from, ref chat } => lobby_chat(control, from, chat),
                other => log_host_event("", &other, None),
            }
        }
        if alone(net.endpoint()) {
            info!("game: every player has left endi");
            return false;
        }
        let host = net.endpoint_mut().as_host_mut().expect("a host");
        let mut back = began.elapsed()
            >= if control.connected() {
                OWNER_POSTGAME
            } else {
                AUTOHOST_RESTART
            };
        while let Some(request) = control.next_request() {
            let result = match &request.command {
                Command::Lobby => {
                    back = true;
                    Ok(serde_json::Value::Null)
                }
                Command::State => {
                    control.resend();
                    Ok(serde_json::Value::Null)
                }
                Command::Say { text, player, name } => say(host, text, *player, name.as_deref()),
                Command::Boot { player } => boot(host, *player),
                Command::Close => {
                    control.closed = true;
                    control.reply(&request, Ok(serde_json::Value::Null));
                    return false;
                }
                _ => Err("not in the postgame".to_owned()),
            };
            control.reply(&request, result);
        }
        control.update(false, || control::state(host, "postgame", games, password));
        if back {
            info!("game: everyone back to the lobby");
            host.restart_game();
            net.endpoint_mut().flush();
            return true;
        }
        net.endpoint_mut().wait(POSTGAME_POLL);
    }
}

fn say(
    host: &mut mandrake_net::endpoint::Host,
    text: &str,
    player: Option<u8>,
    name: Option<&str>,
) -> Result<serde_json::Value, String> {
    let to = match player {
        None => mandrake_net::lobby::ChatTo::All,
        Some(id) if id != 0 && host.topology().player(id).is_some() => {
            mandrake_net::lobby::ChatTo::Player(u16::from(id))
        }
        Some(id) => return Err(format!("no player {id}")),
    };
    let name = name.map(control::chat_text);
    host.chat_as_to(
        name.as_deref().unwrap_or(crate::owner::SERVER_NAME),
        to,
        &control::chat_text(text),
    );
    Ok(serde_json::Value::Null)
}

fn postgame_with_owner(net: &mut impl Postgame, owner: &mut Owner) -> bool {
    info!("game: endi: waiting for the owner's Restart Game");
    let until = Instant::now() + OWNER_POSTGAME;
    while Instant::now() < until {
        if net.should_stop() {
            return false;
        }
        for e in net.poll() {
            match e {
                HostEvent::ConfigurationRequest {
                    from,
                    code: code::START,
                    ..
                } if owner.is(from) => {
                    info!("game: the owner's Restart Game: everyone back to the lobby");
                    net.endpoint_mut()
                        .as_host_mut()
                        .expect("a host")
                        .restart_game();
                    net.endpoint_mut().flush();
                    return true;
                }
                HostEvent::PlayerLeft { id, .. } => {
                    let was_owner = owner.left(id);
                    log_host_event("", &e, None);
                    if was_owner {
                        info!("game: the owner left endi: the game ends for everyone");
                        return false;
                    }
                }
                HostEvent::Chat { from, ref chat } if parse_bot_chat_command(chat).is_some() => {
                    net.endpoint_mut()
                        .as_host_mut()
                        .expect("a host")
                        .chat_as_to(
                            crate::owner::SERVER_NAME,
                            ChatTo::Player(u16::from(from)),
                            b"Bots can only be changed in the lobby.",
                        );
                }
                other => log_host_event("", &other, None),
            }
        }
        if alone(net.endpoint()) {
            info!("game: every player has left endi");
            return false;
        }
        net.endpoint_mut().wait(POSTGAME_POLL);
    }
    info!("game: no Restart Game in {OWNER_POSTGAME:?}");
    false
}

pub fn start_sim(film: &[u8], game_dir: &Path) -> anyhow::Result<Simulation> {
    start_sim_with(film, game_dir, &[])
}

pub fn start_sim_with(
    film: &[u8],
    game_dir: &Path,
    carried: &[mandrake_rec::header::MonsterInitializer],
) -> anyhow::Result<Simulation> {
    start_sim_as_with_m3(film, game_dir, carried, NetRole::Host, None)
}

pub fn start_sim_with_m3(
    film: &[u8],
    game_dir: &Path,
    carried: &[mandrake_rec::header::MonsterInitializer],
    m3_catalog: Option<&M3MapsetCatalog>,
) -> anyhow::Result<Simulation> {
    start_sim_as_with_m3(film, game_dir, carried, NetRole::Host, m3_catalog)
}

pub fn start_sim_as(
    film: &[u8],
    game_dir: &Path,
    carried: &[mandrake_rec::header::MonsterInitializer],
    role: NetRole,
) -> anyhow::Result<Simulation> {
    start_sim_as_with_m3(film, game_dir, carried, role, None)
}

pub fn start_sim_as_with_m3(
    film: &[u8],
    game_dir: &Path,
    carried: &[mandrake_rec::header::MonsterInitializer],
    role: NetRole,
    m3_catalog: Option<&M3MapsetCatalog>,
) -> anyhow::Result<Simulation> {
    let rec = Recording::from_bytes(film).map_err(|e| anyhow!("the film header: {e}"))?;
    let m3_match = mandrake_session::m3_in_m2::check_m3_rec_plugins(
        &rec.header.active_plugins,
        m3_catalog.is_some(),
        m3_catalog,
    )
    .map_err(|refusal| anyhow!("{}", refusal.join_notice_str()))?;
    let plugins: Vec<&str> = rec
        .header
        .active_plugins
        .iter()
        .filter(|p| !mandrake_m3_in_m2::is_m3_virtual_url(&p.url))
        .map(|p| p.name.as_str())
        .collect();
    let files = engine_tag_files(game_dir, &plugins);
    if !files.missing_plugins.is_empty() {
        bail!(
            "the game's plugins {:?} aren't in {}",
            files.missing_plugins,
            game_dir.display()
        );
    }
    if !files.complete() {
        warn!(
            "not the engine's tag set: missing patches {:?}",
            files.missing_patches
        );
    }
    let vfs = NativeVfs::new(".");
    let archives: Vec<TagArchive> = files
        .paths
        .iter()
        .filter_map(|p| TagArchive::open(&vfs, &p.to_string_lossy()).ok())
        .collect();
    let refs: Vec<&TagArchive> = archives.iter().collect();
    let mesh_id = rec.header.mesh_tag_id;
    let (mesh_data, mesh, mesh_override) = match m3_match {
        mandrake_session::m3_in_m2::M3PluginMatch::Matched(mapset) => {
            let catalog = m3_catalog.expect("Matched implies catalog");
            let base_path = files
                .paths
                .first()
                .ok_or_else(|| anyhow!("no Myth II base archive in {}", game_dir.display()))?;
            let overrides: Vec<TagArchive> = files.paths[1..]
                .iter()
                .filter_map(|p| TagArchive::open(&vfs, &p.to_string_lossy()).ok())
                .collect();
            let m2_layered = TagArchive::open(&vfs, &base_path.to_string_lossy())
                .map_err(|e| anyhow!("Myth II archive {}: {e}", base_path.display()))?
                .with_overrides(overrides);
            let m3_map = mandrake_m3_in_m2::load_m3_in_m2_map_from_catalog(
                catalog,
                mapset,
                mesh_id,
                &m2_layered,
            )
            .map_err(|e| anyhow!("Myth III map {mesh_id}: {e}"))?;
            (m3_map.patched_m2_bytes, m3_map.patched_m2_mesh, true)
        }
        mandrake_session::m3_in_m2::M3PluginMatch::NotM3 => {
            let data = refs
                .iter()
                .rev()
                .find_map(|a| {
                    a.find_tag_by_id(FourCC::new(*b"mesh"), mesh_id)
                        .and_then(|e| a.get_tag_data(e).ok())
                })
                .ok_or_else(|| anyhow!("mesh {mesh_id} isn't in {}", game_dir.display()))?;
            let mesh = MeshTag::from_bytes(&data).map_err(|e| anyhow!("mesh {mesh_id}: {e}"))?;
            (data, mesh, false)
        }
    };
    let tags = |g: [u8; 4], id: FourCC| {
        if mesh_override && g == *b"mesh" && id == mesh_id {
            return Some(mesh_data.clone());
        }
        refs.iter().rev().find_map(|a| {
            a.find_tag_by_id(FourCC::new(g), id)
                .and_then(|e| a.get_tag_data(e).ok())
        })
    };
    let params = GameParameters::from_film(film).unwrap_or(GameParameters::COMMAND_LINE);
    let map = MapSource {
        mesh_data: &mesh_data,
        mesh: &mesh,
        tags: &tags,
        params,
    };
    let (sim, set_up) = Simulation::start_network_game(film, role, carried, &map, &refs)
        .map_err(|e| anyhow!("{e}"))?;
    let draws = set_up.load.as_ref().expect("checked by the start");
    info!(
        "game: map {mesh_id} loaded: {} monsters, {} draws",
        set_up.monsters.as_ref().map_or(0, Vec::len),
        draws.total()
    );
    for (id, reason) in set_up.population.iter().flat_map(|p| &p.movement.missing) {
        warn!("unit {id} keeps the placeholder locomotion: {reason}");
    }
    Ok(sim)
}

pub(crate) fn log_event(event: &Event) {
    match event {
        Event::Player { player, new } => info!(
            "lobby: {} player {} \"{}\" ready {}",
            if *new { "new" } else { "changed" },
            player.id,
            String::from_utf8_lossy(&player.name),
            player.data.ready
        ),
        Event::PlayerLeft { id } => info!("player {id} left"),
        Event::Chat { from, chat } => info!(
            "chat from {from} \"{}\": {}",
            String::from_utf8_lossy(mandrake_net::player_data::until_nul(&chat.name)),
            String::from_utf8_lossy(&chat.text)
        ),
        Event::BeginSync { barrier } => info!("barrier {barrier} begins"),
        Event::Ignored(_) | Event::Malformed(_) | Event::Undecoded(_) | Event::StreamError(_) => {
            warn!("{event:?}")
        }
        Event::Commands { .. } | Event::Latencies(_) => {}
        other => tracing::debug!("{other:?}"),
    }
}

fn log_out_of_sync(sim: &Simulation) {
    for o in &sim.out_of_sync {
        warn!(
            "game: OUT OF SYNC at tick {} ({}:{}, seed {:#x})",
            o.tick, o.file, o.line, o.seed
        );
    }
}

fn log_round_trips(endpoint: &mut Endpoint) {
    let Some(host) = endpoint.as_host_mut() else {
        return;
    };
    let trips = host.take_round_trips();
    if !trips.is_empty() {
        let line: Vec<String> = trips
            .iter()
            .map(|(id, last, most, shown)| {
                format!("player {id}: last {last} ms, most {most} ms, shown {shown} ms")
            })
            .collect();
        info!("lobby: round trips: {}", line.join("; "));
    }
}

fn log_tick_commands(sim: &Simulation) {
    let tick = sim.current_tick;
    for c in sim.commands_by_tick.get(&tick).into_iter().flatten() {
        match c.command_type {
            mandrake_rec::CommandType::DropPlayer => {
                info!("game: tick {tick}: DROP_PLAYER {}", c.player_index)
            }
            mandrake_rec::CommandType::Chat => info!(
                "game: tick {tick}: chat from player {}",
                c.player_index as i8
            ),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn format_room_invite_chat_handles_public_host_and_fallback() {
        assert_eq!(
            format_room_invite_chat("dwarves42", Some("play.example.com")),
            "Room \"dwarves42\" - invite friends: https://play.example.com/join/dwarves42"
        );
        assert_eq!(
            format_room_invite_chat("dwarves42", Some("play.example.com:8443")),
            "Room \"dwarves42\" - invite friends: https://play.example.com:8443/join/dwarves42"
        );
        assert_eq!(
            format_room_invite_chat("dwarves42", None),
            "Room \"dwarves42\" - share room code \"dwarves42\" (/join/dwarves42)"
        );
        assert_eq!(
            format_room_invite_chat("dwarves42", Some("   ")),
            "Room \"dwarves42\" - share room code \"dwarves42\" (/join/dwarves42)"
        );
    }

    #[test]
    fn server_chat_lines_have_no_pipe_escapes_or_square_brackets() {
        use mandrake_tag::font::{CharClass, STYLE_PLAIN, TextCursor, TextLocale};

        let locale = TextLocale::from_stli_bytes(b"0\r...\r\r \r\r");
        let lines = [
            BOT_WELCOME_CHAT.to_owned(),
            BOT_USAGE_CHAT.to_owned(),
            LOBBY_HELP_CHAT.to_owned(),
            format_bot_status_chat(0, 3, crate::bot::BotDifficulty::Normal, false),
            format_bot_status_chat(2, 4, crate::bot::BotDifficulty::Hard, true),
            format_room_invite_chat("dwarves42", Some("play.example.com")),
            format_room_invite_chat("dwarves42", None),
            String::from_utf8(AUTOHOST_RESTART_LINE.to_vec()).unwrap(),
            String::from_utf8(crate::owner::BOTS_MYTH2_ONLY_LINE.to_vec()).unwrap(),
            String::from_utf8(crate::owner::BOTS_OWNER_ONLY_LINE.to_vec()).unwrap(),
            String::from_utf8(crate::owner::BOTS_UNSUPPORTED_MODE_LINE.to_vec()).unwrap(),
            String::from_utf8(crate::owner::BOTS_REMOVED_MODE_LINE.to_vec()).unwrap(),
            String::from_utf8(crate::owner::BOTS_TEAMS_DISABLED_LINE.to_vec()).unwrap(),
        ];
        for line in &lines {
            assert!(!line.contains('|'), "unescaped pipe in server chat: {line}");
            assert!(
                !line.contains('[') && !line.contains(']'),
                "square bracket in server chat: {line}"
            );
            let mut cursor = TextCursor::new(line.as_bytes(), STYLE_PLAIN);
            let mut rendered = Vec::new();
            while matches!(
                cursor.advance(&locale),
                CharClass::Char | CharClass::Break | CharClass::Return
            ) {
                rendered.push(cursor.ch as u8);
            }
            assert_eq!(rendered, line.as_bytes(), "TextCursor altered {line:?}");
        }
    }

    #[test]
    fn parse_bot_chat_command_handles_mac_roman_nbsp_and_font_codes() {
        let make_chat = |mode: u16, target: u16, text: &[u8]| mandrake_net::wire::Chat {
            name: [0; 32],
            words: [0, 0, 0, 0, 0, mode, target, 0],
            text: text.to_vec(),
        };

        assert_eq!(
            parse_bot_chat_command(&make_chat(lobby_chat::PLAYER, 0, b".bot\xca2\xcahard")),
            Some(String::from("2 hard"))
        );
        assert_eq!(
            parse_bot_chat_command(&make_chat(
                lobby_chat::ALL,
                0,
                b"\xca!BOT\xcahard\xca3\xca\0"
            )),
            Some(String::from("hard 3"))
        );
        assert_eq!(
            parse_bot_chat_command(&make_chat(lobby_chat::PLAYER, 0, b"|i.bot |b2|p hard")),
            Some(String::from("2 hard"))
        );
        assert_eq!(
            parse_bot_chat_command(&make_chat(lobby_chat::PLAYER, 0, b".bot\xca")),
            Some(String::new())
        );
        assert_eq!(
            parse_bot_chat_command(&make_chat(lobby_chat::PLAYER, 0, b".bots 2")),
            None
        );
        assert_eq!(
            parse_bot_chat_command(&make_chat(lobby_chat::PLAYER, 2, b".bot 2")),
            None
        );
    }

    #[test]
    fn parse_help_mode_and_map_chat_commands() {
        let make_chat = |mode: u16, target: u16, text: &[u8]| mandrake_net::wire::Chat {
            name: [0; 32],
            words: [0, 0, 0, 0, 0, mode, target, 0],
            text: text.to_vec(),
        };

        assert!(parse_help_chat_command(&make_chat(
            lobby_chat::PLAYER,
            0,
            b".help"
        )));
        assert!(parse_help_chat_command(&make_chat(
            lobby_chat::ALL,
            0,
            b"|i!HELP\xca"
        )));
        assert!(!parse_help_chat_command(&make_chat(
            lobby_chat::ALL,
            0,
            b".helper"
        )));
        assert!(!parse_help_chat_command(&make_chat(
            lobby_chat::PLAYER,
            2,
            b".help"
        )));

        assert_eq!(
            parse_mode_chat_command(&make_chat(lobby_chat::ALL, 0, b"!mode\xcalMoth")),
            Some(String::from("lMoth"))
        );
        assert_eq!(
            parse_mode_chat_command(&make_chat(lobby_chat::PLAYER, 0, b".mode")),
            Some(String::new())
        );
        assert_eq!(
            parse_mode_chat_command(&make_chat(lobby_chat::ALL, 0, b".modes koth")),
            None
        );

        assert_eq!(
            parse_map_chat_command(&make_chat(lobby_chat::ALL, 0, b"!map |b85gi|p")),
            Some(String::from("85gi"))
        );
        assert_eq!(
            parse_map_chat_command(&make_chat(lobby_chat::PLAYER, 0, b".map")),
            Some(String::new())
        );
        assert_eq!(
            parse_map_chat_command(&make_chat(lobby_chat::ALL, 0, b".maps 85gi")),
            None
        );

        assert!(parse_next_chat_command(&make_chat(
            lobby_chat::PLAYER,
            0,
            b".next"
        )));
        assert!(parse_next_chat_command(&make_chat(
            lobby_chat::ALL,
            0,
            b"|i!NEXT\xca"
        )));
        assert!(!parse_next_chat_command(&make_chat(
            lobby_chat::ALL,
            0,
            b".nextmap"
        )));
        assert!(!parse_next_chat_command(&make_chat(
            lobby_chat::PLAYER,
            2,
            b".next"
        )));

        for (alias, expected) in [
            ("bc", 0),
            ("bodycount", 0),
            ("0", 0),
            ("stb", 1),
            ("bacon", 1),
            ("1", 1),
            ("lmoth", 2),
            ("2", 2),
            ("scav", 3),
            ("3", 3),
            ("rally", 4),
            ("4", 4),
            ("ctf", 5),
            ("5", 5),
            ("bop", 6),
            ("balls", 6),
            ("6", 6),
            ("ter", 7),
            ("territories", 7),
            ("7", 7),
            ("cap", 8),
            ("captures", 8),
            ("8", 8),
            ("koth", 9),
            ("9", 9),
            ("stampede", 10),
            ("10", 10),
            ("ass", 11),
            ("assassin", 11),
            ("11", 11),
            ("hunt", 12),
            ("hunting", 12),
            ("12", 12),
            ("KOTH", 9),
        ] {
            assert_eq!(parse_game_mode(alias), Some(expected), "alias {alias}");
        }
        for bad in ["", "13", "-1", "coop", "unknown", "bc 2"] {
            assert_eq!(parse_game_mode(bad), None, "bad mode {bad}");
        }

        assert_eq!(parse_map_fourcc("85gi"), Some(*b"85gi"));
        assert_eq!(parse_map_fourcc("4arm"), Some(*b"4arm"));
        for bad in ["", "85g", "85gii", "85 g", "85\tg", "85g\n", "85g\u{00e9}"] {
            assert_eq!(parse_map_fourcc(bad), None, "bad map {bad:?}");
        }
    }

    #[test]
    fn bot_count_arg_parses_numbers_keywords_deltas_and_brackets() {
        assert_eq!(BotCountArg::parse("0"), Some(BotCountArg::Exact(0)));
        assert_eq!(BotCountArg::parse("3"), Some(BotCountArg::Exact(3)));
        assert_eq!(BotCountArg::parse("<2>"), Some(BotCountArg::Exact(2)));
        assert_eq!(BotCountArg::parse("(4),"), Some(BotCountArg::Exact(4)));
        for kw in ["max", "MAX", "fill", "full", "<max>"] {
            assert_eq!(BotCountArg::parse(kw), Some(BotCountArg::Max), "{kw}");
        }
        for kw in ["clear", "CLEAR", "off", "none", "(off)"] {
            assert_eq!(BotCountArg::parse(kw), Some(BotCountArg::Clear), "{kw}");
        }
        assert_eq!(BotCountArg::parse("+"), Some(BotCountArg::Add(1)));
        assert_eq!(BotCountArg::parse("+1"), Some(BotCountArg::Add(1)));
        assert_eq!(BotCountArg::parse("<+2>"), Some(BotCountArg::Add(2)));
        assert_eq!(BotCountArg::parse("-"), Some(BotCountArg::Sub(1)));
        assert_eq!(BotCountArg::parse("-1"), Some(BotCountArg::Sub(1)));
        assert_eq!(BotCountArg::parse("(-3)"), Some(BotCountArg::Sub(3)));
        for bad in ["", "<>", "++1", "--1", "+-1", "1.5", "hard", "medium"] {
            assert_eq!(BotCountArg::parse(bad), None, "{bad}");
        }
    }

    fn test_server(room_invite: Option<RoomInviteInfo>, signal: Arc<RoomSignal>) -> Server {
        let mut config =
            Config::parse("data_dir = \".\"\n[game]\nmap = \"85gi\"\n", Path::new("/")).unwrap();
        config.plugins.allow_peer_uploads = false;
        let description = mandrake_session::net::host_description(
            &mandrake_session::Text(b"Myth II Server".to_vec()),
            &mandrake_session::Text::default(),
            0,
        );
        Server {
            config,
            game_dir: PathBuf::from("."),
            description,
            games: 0,
            stop_at_tick: None,
            max_games: None,
            autohost_restart: AUTOHOST_RESTART,
            ownerless: false,
            table: Vec::new(),
            tfl_sync_counter: 0,
            tfl_survivors: Vec::new(),
            last_players: Vec::new(),
            m3_foundation_checksum: 0,
            m3_sync_counter: 0,
            m3_veterans: Vec::new(),
            m3_in_m2_catalog: None,
            metaserver: None,
            film_prefix: None,
            room_signal: Some(signal),
            room_invite,
            bot_difficulty: crate::bot::BotDifficulty::Normal,
            control: None,
            peer_hash_cache: mandrake_net::plugin_transfer::HostPluginHashCache::default(),
            rotation_index: 0,
        }
    }

    fn test_join_request(name: &[u8]) -> JoinRequest {
        JoinRequest {
            name: name.to_vec(),
            password: Vec::new(),
            player: PlayerData::new(name, b"Team", [0; 8]),
        }
    }

    fn spawn_test_lobby(
        room_invite: Option<RoomInviteInfo>,
    ) -> (
        SocketAddr,
        Arc<RoomSignal>,
        std::thread::JoinHandle<anyhow::Result<Hosted>>,
    ) {
        let signal = Arc::new(RoomSignal::default());
        let mut server = test_server(room_invite, Arc::clone(&signal));
        let handle = std::thread::spawn(move || {
            server.host_one(
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                Some(Duration::from_secs(5)),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !signal.ready.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for test lobby to bind"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let port = signal.bound_port.load(Ordering::Acquire);
        (
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            signal,
            handle,
        )
    }

    fn pump_until_chat(
        endpoints: &mut [&mut Endpoint],
        expected_counts: &[usize],
        clock: Instant,
        settle_wait: Duration,
    ) -> Vec<Vec<(Vec<u8>, Vec<u8>)>> {
        assert_eq!(endpoints.len(), expected_counts.len());
        let mut seen_description = vec![false; endpoints.len()];
        let mut chats = vec![Vec::new(); endpoints.len()];
        let mut satisfied_at: Option<Instant> = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            for (i, ep) in endpoints.iter_mut().enumerate() {
                for ev in ep.poll(clock.elapsed().as_millis() as u64) {
                    match ev {
                        Event::Description(_) => seen_description[i] = true,
                        Event::Chat { chat, .. } => {
                            let sender = mandrake_net::player_data::until_nul(&chat.name).to_vec();
                            chats[i].push((sender, chat.text));
                        }
                        _ => {}
                    }
                }
            }
            let counts_met = chats
                .iter()
                .zip(expected_counts.iter())
                .all(|(c, &want)| c.len() >= want);
            if seen_description.iter().all(|&s| s) && counts_met {
                let since = *satisfied_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= settle_wait {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        chats
    }

    struct Controller {
        lines: std::io::BufReader<std::net::TcpStream>,
        seen: Vec<serde_json::Value>,
    }

    impl Controller {
        fn send(&mut self, line: &str) {
            use std::io::Write;
            writeln!(self.lines.get_mut(), "{line}").unwrap();
        }

        /// The next message `wanted` takes, pumping `players` meanwhile.
        fn wait(
            &mut self,
            players: &mut [&mut Endpoint],
            clock: Instant,
            wanted: impl Fn(&serde_json::Value) -> bool,
        ) -> serde_json::Value {
            use std::io::BufRead;
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut line = String::new();
            while Instant::now() < deadline {
                for p in players.iter_mut() {
                    p.poll(clock.elapsed().as_millis() as u64);
                    p.flush();
                }
                if self.lines.read_line(&mut line).is_ok() && line.ends_with('\n') {
                    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
                    line.clear();
                    self.seen.push(value.clone());
                    if wanted(&value) {
                        return value;
                    }
                }
            }
            panic!("not told in time; told {:#?}", self.seen);
        }

        fn ask(
            &mut self,
            players: &mut [&mut Endpoint],
            clock: Instant,
            line: &str,
        ) -> serde_json::Value {
            self.send(line);
            self.wait(players, clock, |v| v.get("reply").is_some())
        }
    }

    #[test]
    fn a_controller_owns_the_game() {
        let signal = Arc::new(RoomSignal::default());
        let mut server = test_server(None, Arc::clone(&signal));
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let control_at = listener.local_addr().unwrap();
        server.control = Some(Control::listen(listener, PathBuf::from(".")).unwrap());
        let handle = std::thread::spawn(move || {
            let hosted = server.host_one(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), None);
            (hosted, server.control.unwrap().closed)
        });
        while !signal.ready.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(2));
        }
        let addr = SocketAddr::from((
            Ipv4Addr::LOCALHOST,
            signal.bound_port.load(Ordering::Acquire),
        ));
        let stream = std::net::TcpStream::connect(control_at).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(5)))
            .unwrap();
        let mut c = Controller {
            lines: std::io::BufReader::new(stream),
            seen: Vec::new(),
        };
        let clock = Instant::now();
        let first = c.wait(&mut [], clock, |v| v["event"] == "state");
        assert_eq!(first["phase"], "lobby");
        assert_eq!(first["players"], serde_json::json!([]));

        let mut a = Endpoint::join(addr, test_join_request(b"Alice"), 0).unwrap();
        let state = c.wait(&mut [&mut a], clock, |v| {
            v["players"].as_array().is_some_and(|p| p.len() == 1)
        });
        assert_eq!(state["players"][0]["name"], "Alice");
        assert_eq!(state["players"][0]["ready"], false);
        let id = state["players"][0]["id"].as_u64().unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !a
            .joiner_mut()
            .chat(mandrake_net::lobby::ChatTo::Player(0), b"a whisper")
        {
            assert!(Instant::now() < deadline, "Alice isn't in the lobby");
            a.poll(clock.elapsed().as_millis() as u64);
            std::thread::sleep(Duration::from_millis(2));
        }
        a.joiner_mut()
            .chat(mandrake_net::lobby::ChatTo::All, b".skip");
        let said = c.wait(&mut [&mut a], clock, |v| v["event"] == "chat");
        assert_eq!(said["text"], ".skip", "whispers aren't passed on");
        assert_eq!(said["player"], id);

        let r = c.ask(&mut [&mut a], clock, r#"{"cmd":"start","id":7}"#);
        assert_eq!(r["reply"], 7);
        assert_eq!(r["ok"], false, "a player isn't ready");
        let r = c.ask(&mut [&mut a], clock, r#"{"cmd":"game","map":"none"}"#);
        assert_eq!(r["ok"], false, "the map isn't there");
        let r = c.ask(&mut [&mut a], clock, r#"{"cmd":"dance"}"#);
        assert_eq!(r["ok"], false);
        let r = c.ask(&mut [&mut a], clock, r#"{"cmd":"end"}"#);
        assert_eq!(r["ok"], false, "no game runs");

        let r = c.ask(&mut [&mut a], clock, r#"{"cmd":"lock","locked":true}"#);
        assert_eq!(r["ok"], true);
        c.wait(&mut [&mut a], clock, |v| v["locked"] == true);
        c.ask(
            &mut [&mut a],
            clock,
            r#"{"cmd":"password","password":"secret"}"#,
        );
        c.wait(&mut [&mut a], clock, |v| v["password"] == true);
        let r = c.ask(
            &mut [&mut a],
            clock,
            &format!(r#"{{"cmd":"boot","player":{id}}}"#),
        );
        assert_eq!(r["ok"], true);
        c.wait(&mut [&mut a], clock, |v| {
            v["players"].as_array().is_some_and(Vec::is_empty)
        });
        let r = c.ask(&mut [], clock, r#"{"cmd":"close"}"#);
        assert_eq!(r["ok"], true);
        let (hosted, closed) = handle.join().unwrap();
        assert!(hosted.is_ok() && closed);
    }

    #[test]
    fn controller_game_command_reconciles_existing_bots() {
        use mandrake_tag::header::{SBEntryTag, SBMonoHeader, SBTagHeader, encode_c_string};
        use mandrake_tag::tag_files::TYPE_PATCH;
        use mandrake_tag::tagset::TYPE_FOUNDATION;
        use std::time::{SystemTime, UNIX_EPOCH};

        fn synth_mesh(teams: usize) -> Vec<u8> {
            let header = 1024usize;
            let mut data = vec![0u8; header + teams * 32];
            data[0x4c..0x50].copy_from_slice(&0x0010_0001u32.to_be_bytes());
            data[36..40].copy_from_slice(&(teams as u32).to_be_bytes());
            for t in 0..teams {
                let p = header + t * 32;
                data[p..p + 2].copy_from_slice(&3i16.to_be_bytes());
                data[p + 4..p + 8].copy_from_slice(b"unit");
                data[p + 8..p + 10].copy_from_slice(&(t as i16).to_be_bytes());
                data[p + 10..p + 12].copy_from_slice(&1u16.to_be_bytes());
            }
            data
        }

        fn write_archive(
            path: &Path,
            file_type: i16,
            version: u16,
            name: &str,
            checksum: u32,
            meshes: &[([u8; 4], &str, Vec<u8>)],
        ) {
            let count = meshes.len() as u16;
            let header = SBMonoHeader {
                r#type: file_type,
                version,
                name: encode_c_string(name),
                description: encode_c_string(""),
                entry_tag_count: count,
                tag_list_count: count,
                checksum: checksum.to_be_bytes(),
                flags: 1,
                size: 0,
                header_checksum: [0; 4],
                padding: [0; 4],
                signature: SBMonoHeader::SIG_MTH2,
            };
            let mut out = Vec::new();
            header.write(&mut out).unwrap();
            for (id, title, _) in meshes {
                let mut display_name = [0u8; 32];
                display_name[..title.len()].copy_from_slice(title.as_bytes());
                SBEntryTag {
                    tag_id: FourCC(*id),
                    reserved1: [0; 12],
                    internal_name: encode_c_string(title),
                    display_name,
                    description: [0; 32],
                }
                .write(&mut out)
                .unwrap();
            }
            let mut offset = SBMonoHeader::SIZE
                + meshes.len() * SBEntryTag::SIZE
                + meshes.len() * SBTagHeader::SIZE;
            for (id, title, data) in meshes {
                SBTagHeader {
                    identifier: 0,
                    flags: 0,
                    tag_type_idx: file_type as i8,
                    name: encode_c_string(title),
                    tag_type: FourCC(*b"mesh"),
                    tag_id: FourCC(*id),
                    tag_data_offset: offset as i32,
                    tag_data_size: data.len() as i32,
                    user_data: 0,
                    version: 1,
                    destination: 0,
                    owner_index: 0,
                    signature: SBTagHeader::SIGNATURE,
                }
                .write(&mut out)
                .unwrap();
                offset += data.len();
            }
            for (_, _, data) in meshes {
                out.extend_from_slice(data);
            }
            std::fs::write(path, out).unwrap();
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mandrake-control-game-bots-{}-{stamp}",
            std::process::id()
        ));
        let tags_dir = dir.join("tags");
        let plugins_dir = dir.join("plugins");
        let films_dir = dir.join("films");
        std::fs::create_dir_all(&tags_dir).unwrap();
        std::fs::create_dir_all(&plugins_dir).unwrap();

        let meshes = vec![
            (*b"4arm", "Four Armies", synth_mesh(4)),
            (*b"2arm", "Two Armies", synth_mesh(2)),
        ];
        write_archive(
            &tags_dir.join("small install"),
            TYPE_FOUNDATION,
            0,
            "small install",
            0x1122_3344,
            &meshes,
        );
        for (version, patch_name, csum) in [
            (2u16, "Patch 1.2", 0x2200_0002u32),
            (3u16, "Patch 1.3", 0x2200_0003u32),
            (4u16, "Patch 1.4", 0x2200_0004u32),
            (5u16, "Patch 1.5", 0x2200_0005u32),
        ] {
            write_archive(
                &plugins_dir.join(patch_name),
                TYPE_PATCH,
                version,
                patch_name,
                csum,
                &[],
            );
        }

        let cfg = Config::parse(
            &format!(
                "data_dir = {:?}\nfilms_dir = {:?}\nname = \"Dedicated\"\n[game]\n\
                 map = \"4arm\"\ngame_type = 0\nmax_players = 16\ntime_limit_minutes = 5\n",
                dir.display(),
                films_dir.display()
            ),
            Path::new("/"),
        )
        .unwrap();
        let signal = Arc::new(RoomSignal::default());
        let mut server = Server::new(cfg).unwrap();
        server.room_signal = Some(Arc::clone(&signal));
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let control_at = listener.local_addr().unwrap();
        server.control = Some(Control::listen(listener, dir.clone()).unwrap());
        let handle = std::thread::spawn(move || {
            let hosted = server.host_one(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), None);
            (hosted, server.control.unwrap().closed)
        });
        while !signal.ready.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(2));
        }
        let addr = SocketAddr::from((
            Ipv4Addr::LOCALHOST,
            signal.bound_port.load(Ordering::Acquire),
        ));
        let stream = std::net::TcpStream::connect(control_at).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(5)))
            .unwrap();
        let mut c = Controller {
            lines: std::io::BufReader::new(stream),
            seen: Vec::new(),
        };
        let clock = Instant::now();
        c.wait(&mut [], clock, |v| v["event"] == "state");

        let mut alice = Endpoint::join(addr, test_join_request(b"Alice"), 0).unwrap();
        let state = c.wait(&mut [&mut alice], clock, |v| {
            v["players"].as_array().is_some_and(|p| p.len() == 1)
        });
        let alice_id = state["players"][0]["id"].as_u64().unwrap();

        let bot_count = |v: &serde_json::Value| -> Option<usize> {
            v["players"].as_array().map(|players| {
                players
                    .iter()
                    .filter(|p| p["bot"].as_bool() == Some(true))
                    .count()
            })
        };

        let r = c.ask(
            &mut [&mut alice],
            clock,
            &format!(r#"{{"cmd":"bots","player":{alice_id},"arg":"3"}}"#),
        );
        assert_eq!(r["ok"], true);
        c.wait(&mut [&mut alice], clock, |v| bot_count(v) == Some(3));

        let r = c.ask(&mut [&mut alice], clock, r#"{"cmd":"game","map":"2arm"}"#);
        assert_eq!(r["ok"], true);
        c.wait(&mut [&mut alice], clock, |v| {
            v["game"]["map"] == "2arm" && bot_count(v) == Some(1)
        });

        let r = c.ask(
            &mut [&mut alice],
            clock,
            r#"{"cmd":"game","cooperative":true}"#,
        );
        assert_eq!(r["ok"], true);
        c.wait(&mut [&mut alice], clock, |v| {
            v["game"]["cooperative"] == true && bot_count(v) == Some(0)
        });

        let r = c.ask(&mut [&mut alice], clock, r#"{"cmd":"close"}"#);
        assert_eq!(r["ok"], true);
        alice.leave();
        let (hosted, closed) = handle.join().unwrap();
        assert!(hosted.is_ok() && closed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_skips_postgame_and_exits_controller_postgame_immediately() {
        assert!(!should_skip_postgame_for_close(false, false, false));
        assert!(should_skip_postgame_for_close(true, false, false));
        assert!(should_skip_postgame_for_close(false, true, false));
        assert!(should_skip_postgame_for_close(false, false, true));

        struct UnusedPostgame;
        impl Postgame for UnusedPostgame {
            fn poll(&mut self) -> Vec<HostEvent> {
                unreachable!("closed controller must not poll postgame")
            }
            fn endpoint(&self) -> &Endpoint {
                unreachable!("closed controller must not touch endpoint")
            }
            fn endpoint_mut(&mut self) -> &mut Endpoint {
                unreachable!("closed controller must not touch endpoint")
            }
        }

        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut control = Control::listen(listener, PathBuf::from(".")).unwrap();
        control.closed = true;
        let mut owner = Owner::default();
        let mut post = UnusedPostgame;
        assert!(!postgame_with_controller(
            &mut post,
            &mut control,
            &mut owner,
            1,
            false,
        ));
    }

    #[test]
    fn lobby_joiner_receives_room_invite_chat_when_configured() {
        let invite = RoomInviteInfo {
            room: "dwarves42".to_owned(),
            public_host: Some("play.example.com".to_owned()),
        };
        let expected =
            b"Room \"dwarves42\" - invite friends: https://play.example.com/join/dwarves42";
        let expected_lines = vec![
            (crate::owner::SERVER_NAME.to_vec(), expected.to_vec()),
            (
                crate::owner::SERVER_NAME.to_vec(),
                BOT_WELCOME_CHAT.as_bytes().to_vec(),
            ),
        ];
        let (addr, signal, handle) = spawn_test_lobby(Some(invite));
        let clock = Instant::now();

        let mut alric = Endpoint::join(addr, test_join_request(b"Alric"), 0).unwrap();
        let chats_1 = pump_until_chat(&mut [&mut alric], &[2], clock, Duration::from_millis(40));
        assert_eq!(chats_1[0], expected_lines);

        let mut balin = Endpoint::join(addr, test_join_request(b"Balin"), 0).unwrap();
        let chats_2 = pump_until_chat(
            &mut [&mut alric, &mut balin],
            &[0, 2],
            clock,
            Duration::from_millis(80),
        );
        assert!(
            chats_2[0].is_empty(),
            "existing player should not receive duplicate welcome chat when another player joins"
        );
        assert_eq!(chats_2[1], expected_lines);

        signal.stop.store(true, Ordering::Release);
        alric.leave();
        balin.leave();
        assert!(handle.join().unwrap().is_ok());
    }

    #[test]
    fn lobby_joiner_receives_fallback_invite_without_public_host() {
        let invite = RoomInviteInfo {
            room: "thrall-7319".to_owned(),
            public_host: None,
        };
        let expected =
            b"Room \"thrall-7319\" - share room code \"thrall-7319\" (/join/thrall-7319)";
        let (addr, signal, handle) = spawn_test_lobby(Some(invite));
        let clock = Instant::now();

        let mut alric = Endpoint::join(addr, test_join_request(b"Alric"), 0).unwrap();
        let chats = pump_until_chat(&mut [&mut alric], &[2], clock, Duration::from_millis(40));
        assert_eq!(
            chats[0],
            vec![
                (crate::owner::SERVER_NAME.to_vec(), expected.to_vec()),
                (
                    crate::owner::SERVER_NAME.to_vec(),
                    BOT_WELCOME_CHAT.as_bytes().to_vec(),
                ),
            ]
        );

        signal.stop.store(true, Ordering::Release);
        alric.leave();
        assert!(handle.join().unwrap().is_ok());
    }

    #[test]
    fn lobby_joiner_receives_no_room_invite_in_single_room_mode() {
        let (addr, signal, handle) = spawn_test_lobby(None);
        let clock = Instant::now();

        let mut alric = Endpoint::join(addr, test_join_request(b"Alric"), 0).unwrap();
        let chats = pump_until_chat(&mut [&mut alric], &[1], clock, Duration::from_millis(120));
        assert_eq!(
            chats[0],
            vec![(
                crate::owner::SERVER_NAME.to_vec(),
                BOT_WELCOME_CHAT.as_bytes().to_vec(),
            )],
            "single-room Myth II mode must send only BOT_WELCOME_CHAT without a room invite"
        );

        signal.stop.store(true, Ordering::Release);
        alric.leave();
        assert!(handle.join().unwrap().is_ok());
    }

    #[test]
    fn non_myth2_lobbies_and_bot_seats_do_not_receive_bot_welcome_chat() {
        fn collect_for_kind(
            kind_toml: &str,
            kind: GameKind,
            room_invite: Option<RoomInviteInfo>,
            expected_count: usize,
        ) -> Vec<(Vec<u8>, Vec<u8>)> {
            let signal = Arc::new(RoomSignal::default());
            let mut server = test_server(room_invite, Arc::clone(&signal));
            let mut cfg = Config::parse(
                &format!("game_kind = {kind_toml:?}\ndata_dir = \".\"\n"),
                Path::new("/"),
            )
            .unwrap();
            cfg.plugins.allow_peer_uploads = false;
            server.description = cfg.description().unwrap();
            server.config = cfg;
            let handle = std::thread::spawn(move || {
                server.host_one(
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                    Some(Duration::from_secs(5)),
                )
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !signal.ready.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            let addr = SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                signal.bound_port.load(Ordering::Acquire),
            ));
            let clock = Instant::now();
            let mut req = test_join_request(b"Joiner");
            match kind {
                GameKind::Tfl => {
                    req.player.version = mandrake_net::player_data::TFL_PLAYER_VERSION;
                    req.player.build = mandrake_net::player_data::TFL_BUILD_NUMBER;
                }
                GameKind::Myth3 => {
                    req.player.version = mandrake_net::player_data::M3_PLAYER_VERSION;
                    req.player.build = mandrake_net::player_data::M3_BUILD_NUMBER;
                }
                GameKind::Myth2 => {}
            }
            let mut joiner = Endpoint::join_as(kind, addr, req, 0).unwrap();
            let mut chats = pump_until_chat(
                &mut [&mut joiner],
                &[expected_count],
                clock,
                Duration::from_millis(120),
            );
            signal.stop.store(true, Ordering::Release);
            joiner.leave();
            assert!(handle.join().unwrap().is_ok());
            chats.remove(0)
        }

        assert_eq!(
            collect_for_kind("tfl", GameKind::Tfl, None, 1),
            vec![(
                crate::owner::SERVER_NAME.to_vec(),
                BOT_WELCOME_CHAT.as_bytes().to_vec(),
            )],
            "TFL lobby must send BOT_WELCOME_CHAT"
        );
        let m3_invite = RoomInviteInfo {
            room: "wolfage".to_owned(),
            public_host: Some("play.example.com".to_owned()),
        };
        assert_eq!(
            collect_for_kind("myth3", GameKind::Myth3, Some(m3_invite), 2),
            vec![
                (
                    crate::owner::SERVER_NAME.to_vec(),
                    b"Room \"wolfage\" - invite friends: https://play.example.com/join/wolfage"
                        .to_vec(),
                ),
                (
                    crate::owner::SERVER_NAME.to_vec(),
                    BOT_WELCOME_CHAT.as_bytes().to_vec(),
                ),
            ],
            "Myth III lobby must send room invite followed by BOT_WELCOME_CHAT"
        );

        let signal = Arc::new(RoomSignal::default());
        let server = test_server(
            Some(RoomInviteInfo {
                room: "botcheck".to_owned(),
                public_host: Some("play.example.com".to_owned()),
            }),
            signal,
        );
        let mut server_player = PlayerData::new(b"Server", b"Server", [0; 8]);
        server_player.field_22 = mandrake_net::ours::SERVER_MARK;
        let mut host = mandrake_net::endpoint::Host::new(
            HostOptions {
                player: JoinRequest {
                    name: b"Server".to_vec(),
                    password: Vec::new(),
                    player: server_player,
                },
                password: Vec::new(),
                description: server.description.clone(),
            },
            0xa635,
            0,
        );
        let _ = host.poll(0);
        host.set_bot_evict_cap(Some(4));
        let bot_id = host.add_bot(BOT_NAMES[0], BOT_COLORS[0], 10).unwrap();
        assert!(host.is_bot(bot_id));
        let bot_events = host.take_events();
        assert!(
            bot_events
                .iter()
                .any(|e| matches!(e, HostEvent::Joined { id, .. } if *id == bot_id)),
            "add_bot emits HostEvent::Joined for the virtual bot seat"
        );
        for e in bot_events {
            if let HostEvent::Joined { id, .. } = e {
                server.send_lobby_welcome(&mut host, id);
            }
        }
        let host_local_events = host.poll(20);
        assert!(
            !host_local_events
                .iter()
                .any(|ev| matches!(ev, Event::Chat { .. })),
            "bot seats must never be whispered room_invite or BOT_WELCOME_CHAT: {host_local_events:?}"
        );
    }

    #[test]
    fn lobby_suppresses_default_downloads_hint_unless_enabled_or_custom_url() {
        fn collect_downloads(config_toml: &str) -> Vec<Vec<u8>> {
            let signal = Arc::new(RoomSignal::default());
            let mut server = test_server(None, Arc::clone(&signal));
            server.config = Config::parse(config_toml, Path::new("/")).unwrap();
            server.config.plugins.allow_peer_uploads = false;
            let handle = std::thread::spawn(move || {
                server.host_one(
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                    Some(Duration::from_secs(5)),
                )
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !signal.ready.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            let addr = SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                signal.bound_port.load(Ordering::Acquire),
            ));
            let clock = Instant::now();
            let mut joiner = Endpoint::join(addr, test_join_request(b"Alric"), 0).unwrap();
            let mut downloads = Vec::new();
            let mut owned_at: Option<Instant> = None;
            let wait_deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < wait_deadline {
                for ev in joiner.poll(clock.elapsed().as_millis() as u64) {
                    match ev {
                        Event::Owner => {
                            owned_at.get_or_insert_with(Instant::now);
                        }
                        Event::Downloads(url) => downloads.push(url),
                        _ => {}
                    }
                }
                if owned_at.is_some_and(|t| {
                    !downloads.is_empty() || t.elapsed() >= Duration::from_millis(80)
                }) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            signal.stop.store(true, Ordering::Release);
            joiner.leave();
            assert!(handle.join().unwrap().is_ok());
            downloads
        }

        assert!(
            collect_downloads("data_dir = \".\"\n[game]\nmap = \"85gi\"\n").is_empty(),
            "default allow_downloads=false must not advertise DEFAULT_DOWNLOAD_URL"
        );
        assert_eq!(
            collect_downloads(
                "data_dir = \".\"\n[game]\nmap = \"85gi\"\n[plugins]\nallow_downloads = true\n"
            ),
            vec![crate::config::DEFAULT_DOWNLOAD_URL.as_bytes().to_vec()]
        );
        assert_eq!(
            collect_downloads(
                "data_dir = \".\"\ndownload_url = \"https://cdn.example.com/plugins/\"\n[game]\nmap = \"85gi\"\n"
            ),
            vec![b"https://cdn.example.com/plugins/".to_vec()]
        );
    }

    #[test]
    fn server_new_auto_attaches_default_maps_plugin_when_map_is_in_default_maps() {
        use mandrake_net::game_description::Plugin;
        use mandrake_tag::header::{SBEntryTag, SBMonoHeader, SBTagHeader, encode_c_string};
        use mandrake_tag::tag_files::{TYPE_PATCH, TYPE_PLUGIN};
        use mandrake_tag::tagset::TYPE_FOUNDATION;
        use std::time::{SystemTime, UNIX_EPOCH};

        fn write_synth_archive(
            path: &Path,
            file_type: i16,
            version: u16,
            name: &str,
            description: &str,
            checksum: u32,
            mesh: Option<(&[u8; 4], &str)>,
        ) {
            let entry_count = u16::from(mesh.is_some());
            let header = SBMonoHeader {
                r#type: file_type,
                version,
                name: encode_c_string(name),
                description: encode_c_string(description),
                entry_tag_count: entry_count,
                tag_list_count: entry_count,
                checksum: checksum.to_be_bytes(),
                flags: 1,
                size: 0,
                header_checksum: [0; 4],
                padding: [0; 4],
                signature: SBMonoHeader::SIG_MTH2,
            };
            let mut out = Vec::new();
            header.write(&mut out).unwrap();
            if let Some((id, title)) = mesh {
                let mut display_name = [0u8; 32];
                display_name[..title.len()].copy_from_slice(title.as_bytes());
                SBEntryTag {
                    tag_id: FourCC(*id),
                    reserved1: [0; 12],
                    internal_name: encode_c_string(title),
                    display_name,
                    description: [0; 32],
                }
                .write(&mut out)
                .unwrap();
                let mut mesh_bytes = vec![0u8; 0x400];
                mesh_bytes[0x4c..0x50].copy_from_slice(&0x0010_0001u32.to_be_bytes());
                let offset = SBMonoHeader::SIZE + SBEntryTag::SIZE + SBTagHeader::SIZE;
                SBTagHeader {
                    identifier: 0,
                    flags: 0,
                    tag_type_idx: file_type as i8,
                    name: encode_c_string(title),
                    tag_type: FourCC(*b"mesh"),
                    tag_id: FourCC(*id),
                    tag_data_offset: offset as i32,
                    tag_data_size: mesh_bytes.len() as i32,
                    user_data: 0,
                    version: 1,
                    destination: 0,
                    owner_index: 0,
                    signature: SBTagHeader::SIGNATURE,
                }
                .write(&mut out)
                .unwrap();
                out.extend_from_slice(&mesh_bytes);
            }
            std::fs::write(path, out).unwrap();
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mandrake-server-default-maps-{}-{stamp}",
            std::process::id()
        ));
        let tags_dir = dir.join("tags");
        let plugins_dir = dir.join("plugins");
        let films_dir = dir.join("films");
        std::fs::create_dir_all(&tags_dir).unwrap();
        std::fs::create_dir_all(&plugins_dir).unwrap();

        write_synth_archive(
            &tags_dir.join("small install"),
            TYPE_FOUNDATION,
            0,
            "small install",
            "",
            0x1122_3344,
            Some((b"85gi", "Gimble in the Wabe")),
        );
        for (version, patch_name, csum) in [
            (2u16, "Patch 1.2", 0x2200_0002u32),
            (3u16, "Patch 1.3", 0x2200_0003u32),
            (4u16, "Patch 1.4", 0x2200_0004u32),
            (5u16, "Patch 1.5", 0x2200_0005u32),
        ] {
            write_synth_archive(
                &plugins_dir.join(patch_name),
                TYPE_PATCH,
                version,
                patch_name,
                "",
                csum,
                None,
            );
        }
        let default_maps_checksum: u32 = 0x3377_99bb;
        let default_maps_url = "www.projectmagma.net";
        write_synth_archive(
            &plugins_dir.join(mandrake_session::catalog::DEFAULT_MAPS),
            TYPE_PLUGIN,
            0,
            mandrake_session::catalog::DEFAULT_MAPS,
            default_maps_url,
            default_maps_checksum,
            Some((b"50gu", "Going to Town")),
        );

        let stock_cfg = Config::parse(
            &format!(
                "data_dir = {:?}\nfilms_dir = {:?}\nname = \"Dedicated\"\n[game]\nmap = \"85gi\"\n",
                dir.display(),
                films_dir.display()
            ),
            Path::new("/"),
        )
        .unwrap();
        let stock_server = Server::new(stock_cfg).expect("stock map server");
        assert_eq!(stock_server.description.parameters.mesh, *b"85gi");
        assert_eq!(stock_server.description.map_name, b"Gimble in the Wabe");
        assert_eq!(stock_server.description.plugins.0.len(), 1);

        let default_cfg = Config::parse(
            &format!(
                "data_dir = {:?}\nfilms_dir = {:?}\nname = \"Dedicated\"\n[game]\nmap = \"50gu\"\n",
                dir.display(),
                films_dir.display()
            ),
            Path::new("/"),
        )
        .unwrap();
        let default_server = Server::new(default_cfg).expect("Patch 1.8.5 Maps server");
        assert_eq!(default_server.description.parameters.mesh, *b"50gu");
        assert_eq!(default_server.description.map_name, b"Going to Town");
        assert_eq!(default_server.description.parameters.plugin_count, 2);
        assert!(default_server.description.plugins.0.contains(&Plugin {
            checksum: default_maps_checksum,
            name: mandrake_session::catalog::DEFAULT_MAPS.as_bytes().to_vec(),
            url: default_maps_url.as_bytes().to_vec(),
        }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn setup_veteran_test_lobby(
        kind: GameKind,
        cooperative: bool,
        player_names: &[&[u8]],
    ) -> (Server, Endpoint, Vec<Endpoint>) {
        let kind_line = match kind {
            GameKind::Myth2 => "game_kind = \"myth2\"",
            GameKind::Tfl => "game_kind = \"tfl\"",
            GameKind::Myth3 => "game_kind = \"myth3\"",
        };
        let map_line = if kind == GameKind::Myth2 {
            "map = \"85gi\""
        } else {
            ""
        };
        let config = Config::parse(
            &format!(
                "{kind_line}\ndata_dir = \".\"\n[game]\n{map_line}\ncooperative = {cooperative}\nveterans = true\n"
            ),
            Path::new("/"),
        )
        .unwrap();
        let description = config.description().unwrap();
        let server = Server {
            config,
            game_dir: PathBuf::from("."),
            description,
            games: 0,
            stop_at_tick: None,
            max_games: None,
            autohost_restart: AUTOHOST_RESTART,
            ownerless: false,
            table: Vec::new(),
            tfl_sync_counter: 0,
            tfl_survivors: Vec::new(),
            last_players: Vec::new(),
            m3_foundation_checksum: 0,
            m3_sync_counter: 0,
            m3_veterans: Vec::new(),
            m3_in_m2_catalog: None,
            metaserver: None,
            film_prefix: None,
            room_signal: None,
            room_invite: None,
            bot_difficulty: crate::bot::BotDifficulty::Normal,
            control: None,
            peer_hash_cache: mandrake_net::plugin_transfer::HostPluginHashCache::default(),
            rotation_index: 0,
        };
        let mode = HostMode::LAN.with_kind(kind);
        let mut host_ep = Endpoint::host_at_with_mode(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            server.options(),
            mode,
            0,
        )
        .unwrap();
        let addr = host_ep.listen_addr().unwrap();
        let mut peers = Vec::new();
        for &name in player_names {
            let mut req = test_join_request(name);
            if kind == GameKind::Myth3 {
                req.player.version = mandrake_net::player_data::M3_PLAYER_VERSION;
                req.player.build = mandrake_net::player_data::M3_BUILD_NUMBER;
            }
            let peer = Endpoint::join_as(kind, addr, req, 0).unwrap();
            peers.push(peer);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let expected_players = player_names.len() + 1;
        while host_ep.as_host().unwrap().topology().joined().count() < expected_players
            || peers.iter().any(|p| p.joiner().local_id().is_none())
        {
            assert!(Instant::now() < deadline, "timed out joining test lobby");
            let _ = host_ep.poll(0);
            for p in &mut peers {
                let _ = p.poll(0);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        (server, host_ep, peers)
    }

    fn pump_start_and_collect_vets(
        host_ep: &mut Endpoint,
        peers: &mut [Endpoint],
    ) -> (Vec<u32>, Vec<Option<Vec<u8>>>) {
        let mut started = vec![false; peers.len()];
        let mut received_vets: Vec<Option<Vec<u8>>> = vec![None; peers.len()];
        let deadline = Instant::now() + Duration::from_secs(3);
        while started.iter().any(|s| !*s) {
            assert!(Instant::now() < deadline, "timed out waiting for start");
            let _ = host_ep.poll(100);
            for (i, p) in peers.iter_mut().enumerate() {
                for ev in p.poll(100) {
                    match ev {
                        Event::Vets(v) => received_vets[i] = Some(v),
                        Event::Configuration {
                            code: code::START, ..
                        } => started[i] = true,
                        _ => {}
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let options = peers
            .iter()
            .map(|p| p.joiner().description().unwrap().parameters.options)
            .collect();
        (options, received_vets)
    }

    #[test]
    fn non_coop_myth2_rematch_same_roster_keeps_carried_veterans() {
        let (mut server, mut host_ep, mut peers) =
            setup_veteran_test_lobby(GameKind::Myth2, false, &[b"PlayerOne", b"PlayerTwo"]);
        server.record_last_players(&host_ep);
        let vets = vec![0x11, 0x22, 0x33, 0x44];
        {
            let host = host_ep.as_host_mut().unwrap();
            server.prepare_start_veterans(host, &Some(vets.clone()));
            host.start(100);
        }
        let (peer_options, peer_vets) = pump_start_and_collect_vets(&mut host_ep, &mut peers);
        for opts in peer_options {
            assert_ne!(
                opts & CARRY_VETERANS,
                0,
                "same-roster non-coop rematch should keep CARRY_VETERANS"
            );
        }
        assert_eq!(
            host_ep.as_host().unwrap().lobby().kept_vets(),
            Some(vets.as_slice())
        );
        assert!(
            peer_vets.iter().all(Option::is_none),
            "non-coop rematch does not broadcast Body::Vets"
        );
    }

    #[test]
    fn non_coop_myth2_rematch_after_join_clears_carried_veterans() {
        let (mut server, mut host_ep, mut peers) =
            setup_veteran_test_lobby(GameKind::Myth2, false, &[b"PlayerOne", b"PlayerTwo"]);
        server.record_last_players(&host_ep);

        let addr = host_ep.listen_addr().unwrap();
        peers.push(
            Endpoint::join_as(GameKind::Myth2, addr, test_join_request(b"PlayerThree"), 0).unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while host_ep.as_host().unwrap().topology().joined().count() < 4 {
            assert!(Instant::now() < deadline, "timed out joining PlayerThree");
            let _ = host_ep.poll(0);
            for p in &mut peers {
                let _ = p.poll(0);
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        let vets = vec![0x11, 0x22, 0x33, 0x44];
        {
            let host = host_ep.as_host_mut().unwrap();
            server.prepare_start_veterans(host, &Some(vets));
            host.start(100);
        }
        let (peer_options, peer_vets) = pump_start_and_collect_vets(&mut host_ep, &mut peers);
        for opts in peer_options {
            assert_eq!(
                opts & CARRY_VETERANS,
                0,
                "non-coop rematch after player join must clear CARRY_VETERANS"
            );
        }
        assert_eq!(host_ep.as_host().unwrap().lobby().kept_vets(), None);
        assert!(peer_vets.iter().all(Option::is_none));
    }

    #[test]
    fn non_coop_myth2_rematch_after_leave_clears_carried_veterans() {
        let (mut server, mut host_ep, mut peers) =
            setup_veteran_test_lobby(GameKind::Myth2, false, &[b"PlayerOne", b"PlayerTwo"]);
        server.record_last_players(&host_ep);

        let leaving = peers.pop().unwrap();
        let leaving_id = leaving.joiner().local_id().unwrap();
        host_ep.as_host_mut().unwrap().kick(leaving_id);
        let _ = host_ep.poll(0);

        let vets = vec![0x11, 0x22, 0x33, 0x44];
        {
            let host = host_ep.as_host_mut().unwrap();
            server.prepare_start_veterans(host, &Some(vets));
            host.start(100);
        }
        let (peer_options, peer_vets) = pump_start_and_collect_vets(&mut host_ep, &mut peers);
        for opts in peer_options {
            assert_eq!(
                opts & CARRY_VETERANS,
                0,
                "non-coop rematch after player leave must clear CARRY_VETERANS"
            );
        }
        assert_eq!(host_ep.as_host().unwrap().lobby().kept_vets(), None);
        assert!(peer_vets.iter().all(Option::is_none));
    }

    #[test]
    fn coop_myth2_rematch_after_join_still_broadcasts_vets() {
        let (mut server, mut host_ep, mut peers) =
            setup_veteran_test_lobby(GameKind::Myth2, true, &[b"PlayerOne"]);
        server.record_last_players(&host_ep);

        let addr = host_ep.listen_addr().unwrap();
        peers.push(
            Endpoint::join_as(GameKind::Myth2, addr, test_join_request(b"PlayerTwo"), 0).unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while host_ep.as_host().unwrap().topology().joined().count() < 3 {
            assert!(Instant::now() < deadline, "timed out joining PlayerTwo");
            let _ = host_ep.poll(0);
            for p in &mut peers {
                let _ = p.poll(0);
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        let vets = vec![0xaa, 0xbb, 0xcc, 0xdd];
        {
            let host = host_ep.as_host_mut().unwrap();
            server.prepare_start_veterans(host, &Some(vets.clone()));
            host.start(100);
        }
        let (peer_options, peer_vets) = pump_start_and_collect_vets(&mut host_ep, &mut peers);
        for opts in peer_options {
            assert_ne!(
                opts & CARRY_VETERANS,
                0,
                "co-op rematch must keep CARRY_VETERANS across roster changes"
            );
        }
        assert_eq!(
            host_ep.as_host().unwrap().lobby().kept_vets(),
            Some(vets.as_slice())
        );
        assert_eq!(peer_vets, vec![Some(vets.clone()), Some(vets)]);
    }

    #[test]
    fn non_coop_myth3_rematch_after_join_clears_carried_veterans() {
        let (mut server, mut host_ep, mut peers) =
            setup_veteran_test_lobby(GameKind::Myth3, false, &[b"PlayerOne", b"PlayerTwo"]);
        server.record_last_players(&host_ep);

        let addr = host_ep.listen_addr().unwrap();
        let mut req = test_join_request(b"PlayerThree");
        req.player.version = mandrake_net::player_data::M3_PLAYER_VERSION;
        req.player.build = mandrake_net::player_data::M3_BUILD_NUMBER;
        peers.push(Endpoint::join_as(GameKind::Myth3, addr, req, 0).unwrap());
        let deadline = Instant::now() + Duration::from_secs(3);
        while host_ep.as_host().unwrap().topology().joined().count() < 4 {
            assert!(Instant::now() < deadline, "timed out joining PlayerThree");
            let _ = host_ep.poll(0);
            for p in &mut peers {
                let _ = p.poll(0);
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        let vets = vec![0x11, 0x22, 0x33, 0x44];
        {
            let host = host_ep.as_host_mut().unwrap();
            server.prepare_start_veterans(host, &Some(vets));
            host.start(100);
        }
        let (peer_options, peer_vets) = pump_start_and_collect_vets(&mut host_ep, &mut peers);
        for opts in peer_options {
            assert_eq!(
                opts & CARRY_VETERANS,
                0,
                "Myth III non-coop rematch after player join must clear CARRY_VETERANS"
            );
        }
        assert_eq!(host_ep.as_host().unwrap().lobby().kept_vets(), None);
        assert!(peer_vets.iter().all(Option::is_none));
    }
}

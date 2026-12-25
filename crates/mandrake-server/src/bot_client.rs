use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mandrake_common::FourCC;
use mandrake_common::game_options::{COOPERATIVE, HOST_OBSERVER, TEAMS};
use mandrake_m3_sim::M3Sim;
use mandrake_m3_sim::net_game::NetGame as M3NetGame;
use mandrake_net::endpoint::{Endpoint, Event};
use mandrake_net::game_description::GameDescription;
use mandrake_net::game_kind::GameKind;
use mandrake_net::lobby::code;
use mandrake_net::m3::M3_HOST_OBSERVER;
use mandrake_net::metaserver::client::{
    ClientPhase, LoginConfig, MetaserverClient, MetaserverEvent,
};
use mandrake_net::metaserver::declaration::{ClientDeclaration, ClientKind};
use mandrake_net::metaserver::wire::{
    DEFAULT_LOGIN_PORT, MetaserverPlayerData, verb as metaserver_verb,
};
use mandrake_net::ours::{REMOTE_BOT_MARK, SERVER_MARK, is_any_bot_record};
use mandrake_net::player_data::{
    JoinRequest, M3_BUILD_NUMBER, M3_PLAYER_VERSION, NONE, PlayerData, TFL_PLAYER_VERSION,
    until_nul,
};
use mandrake_net::tfl::TflWireMode;
use mandrake_net::topology::HOST_NET_ID;
use mandrake_net::transport::CONNECT_TIMEOUT;
use mandrake_rec::m3::M3RecordingHeader;
use mandrake_rec::tfl::TflNewGame;
use mandrake_rec::writer::NewGameData;
use mandrake_rec::{CommandPacket, Recording};
use mandrake_session::net_game::{NetLoop, NetNews, NetSim, PollClock};
use mandrake_sim::Simulation;
use mandrake_sim::game_speed::{GameMode, GameSpeed, NORMAL_INDEX, NetGate};
use mandrake_sim::net_game::NetRole;
use mandrake_tag::engine_tag_files;
use mandrake_tfl_sim::TflSim;
use mandrake_tfl_sim::net_game::NetGame as TflNetGame;
use tracing::{info, warn};

use crate::bot::{
    BotDifficulty, BotMatchRoster, BotOverrides, M3WorldView, Myth2WorldView, TflWorldView,
    resolve_bot_overrides,
};
use crate::config::{Config, DEFAULT_TFL_DATA_WORDS};
use crate::game::{FRAME, start_sim_as};
use crate::owner::bots_mode_supported;

mandrake_session::net_sim_adapters!(, Simulation, GameSpeed, NetGate);

pub const DEFAULT_LOBBY_TIMEOUT_SECS: u64 = 180;
pub const DEFAULT_IDLE_LEAVE_SECS: u64 = 10;
pub const DEFAULT_METASERVER_TIMEOUT_SECS: u64 = 15;
pub const MAX_BOT_SEATS: usize = 15;
pub const DEFAULT_TEAM_NAME: &str = "Bots";

const LOBBY_POLL: Duration = Duration::from_millis(5);
const METASERVER_POLL: Duration = Duration::from_millis(10);
const PRESENCE_POLL: Duration = Duration::from_millis(50);
const SECONDARY_START_WAIT: Duration = Duration::from_millis(250);
static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

const BOT_NAMES: [&str; MAX_BOT_SEATS] = [
    "[Bot] Mauriac",
    "[Bot] Rabican",
    "[Bot] Turgeis",
    "[Bot] Cruniac",
    "[Bot] Skrael",
    "[Bot] Murdoch",
    "[Bot] Mayer",
    "[Bot] Durak",
    "[Bot] Alric",
    "[Bot] Shiver",
    "[Bot] Connacht",
    "[Bot] Damas",
    "[Bot] Myrdred",
    "[Bot] Balor",
    "[Bot] Mazzarin",
];

const BOT_COLORS: [[u16; 8]; MAX_BOT_SEATS] = [
    [0xd800, 0x2400, 0x2400, 0, 0xf000, 0xc800, 0x3000, 0],
    [0x2000, 0x5800, 0xd800, 0, 0xd800, 0xd800, 0xe800, 0],
    [0x2400, 0xa800, 0x3400, 0, 0xe000, 0xd000, 0x6000, 0],
    [0xe800, 0xb800, 0x1800, 0, 0x3800, 0x2800, 0x1800, 0],
    [0x8800, 0x2800, 0xc800, 0, 0xe000, 0xc000, 0xf800, 0],
    [0x1800, 0xb800, 0xb800, 0, 0x1000, 0x3800, 0x4800, 0],
    [0xe800, 0x6800, 0x1800, 0, 0x4000, 0x2000, 0x1000, 0],
    [0x9800, 0x9800, 0xa800, 0, 0x3000, 0x3000, 0x4000, 0],
    [0x6800, 0xb800, 0x2000, 0, 0x2800, 0x4800, 0x1000, 0],
    [0xc800, 0x3000, 0x8800, 0, 0xf000, 0xc800, 0xe000, 0],
    [0x4800, 0x8800, 0xe800, 0, 0x1800, 0x2800, 0x5800, 0],
    [0xa800, 0x6800, 0x3000, 0, 0xe800, 0xd000, 0xa000, 0],
    [0x3800, 0x3800, 0x4800, 0, 0xc800, 0x2800, 0x2800, 0],
    [0xb800, 0x1800, 0x1800, 0, 0x2000, 0x2000, 0x2000, 0],
    [0xd800, 0xd800, 0xc000, 0, 0x2800, 0x5800, 0x9800, 0],
];

pub const USAGE: &str = "\
usage:
  mandrake-bot [<HOST:PORT>] [OPTIONS]

Target & Network:
  <HOST:PORT>                 Host TCP address (required unless --metaserver is set)
  --game <myth2|tfl|myth3>    Target game engine (default: myth2)
  --password <STRING>         Lobby password (fallback: MANDRAKE_BOT_PASSWORD)
  --metaserver-join           Use metaserver / reverse-connect join framing (no UDP greeting)
  --metaserver <HOST:PORT>    Resolve game host/proxy via metaserver (implies --metaserver-join)
  --meta-login <USER[,USER]>  Metaserver login (empty for guest); one per seat, comma-separated,
                              so each seat stays in the room as its own player. All share
                              --meta-password. With several, --count defaults to their number
  --meta-accounts <FILE>      Accounts file in place of --meta-login: per line a login and,
                              optionally, its own password (keeps passwords off the command line)
  --meta-password <PASS>      Metaserver password (fallback: MANDRAKE_META_PASSWORD)
  --meta-room <I16>           Metaserver room ID (default: first room)
  --meta-game-id <U32>        Metaserver game ID to join
  --meta-game-name <STR>      Metaserver game name to join
  --tfl-wire <mandrake|1.5>   TFL wire mode (default: 1.5)
  --user-id <U32>             Metaserver account ID in PlayerData (default: 0)

Bot Configuration:
  --count <N>                 Number of bot seats, 1..=15 (default: 1, or one per --meta-login)
  --difficulty <easy|normal|hard>
                              Tactical AI difficulty (default: normal)
  --team | --ffa              Shared bot team or free-for-all (default: --ffa)
  --name <NAME>               Base display name (default: built-in bot names)
  --team-name <NAME>          Team name in PlayerData (default: Bots)
  --bot-params <PATH>         Explicit BotParams .toml override
  --bot-policy <PATH>         Explicit TacticalPolicyNet .toml override

Data & Lifecycle:
  --data-dir <PATH>           Game data directory (auto-discovered if omitted)
  --plugins-dir <PATH>        Optional separate plugins directory
  --games <N>                 Max completed games, 0 = stay across restarts (default: 0)
  --lobby-timeout <SECS>      Exit cleanly if lobby does not start, 0 = none (default: 180)
  --idle-leave-secs <SECS>    Exit cleanly if no humans remain, 0 = disabled (default: 10)
  --films-dir <PATH>          Optional directory to save recorded films";

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotExitCode {
    Ok = 0,
    ConfigError = 1,
    NetworkError = 2,
    AssetOrModeError = 3,
    RuntimeError = 4,
}

impl BotExitCode {
    pub const fn code(self) -> u8 {
        self as u8
    }
}

impl From<BotExitCode> for ExitCode {
    fn from(value: BotExitCode) -> Self {
        ExitCode::from(value.code())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotOutcome {
    pub exit_code: BotExitCode,
    pub reason: String,
    pub games_played: u32,
    pub out_of_sync: usize,
    pub films: Vec<PathBuf>,
}

impl BotOutcome {
    fn new(
        exit_code: BotExitCode,
        reason: impl Into<String>,
        games_played: u32,
        out_of_sync: usize,
        films: Vec<PathBuf>,
    ) -> Self {
        Self {
            exit_code,
            reason: reason.into(),
            games_played,
            out_of_sync,
            films,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaserverLookup {
    pub host: String,
    pub port: u16,
    /// The accounts the seats log in as, in seat order: one each, so that each seat is its own
    /// player in the room and in the game's result. Empty for a guest; a single login is shared
    /// by every seat, which a room keeps logged in only once.
    pub logins: Vec<String>,
    /// The shared password, for accounts without their own.
    pub password: String,
    /// Each login's own password, by index into `logins` (from `--meta-accounts`); empty, or an
    /// empty entry, uses `password`.
    pub passwords: Vec<String>,
    pub room_id: Option<i16>,
    pub game_id: Option<u32>,
    pub game_name: Option<String>,
    pub timeout: Duration,
}

impl MetaserverLookup {
    /// The account seat `seat` logs in as: its own, or the shared one; "" for a guest.
    pub fn login_for(&self, seat: usize) -> &str {
        self.logins
            .get(seat)
            .or(self.logins.first())
            .map_or("", String::as_str)
    }

    /// The password for `login`: its own, or the shared one.
    pub fn password_for(&self, login: &str) -> &str {
        self.logins
            .iter()
            .position(|l| l == login)
            .and_then(|i| self.passwords.get(i))
            .filter(|p| !p.is_empty())
            .unwrap_or(&self.password)
    }

    /// How many room logins the seats need: one per account, at most one per seat.
    pub fn presences_for(&self, seats: usize) -> usize {
        self.logins.len().clamp(1, seats.max(1))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotClientConfig {
    pub target: Option<String>,
    pub game_kind: GameKind,
    pub password: String,
    pub metaserver_join: bool,
    pub metaserver: Option<MetaserverLookup>,
    pub tfl_wire: TflWireMode,
    pub user_id: u32,
    pub count: usize,
    pub difficulty: BotDifficulty,
    pub team_mode: bool,
    pub name: Option<String>,
    pub team_name: String,
    pub bot_params: Option<PathBuf>,
    pub bot_policy: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub plugins_dir: Option<PathBuf>,
    pub max_games: u32,
    pub lobby_timeout: Duration,
    pub idle_leave: Duration,
    pub films_dir: Option<PathBuf>,
    pub validate_assets: bool,
}

impl Default for BotClientConfig {
    fn default() -> Self {
        Self {
            target: None,
            game_kind: GameKind::Myth2,
            password: String::new(),
            metaserver_join: false,
            metaserver: None,
            tfl_wire: TflWireMode::Stock15,
            user_id: 0,
            count: 1,
            difficulty: BotDifficulty::Normal,
            team_mode: false,
            name: None,
            team_name: DEFAULT_TEAM_NAME.to_owned(),
            bot_params: None,
            bot_policy: None,
            data_dir: None,
            plugins_dir: None,
            max_games: 0,
            lobby_timeout: Duration::from_secs(DEFAULT_LOBBY_TIMEOUT_SECS),
            idle_leave: Duration::from_secs(DEFAULT_IDLE_LEAVE_SECS),
            films_dir: None,
            validate_assets: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliParseResult {
    Help(&'static str),
    Run(Box<BotClientConfig>),
}

pub fn parse_cli_args(args: &[String]) -> Result<CliParseResult, String> {
    let env_bot_pw = std::env::var("MANDRAKE_BOT_PASSWORD").ok();
    let env_meta_pw = std::env::var("MANDRAKE_META_PASSWORD").ok();
    parse_cli_args_with_env(args, env_bot_pw.as_deref(), env_meta_pw.as_deref())
}

pub fn parse_cli_args_with_env(
    args: &[String],
    env_bot_password: Option<&str>,
    env_meta_password: Option<&str>,
) -> Result<CliParseResult, String> {
    let mut cfg = BotClientConfig::default();
    let mut password_set = false;
    let mut meta_addr: Option<String> = None;
    let mut meta_logins: Vec<String> = Vec::new();
    let mut meta_passwords: Vec<String> = Vec::new();
    let mut meta_accounts: Option<PathBuf> = None;
    let mut count_set = false;
    let mut meta_password = String::new();
    let mut meta_password_set = false;
    let mut meta_room: Option<i16> = None;
    let mut meta_game_id: Option<u32> = None;
    let mut meta_game_name: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next_val = |idx: &mut usize, flag: &str| -> Result<String, String> {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value\n{USAGE}"))
        };
        match arg {
            "-h" | "--help" => return Ok(CliParseResult::Help(USAGE)),
            "--game" => {
                let raw = next_val(&mut i, "--game")?;
                cfg.game_kind = match raw.to_ascii_lowercase().as_str() {
                    "myth2" => GameKind::Myth2,
                    "tfl" => GameKind::Tfl,
                    "myth3" => GameKind::Myth3,
                    _ => {
                        return Err(format!(
                            "invalid --game {raw:?}: expected myth2, tfl, or myth3"
                        ));
                    }
                };
            }
            "--password" => {
                cfg.password = next_val(&mut i, "--password")?;
                password_set = true;
            }
            "--metaserver-join" => cfg.metaserver_join = true,
            "--metaserver" => {
                meta_addr = Some(next_val(&mut i, "--metaserver")?);
            }
            "--meta-login" => {
                meta_logins = next_val(&mut i, "--meta-login")?
                    .split(',')
                    .map(|l| l.trim().to_owned())
                    .filter(|l| !l.is_empty())
                    .collect();
            }
            "--meta-accounts" => {
                meta_accounts = Some(PathBuf::from(next_val(&mut i, "--meta-accounts")?));
            }
            "--meta-password" => {
                meta_password = next_val(&mut i, "--meta-password")?;
                meta_password_set = true;
            }
            "--meta-room" => {
                let raw = next_val(&mut i, "--meta-room")?;
                meta_room = Some(
                    raw.parse::<i16>()
                        .map_err(|_| format!("invalid --meta-room {raw:?}: expected integer"))?,
                );
            }
            "--meta-game-id" => {
                let raw = next_val(&mut i, "--meta-game-id")?;
                meta_game_id = Some(
                    raw.parse::<u32>()
                        .map_err(|_| format!("invalid --meta-game-id {raw:?}: expected u32"))?,
                );
            }
            "--meta-game-name" => {
                meta_game_name = Some(next_val(&mut i, "--meta-game-name")?);
            }
            "--tfl-wire" => {
                let raw = next_val(&mut i, "--tfl-wire")?;
                cfg.tfl_wire = match raw.to_ascii_lowercase().as_str() {
                    "mandrake" => TflWireMode::Mandrake,
                    "1.5" => TflWireMode::Stock15,
                    _ => {
                        return Err(format!(
                            "invalid --tfl-wire {raw:?}: expected mandrake or 1.5"
                        ));
                    }
                };
            }
            "--user-id" => {
                let raw = next_val(&mut i, "--user-id")?;
                cfg.user_id = raw
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --user-id {raw:?}: expected u32"))?;
            }
            "--count" => {
                let raw = next_val(&mut i, "--count")?;
                let n = raw.parse::<usize>().map_err(|_| {
                    format!("invalid --count {raw:?}: expected 1..={MAX_BOT_SEATS}")
                })?;
                if !(1..=MAX_BOT_SEATS).contains(&n) {
                    return Err(format!(
                        "invalid --count {n}: must be between 1 and {MAX_BOT_SEATS}"
                    ));
                }
                cfg.count = n;
                count_set = true;
            }
            "--difficulty" => {
                let raw = next_val(&mut i, "--difficulty")?;
                cfg.difficulty = BotDifficulty::parse(&raw).ok_or_else(|| {
                    format!("invalid --difficulty {raw:?}: expected easy, normal, or hard")
                })?;
            }
            "--team" => cfg.team_mode = true,
            "--ffa" => cfg.team_mode = false,
            "--name" => {
                let raw = next_val(&mut i, "--name")?;
                if raw.trim().is_empty() {
                    return Err("--name cannot be empty".to_owned());
                }
                cfg.name = Some(raw);
            }
            "--team-name" => {
                cfg.team_name = next_val(&mut i, "--team-name")?;
            }
            "--bot-params" => {
                cfg.bot_params = Some(PathBuf::from(next_val(&mut i, "--bot-params")?));
            }
            "--bot-policy" => {
                cfg.bot_policy = Some(PathBuf::from(next_val(&mut i, "--bot-policy")?));
            }
            "--data-dir" => {
                cfg.data_dir = Some(PathBuf::from(next_val(&mut i, "--data-dir")?));
            }
            "--plugins-dir" => {
                cfg.plugins_dir = Some(PathBuf::from(next_val(&mut i, "--plugins-dir")?));
            }
            "--games" => {
                let raw = next_val(&mut i, "--games")?;
                cfg.max_games = raw
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --games {raw:?}: expected non-negative u32"))?;
            }
            "--lobby-timeout" => {
                let raw = next_val(&mut i, "--lobby-timeout")?;
                let secs = raw.parse::<u64>().map_err(|_| {
                    format!("invalid --lobby-timeout {raw:?}: expected non-negative seconds")
                })?;
                cfg.lobby_timeout = Duration::from_secs(secs);
            }
            "--idle-leave-secs" => {
                let raw = next_val(&mut i, "--idle-leave-secs")?;
                let secs = raw.parse::<u64>().map_err(|_| {
                    format!("invalid --idle-leave-secs {raw:?}: expected non-negative seconds")
                })?;
                cfg.idle_leave = Duration::from_secs(secs);
            }
            "--films-dir" => {
                cfg.films_dir = Some(PathBuf::from(next_val(&mut i, "--films-dir")?));
            }
            other if !other.starts_with('-') && cfg.target.is_none() => {
                cfg.target = Some(other.to_owned());
            }
            other => {
                return Err(format!("unknown argument {other:?}\n{USAGE}"));
            }
        }
        i += 1;
    }

    if !password_set && let Some(pw) = env_bot_password {
        cfg.password = pw.to_owned();
    }
    if !meta_password_set && let Some(pw) = env_meta_password {
        meta_password = pw.to_owned();
    }

    if let Some(raw_meta) = meta_addr {
        let (host, port) =
            mandrake_session::metaserver::parse_host_port(&raw_meta, DEFAULT_LOGIN_PORT);
        if host.trim().is_empty() || port == 0 {
            return Err(format!("invalid --metaserver address {raw_meta:?}"));
        }
        if meta_game_id.is_none()
            && meta_game_name
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
        {
            return Err(
                "--metaserver requires --meta-game-id <U32> or --meta-game-name <STR>".to_owned(),
            );
        }
        if let Some(path) = &meta_accounts {
            if !meta_logins.is_empty() {
                return Err("give --meta-login or --meta-accounts, not both".to_owned());
            }
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("read --meta-accounts {}: {e}", path.display()))?;
            (meta_logins, meta_passwords) = parse_meta_accounts(&text)?;
            if meta_logins.is_empty() {
                return Err(format!(
                    "--meta-accounts {} names no accounts",
                    path.display()
                ));
            }
        }
        if meta_logins.len() > MAX_BOT_SEATS {
            return Err(format!(
                "--meta-login names {} accounts; at most {MAX_BOT_SEATS} seats",
                meta_logins.len()
            ));
        }
        if meta_logins.len() > 1 {
            if !count_set {
                cfg.count = meta_logins.len();
            } else if cfg.count > meta_logins.len() {
                return Err(format!(
                    "--count {} needs as many --meta-login accounts, got {}: a room keeps an account logged in only once",
                    cfg.count,
                    meta_logins.len()
                ));
            }
        }
        cfg.metaserver_join = true;
        cfg.metaserver = Some(MetaserverLookup {
            host,
            port,
            logins: meta_logins,
            password: meta_password,
            passwords: meta_passwords,
            room_id: meta_room,
            game_id: meta_game_id,
            game_name: meta_game_name,
            timeout: Duration::from_secs(DEFAULT_METASERVER_TIMEOUT_SECS),
        });
    } else if cfg.target.is_none() {
        return Err(format!(
            "missing <HOST:PORT> (or specify --metaserver)\n{USAGE}"
        ));
    }

    Ok(CliParseResult::Run(Box::new(cfg)))
}

/// Reads an accounts file: a login per line, optionally followed by whitespace and that account's
/// password. Blank lines and lines starting with `#` are skipped.
pub fn parse_meta_accounts(text: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let mut logins = Vec::new();
    let mut passwords = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let login = parts.next().unwrap_or_default().to_owned();
        let password = parts.next().unwrap_or_default().trim().to_owned();
        if logins.contains(&login) {
            return Err(format!(
                "--meta-accounts line {}: {login:?} is listed twice",
                n + 1
            ));
        }
        logins.push(login);
        passwords.push(password);
    }
    Ok((logins, passwords))
}

pub struct PreparedGameDir {
    path: PathBuf,
    temp_root: Option<PathBuf>,
}

impl PreparedGameDir {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PreparedGameDir {
    fn drop(&mut self) {
        if let Some(root) = &self.temp_root {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

fn is_valid_game_dir(kind: GameKind, dir: &Path) -> bool {
    match kind {
        GameKind::Myth2 => Config::is_complete_myth2_data_dir(dir),
        GameKind::Tfl => mandrake_tag::tag_files::open_tfl_tags(dir).is_ok(),
        GameKind::Myth3 => mandrake_tag::m3::open_m3_tags(dir).is_ok(),
    }
}

fn discover_data_dir(kind: GameKind) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok();
    let exe_dir = mandrake_common::data_dirs::portable_exe_dir();
    let os_config_base = mandrake_common::user_dirs::os_config_base();
    let home_dir = mandrake_common::user_dirs::home_dir();

    let env_name = match kind {
        GameKind::Myth2 => "MYTH2_DATA_DIR",
        GameKind::Tfl => "TFL_DATA_DIR",
        GameKind::Myth3 => "MYTH3_DATA_DIR",
    };

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(env_dir) = std::env::var_os(env_name).filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(env_dir));
    }

    let conf_name = mandrake_common::user_dirs::DEFAULT_CONF_NAME;
    let mut conf_paths: Vec<PathBuf> = Vec::new();
    if let Some(dir) = cwd.as_deref() {
        conf_paths.push(dir.join(conf_name));
    }
    if let Some(dir) = exe_dir.as_deref() {
        conf_paths.push(dir.join(conf_name));
    }
    if let Some(os_base) = os_config_base.as_deref() {
        conf_paths.push(
            os_base
                .join(mandrake_common::user_dirs::APP_DIR)
                .join(conf_name),
        );
    }
    for conf_path in conf_paths {
        if let Ok(text) = std::fs::read_to_string(&conf_path) {
            let paths = mandrake_conf::toml_patch::read_game_paths(
                &text,
                conf_path.parent(),
                home_dir.as_deref(),
            );
            let configured = match kind {
                GameKind::Myth2 => paths.myth2_data,
                GameKind::Tfl => paths.tfl_data,
                GameKind::Myth3 => paths.myth3_data,
            };
            if let Some(dir) = configured {
                candidates.push(dir);
            }
        }
    }

    if let Some(dir) = exe_dir.as_deref() {
        candidates.push(dir.to_path_buf());
    }
    if let Some(dir) = cwd.as_deref() {
        candidates.push(dir.to_path_buf());
    }
    if let Some(dir) = exe_dir.as_deref() {
        candidates.push(dir.join("data"));
    }
    if let Some(dir) = cwd.as_deref() {
        candidates.push(dir.join("data"));
    }

    candidates
        .into_iter()
        .find(|dir| is_valid_game_dir(kind, dir))
}

#[cfg(unix)]
fn link_entry(src: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(not(unix))]
fn link_entry(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "separate --plugins-dir is only supported on Unix",
    ))
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

pub fn prepare_game_dir(
    kind: GameKind,
    data_dir: Option<&Path>,
    plugins_dir: Option<&Path>,
    validate_assets: bool,
) -> Result<PreparedGameDir, String> {
    let resolved = match data_dir {
        Some(dir) => dir.to_path_buf(),
        None => match discover_data_dir(kind) {
            Some(dir) => dir,
            None if !validate_assets => std::env::temp_dir(),
            None => {
                return Err(format!(
                    "could not auto-discover a {} data directory; pass --data-dir <PATH>",
                    kind.name()
                ));
            }
        },
    };
    if validate_assets && !resolved.is_dir() {
        return Err(format!(
            "data directory does not exist: {}",
            resolved.display()
        ));
    }

    let Some(plugins) = plugins_dir.filter(|_| matches!(kind, GameKind::Myth2 | GameKind::Myth3))
    else {
        return Ok(PreparedGameDir {
            path: resolved,
            temp_root: None,
        });
    };
    if same_path(plugins, &resolved.join("plugins")) {
        return Ok(PreparedGameDir {
            path: resolved,
            temp_root: None,
        });
    }

    let id = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_root = std::env::temp_dir().join(format!("mandrake-bot-{}-{id}", std::process::id()));
    let game_dir = temp_root.join("game");
    std::fs::create_dir_all(&game_dir)
        .map_err(|e| format!("create temp game dir {}: {e}", game_dir.display()))?;
    let abs = |p: &Path| {
        std::fs::canonicalize(p).map_err(|e| format!("canonicalize {}: {e}", p.display()))
    };
    for entry in std::fs::read_dir(&resolved)
        .map_err(|e| format!("read data_dir {}: {e}", resolved.display()))?
    {
        let entry = entry.map_err(|e| format!("read_dir entry: {e}"))?;
        if entry.file_name() != "plugins" {
            link_entry(&abs(&entry.path())?, &game_dir.join(entry.file_name()))
                .map_err(|e| format!("link {}: {e}", entry.path().display()))?;
        }
    }
    link_entry(&abs(plugins)?, &game_dir.join("plugins"))
        .map_err(|e| format!("link plugins_dir {}: {e}", plugins.display()))?;

    Ok(PreparedGameDir {
        path: game_dir,
        temp_root: Some(temp_root),
    })
}

fn resolve_socket_addr(target: &str) -> Result<SocketAddr, String> {
    let mut addrs = target
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {target:?}: {e}"))?;
    let mut fallback = None;
    for addr in addrs.by_ref() {
        if addr.is_ipv4() {
            return Ok(addr);
        }
        if fallback.is_none() {
            fallback = Some(addr);
        }
    }
    fallback.ok_or_else(|| format!("no addresses resolved for {target:?}"))
}

fn connect_tcp_nonblocking(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let target = format!("{host}:{port}");
    let addr = resolve_socket_addr(&target)?;
    let stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = stream.set_nodelay(true);
    stream
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking {addr}: {e}"))?;
    Ok(stream)
}

fn flush_metaserver_stream(
    client: &mut MetaserverClient,
    stream: &mut TcpStream,
) -> io::Result<()> {
    while !client.peek_outgoing().is_empty() {
        match stream.write(client.peek_outgoing()) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "metaserver closed during write",
                ));
            }
            Ok(n) => client.consume_outgoing(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_metaserver_stream(
    client: &mut MetaserverClient,
    stream: &mut TcpStream,
) -> io::Result<bool> {
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => client.receive(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// How a bot introduces itself to a room: kind bot, and no room-move feature, since it doesn't
/// follow the metaserver's room-move packet. Room servers that read the declaration (bagrada's)
/// tell bots from players by it; others ignore it.
pub fn bot_declaration() -> ClientDeclaration {
    ClientDeclaration::new(ClientKind::Bot, 0)
}

fn room_player_data(kind: GameKind, login: &str) -> MetaserverPlayerData {
    let mut player_data = MetaserverPlayerData::default();
    let (ver, bld) = match kind {
        GameKind::Myth2 => (
            mandrake_net::player_data::GAMEPLAY_VERSION,
            mandrake_net::player_data::BUILD_NUMBER,
        ),
        GameKind::Tfl => (TFL_PLAYER_VERSION, 0),
        GameKind::Myth3 => (M3_PLAYER_VERSION, M3_BUILD_NUMBER),
    };
    player_data.version = ver;
    player_data.build = bld;
    player_data.name = if login.is_empty() {
        b"Bot".to_vec()
    } else {
        login.as_bytes().to_vec()
    };
    player_data
}

/// A logged-in metaserver room connection, and the game it found if it was asked to find one.
struct RoomLogin {
    client: MetaserverClient,
    stream: TcpStream,
    started: Instant,
    target: Option<SocketAddr>,
}

/// Logs `login` in (guest when empty) and enters the lookup's room; with `find_game`, waits too
/// for the lookup's game to be listed.
fn enter_room(
    kind: GameKind,
    lookup: &MetaserverLookup,
    login: &str,
    find_game: bool,
) -> Result<RoomLogin, String> {
    let started = Instant::now();
    let deadline = started + lookup.timeout.max(Duration::from_secs(1));
    let mut stream = connect_tcp_nonblocking(&lookup.host, lookup.port, CONNECT_TIMEOUT)?;

    let login_cfg = LoginConfig {
        login_host: lookup.host.clone(),
        login_port: lookup.port,
        login: login.as_bytes().to_vec(),
        password: lookup.password_for(login).as_bytes().to_vec(),
        guest: login.is_empty(),
        update_appearance: false,
        player_data: room_player_data(kind, login),
        language: 0,
        game_kind: kind,
        declaration: Some(bot_declaration()),
    };

    let mut client = MetaserverClient::new(login_cfg, 0);
    let mut room_entered = false;
    let mut connected_room = false;

    loop {
        if Instant::now() >= deadline {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(if room_entered {
                "timed out resolving game on metaserver".to_owned()
            } else {
                format!("timed out entering the metaserver room as {login:?}")
            });
        }
        let now_ms = started.elapsed().as_millis() as u64;
        if let Err(e) = flush_metaserver_stream(&mut client, &mut stream) {
            return Err(format!("metaserver write error: {e}"));
        }
        let eof = match read_metaserver_stream(&mut client, &mut stream) {
            Ok(eof) => eof,
            Err(e) => return Err(format!("metaserver read error: {e}")),
        };
        let events = client.poll(now_ms);
        for event in events {
            match event {
                MetaserverEvent::RoomList(rooms) if !connected_room => {
                    let chosen = match lookup.room_id {
                        Some(id) => rooms.iter().find(|r| r.room_id == id).map(|r| r.room_id),
                        None => rooms.first().map(|r| r.room_id),
                    };
                    let Some(target_room_id) = chosen else {
                        return Err(match lookup.room_id {
                            Some(id) => format!("metaserver room {id} not found"),
                            None => "metaserver returned no rooms".to_owned(),
                        });
                    };
                    let Some(target) = client.connect_room(target_room_id, now_ms) else {
                        return Err(format!(
                            "failed to initiate room {target_room_id} connection"
                        ));
                    };
                    let _ = stream.shutdown(Shutdown::Both);
                    stream = connect_tcp_nonblocking(&target.host, target.port, CONNECT_TIMEOUT)?;
                    connected_room = true;
                }
                MetaserverEvent::RoomEntered { .. } => {
                    room_entered = true;
                }
                MetaserverEvent::ProtocolError(err) => {
                    return Err(format!("metaserver protocol error: {err}"));
                }
                MetaserverEvent::Disconnected => {
                    return Err(if room_entered {
                        "disconnected from metaserver before finding target game".to_owned()
                    } else {
                        format!("disconnected from metaserver logging in as {login:?}")
                    });
                }
                _ => {}
            }
        }

        if room_entered && !find_game {
            return Ok(RoomLogin {
                client,
                stream,
                started,
                target: None,
            });
        }
        if room_entered {
            for entry in client.games().values() {
                if u16::from(entry.aux.verb) == metaserver_verb::DELETE {
                    continue;
                }
                let id_match = lookup.game_id.is_some_and(|want| entry.aux.game_id == want);
                let name_match = lookup.game_name.as_deref().is_some_and(|want| {
                    entry.game_blob().ok().is_some_and(|blob| {
                        let decoded = mandrake_rec::mac_roman::decode(until_nul(&blob.game_name));
                        decoded.trim().eq_ignore_ascii_case(want.trim())
                    })
                });
                if id_match || name_match {
                    let ip = Ipv4Addr::from(entry.aux.host_ip);
                    let port = entry.aux.port;
                    if port == 0 {
                        return Err(format!(
                            "metaserver game {} has invalid port 0",
                            entry.aux.game_id
                        ));
                    }
                    let addr = SocketAddr::from((ip, port));
                    info!(
                        "bot-client: resolved metaserver game {} to {}",
                        entry.aux.game_id, addr
                    );
                    return Ok(RoomLogin {
                        client,
                        stream,
                        started,
                        target: Some(addr),
                    });
                }
            }
        }

        if eof && !matches!(client.phase(), ClientPhase::RoomDhWait { .. }) {
            return Err("metaserver closed connection before finding target game".to_owned());
        }

        std::thread::sleep(METASERVER_POLL);
    }
}

/// Finds the lookup's game on the metaserver as its first login, then logs out: the game's
/// address and the login's user id.
pub fn resolve_metaserver_target(
    kind: GameKind,
    lookup: &MetaserverLookup,
) -> Result<(SocketAddr, Option<u32>), String> {
    let login = enter_room(kind, lookup, lookup.login_for(0), true)?;
    let _ = login.stream.shutdown(Shutdown::Both);
    let addr = login
        .target
        .expect("enter_room with find_game returns the game");
    Ok((addr, login.client.user_id()))
}

enum PresenceCmd {
    InGame(bool),
}

/// A bot account's place in the metaserver room, kept for as long as the bot plays. A room
/// server records a game's players from the accounts in its room when the host reports them,
/// so a bot that logged out before joining would leave no result. The connection is pumped on
/// its own thread; dropping the presence logs out.
pub struct RoomPresence {
    login: String,
    user_id: Option<u32>,
    target: Option<SocketAddr>,
    cmds: Option<std::sync::mpsc::Sender<PresenceCmd>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RoomPresence {
    /// Logs `login` in to the lookup's room and keeps it there; with `find_game`, also finds the
    /// lookup's game, whose address `target` then gives.
    pub fn start(
        kind: GameKind,
        lookup: &MetaserverLookup,
        login: &str,
        find_game: bool,
    ) -> Result<Self, String> {
        let room = enter_room(kind, lookup, login, find_game)?;
        let user_id = room.client.user_id();
        let target = room.target;
        let (tx, rx) = std::sync::mpsc::channel();
        let name = login.to_owned();
        let thread = std::thread::Builder::new()
            .name(format!("bot-presence-{login}"))
            .spawn(move || keep_presence(room, rx, &name))
            .map_err(|e| format!("spawn metaserver presence thread: {e}"))?;
        info!("bot-client: {login:?} is in the metaserver room as user {user_id:?}");
        Ok(Self {
            login: login.to_owned(),
            user_id,
            target,
            cmds: Some(tx),
            thread: Some(thread),
        })
    }

    pub fn user_id(&self) -> Option<u32> {
        self.user_id
    }

    pub fn target(&self) -> Option<SocketAddr> {
        self.target
    }

    /// Shows the account in a game, or out of one, in the room's player list.
    pub fn set_in_game(&self, in_game: bool) {
        if let Some(tx) = &self.cmds {
            let _ = tx.send(PresenceCmd::InGame(in_game));
        }
    }

    /// Whether the room connection is still up.
    pub fn is_connected(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for RoomPresence {
    fn drop(&mut self) {
        self.cmds.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        info!("bot-client: {:?} left the metaserver room", self.login);
    }
}

fn keep_presence(mut room: RoomLogin, cmds: std::sync::mpsc::Receiver<PresenceCmd>, login: &str) {
    use std::sync::mpsc::RecvTimeoutError;
    loop {
        let now_ms = room.started.elapsed().as_millis() as u64;
        match cmds.recv_timeout(PRESENCE_POLL) {
            Ok(PresenceCmd::InGame(in_game)) => {
                room.client.set_in_game(in_game, now_ms);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                room.client.logout(now_ms);
                let _ = flush_metaserver_stream(&mut room.client, &mut room.stream);
                let _ = room.stream.shutdown(Shutdown::Both);
                return;
            }
        }
        if let Err(e) = flush_metaserver_stream(&mut room.client, &mut room.stream) {
            warn!("bot-client: {login:?} lost the metaserver room: {e}");
            return;
        }
        let eof = match read_metaserver_stream(&mut room.client, &mut room.stream) {
            Ok(eof) => eof,
            Err(e) => {
                warn!("bot-client: {login:?} lost the metaserver room: {e}");
                return;
            }
        };
        for event in room.client.poll(now_ms) {
            if matches!(event, MetaserverEvent::Disconnected) {
                warn!("bot-client: {login:?} was disconnected from the metaserver room");
                return;
            }
        }
        if eof {
            warn!("bot-client: the metaserver closed {login:?}'s room connection");
            return;
        }
    }
}

fn seat_display_name(config: &BotClientConfig, seat_index: usize) -> String {
    match &config.name {
        Some(base) if config.count > 1 => format!("{base} {}", seat_index + 1),
        Some(base) => base.clone(),
        None => BOT_NAMES[seat_index % BOT_NAMES.len()].to_owned(),
    }
}

fn build_join_request(
    config: &BotClientConfig,
    seat_index: usize,
    effective_user_id: u32,
) -> JoinRequest {
    let display = seat_display_name(config, seat_index);
    let name_bytes = mandrake_rec::mac_roman::encode(&display);
    let team_bytes = mandrake_rec::mac_roman::encode(&config.team_name);
    let colors = BOT_COLORS[seat_index % BOT_COLORS.len()];
    // Never set BOT_MARK: external mandrake-bot peers join as ordinary network players so
    // mandrake-server hosts do not confuse them with host-managed in-process bots. They mark
    // their records REMOTE_BOT_MARK instead, which a host reads as "a bot, but a joined player".
    let mut player = PlayerData::new(&name_bytes, &team_bytes, colors);
    player.field_22 = REMOTE_BOT_MARK;
    match config.game_kind {
        GameKind::Myth2 => {}
        GameKind::Tfl => {
            player.version = TFL_PLAYER_VERSION;
            player.build = 0;
        }
        GameKind::Myth3 => {
            player.version = M3_PLAYER_VERSION;
            player.build = M3_BUILD_NUMBER;
        }
    }
    if effective_user_id != 0 {
        player.metaserver = 1;
        player.metaserver_id = effective_user_id as i32;
    } else if config.metaserver_join {
        player.metaserver = 1;
    }
    JoinRequest {
        name: name_bytes,
        password: config.password.as_bytes().to_vec(),
        player,
    }
}

struct BotSeat {
    seat_index: usize,
    endpoint: Endpoint,
    joined: bool,
    net_id: Option<u8>,
    ready_sent: bool,
    team_requested_for: Option<i32>,
    team_locked_sent: bool,
    pregame_loaded_sent: bool,
    end_loaded_sent: bool,
    started: bool,
    ended: bool,
}

impl BotSeat {
    fn connect(
        config: &BotClientConfig,
        addr: SocketAddr,
        seat_index: usize,
        effective_user_id: u32,
        now_ms: u64,
    ) -> io::Result<Self> {
        let req = build_join_request(config, seat_index, effective_user_id);
        let mut endpoint = Endpoint::join_with_greeting(
            config.game_kind,
            addr,
            req,
            now_ms,
            !config.metaserver_join,
        )?;
        endpoint.joiner_mut().disable_owner_hello();
        Ok(Self {
            seat_index,
            endpoint,
            joined: false,
            net_id: None,
            ready_sent: false,
            team_requested_for: None,
            team_locked_sent: false,
            pregame_loaded_sent: false,
            end_loaded_sent: false,
            started: false,
            ended: false,
        })
    }

    fn reset_for_lobby(&mut self) {
        self.ready_sent = false;
        self.team_requested_for = None;
        self.team_locked_sent = false;
        self.pregame_loaded_sent = false;
        self.end_loaded_sent = false;
        self.started = false;
        self.ended = false;
    }

    fn reset_for_match(&mut self) {
        self.endpoint.joiner_mut().new_map();
        self.pregame_loaded_sent = false;
        self.end_loaded_sent = false;
        self.started = false;
        self.ended = false;
    }
}

fn validate_lobby_description(
    kind: GameKind,
    game_dir: &Path,
    desc: &GameDescription,
    validate_assets: bool,
) -> Result<(), String> {
    if desc.parameters.options & COOPERATIVE != 0 {
        return Err("cooperative mode is not supported by mandrake-bot".to_owned());
    }
    if !bots_mode_supported(desc) {
        return Err(format!(
            "unsupported game type {} (supported: 0..=12)",
            desc.parameters.game_type
        ));
    }
    if !validate_assets {
        return Ok(());
    }
    match kind {
        GameKind::Myth2 => crate::owner::check_description(game_dir, desc),
        GameKind::Tfl => {
            let words = mandrake_tag::tag_files::tfl_data_checksums(game_dir, None)
                .unwrap_or(DEFAULT_TFL_DATA_WORDS);
            crate::tfl_game::check_description(game_dir, words, desc)
        }
        GameKind::Myth3 => {
            let checksum = mandrake_session::m3::m3_dir_foundation_checksum(game_dir);
            crate::m3_game::check_description(game_dir, checksum, desc)
        }
    }
}

fn is_host_observer(
    kind: GameKind,
    desc: Option<&GameDescription>,
    host_player: &PlayerData,
) -> bool {
    if host_player.field_22 == SERVER_MARK {
        return true;
    }
    let Some(d) = desc else {
        return false;
    };
    match kind {
        GameKind::Myth2 => d.parameters.options & HOST_OBSERVER != 0,
        GameKind::Myth3 => d.parameters.options & M3_HOST_OBSERVER != 0,
        GameKind::Tfl => false,
    }
}

fn count_lobby_humans(kind: GameKind, seats: &[BotSeat]) -> usize {
    let Some(primary) = seats.first() else {
        return 0;
    };
    let my_ids: BTreeSet<u16> = seats
        .iter()
        .filter_map(|s| s.net_id.map(u16::from))
        .collect();
    let desc = primary.endpoint.joiner().description();
    primary
        .endpoint
        .joiner()
        .players()
        .into_iter()
        .filter(|p| {
            if my_ids.contains(&p.id) || is_any_bot_record(&p.data) {
                return false;
            }
            if p.id == u16::from(HOST_NET_ID) && is_host_observer(kind, desc, &p.data) {
                return false;
            }
            true
        })
        .count()
}

fn leave_all(seats: &mut Vec<BotSeat>) {
    for seat in seats.drain(..) {
        seat.endpoint.leave();
    }
}

fn ensure_teams_and_ready(config: &BotClientConfig, seats: &mut [BotSeat], desc: &GameDescription) {
    let teams_enabled = (desc.parameters.options & TEAMS) != 0;
    let captain_id = seats.first().and_then(|s| s.net_id);
    let players = seats
        .first()
        .map(|s| s.endpoint.joiner().players())
        .unwrap_or_default();

    let mut all_teamed = true;
    if config.team_mode
        && teams_enabled
        && seats.len() > 1
        && let Some(cap_id) = captain_id
    {
        let cap_target = i32::from(cap_id);
        for seat in seats.iter_mut().skip(1) {
            let Some(my_id) = seat.net_id else {
                all_teamed = false;
                continue;
            };
            let my_team = players
                .iter()
                .find(|p| p.id == u16::from(my_id))
                .map_or(NONE, |p| p.data.team);
            if my_team == cap_target {
                continue;
            }
            all_teamed = false;
            if my_team == NONE
                && seat.team_requested_for != Some(cap_target)
                && seat.endpoint.joiner_mut().team_button(Some(cap_target))
            {
                seat.team_requested_for = Some(cap_target);
                seat.endpoint.flush();
            }
        }
        if all_teamed
            && let Some(captain) = seats.first_mut()
            && !captain.team_locked_sent
        {
            let cap_record = players.iter().find(|p| p.id == u16::from(cap_id));
            if cap_record.is_some_and(|p| p.data.team == cap_target && p.data.team_locked == 0)
                && captain.endpoint.joiner_mut().team_lock()
            {
                captain.team_locked_sent = true;
                captain.endpoint.flush();
            }
        }
    }

    let multi_seat = seats.len() > 1;
    for seat in seats.iter_mut() {
        if !seat.joined || seat.ready_sent {
            continue;
        }
        if config.team_mode && teams_enabled && multi_seat && !all_teamed {
            continue;
        }
        if seat.endpoint.joiner_mut().set_ready(true) {
            seat.ready_sent = true;
            seat.endpoint.flush();
        }
    }
}

enum LobbyStepResult {
    Start { vets: Vec<u8> },
    Exit(BotOutcome),
}

struct LobbyContext<'a> {
    config: &'a BotClientConfig,
    game_dir: &'a Path,
    addr: SocketAddr,
    /// The account id each seat joins as, by seat index.
    seat_user_ids: &'a [u32],
    clock: Instant,
}

fn run_lobby(
    ctx: &LobbyContext<'_>,
    seats: &mut Vec<BotSeat>,
    secondaries_spawned: &mut bool,
    games_played: u32,
    films: &[PathBuf],
) -> LobbyStepResult {
    let config = ctx.config;
    let game_dir = ctx.game_dir;
    let addr = ctx.addr;
    let clock = ctx.clock;
    let lobby_entered = Instant::now();
    let mut no_humans_since: Option<Instant> = None;
    let mut description_validated = false;
    let mut pending_vets: Vec<u8> = Vec::new();
    let mut ever_joined = seats.iter().any(|s| s.joined);

    loop {
        if seats.is_empty() {
            return LobbyStepResult::Exit(BotOutcome::new(
                BotExitCode::Ok,
                "all bot seats disconnected",
                games_played,
                0,
                films.to_vec(),
            ));
        }

        let now_ms = clock.elapsed().as_millis() as u64;
        let mut removed_indices = Vec::new();
        let mut start_triggered = false;
        let mut desc_changed = false;

        for idx in 0..seats.len() {
            let events = seats[idx].endpoint.poll(now_ms);
            for event in events {
                match event {
                    Event::Joined { id } => {
                        seats[idx].joined = true;
                        seats[idx].net_id = Some(id);
                        ever_joined = true;
                        info!(
                            "bot-client: seat {} joined as player {}",
                            seats[idx].seat_index, id
                        );
                    }
                    Event::Denied { reason } => {
                        let text = mandrake_rec::mac_roman::decode(until_nul(&reason));
                        warn!(
                            "bot-client: seat {} join denied: {text}",
                            seats[idx].seat_index
                        );
                        if !ever_joined && idx == 0 {
                            leave_all(seats);
                            return LobbyStepResult::Exit(BotOutcome::new(
                                BotExitCode::NetworkError,
                                format!("join denied: {text}"),
                                games_played,
                                0,
                                films.to_vec(),
                            ));
                        }
                        removed_indices.push(idx);
                    }
                    Event::JoinTimedOut => {
                        warn!("bot-client: seat {} join timed out", seats[idx].seat_index);
                        if !ever_joined && idx == 0 {
                            leave_all(seats);
                            return LobbyStepResult::Exit(BotOutcome::new(
                                BotExitCode::NetworkError,
                                "join timed out",
                                games_played,
                                0,
                                films.to_vec(),
                            ));
                        }
                        removed_indices.push(idx);
                    }
                    Event::HostLost | Event::StreamError(_) => {
                        if !ever_joined && idx == 0 {
                            leave_all(seats);
                            return LobbyStepResult::Exit(BotOutcome::new(
                                BotExitCode::NetworkError,
                                "connection lost before joining",
                                games_played,
                                0,
                                films.to_vec(),
                            ));
                        }
                        info!(
                            "bot-client: seat {} disconnected from host",
                            seats[idx].seat_index
                        );
                        removed_indices.push(idx);
                    }
                    Event::Description(_) => {
                        seats[idx].ready_sent = false;
                        seats[idx].team_requested_for = None;
                        seats[idx].team_locked_sent = false;
                        if idx == 0 {
                            desc_changed = true;
                            description_validated = false;
                        }
                    }
                    Event::Vets(bytes) if idx == 0 => {
                        pending_vets = bytes;
                    }
                    Event::BeginMidgame { .. } => {
                        warn!("bot-client: mid-game join is not supported");
                        leave_all(seats);
                        return LobbyStepResult::Exit(BotOutcome::new(
                            BotExitCode::AssetOrModeError,
                            "mid-game join is not supported",
                            games_played,
                            0,
                            films.to_vec(),
                        ));
                    }
                    Event::SavedGame { .. } => {
                        warn!("bot-client: network savegame playback is not supported");
                        leave_all(seats);
                        return LobbyStepResult::Exit(BotOutcome::new(
                            BotExitCode::AssetOrModeError,
                            "network savegame playback is not supported",
                            games_played,
                            0,
                            films.to_vec(),
                        ));
                    }
                    Event::Configuration {
                        flags: 0,
                        code: code::START,
                        ..
                    } if idx == 0 => {
                        start_triggered = true;
                    }
                    _ => {}
                }
            }
        }

        if !removed_indices.is_empty() {
            removed_indices.sort_unstable();
            removed_indices.dedup();
            let primary_removed = removed_indices.contains(&0);
            for idx in removed_indices.into_iter().rev() {
                let removed = seats.remove(idx);
                removed.endpoint.leave();
            }
            if seats.is_empty() {
                return LobbyStepResult::Exit(BotOutcome::new(
                    BotExitCode::Ok,
                    "all bot seats left or were booted",
                    games_played,
                    0,
                    films.to_vec(),
                ));
            }
            if primary_removed {
                info!(
                    "bot-client: promoted seat {} (player {:?}) to primary",
                    seats[0].seat_index, seats[0].net_id
                );
                for seat in seats.iter_mut() {
                    seat.team_requested_for = None;
                    seat.team_locked_sent = false;
                }
                desc_changed = true;
                description_validated = false;
            }
        }

        if start_triggered {
            let wait_until = Instant::now() + SECONDARY_START_WAIT;
            while seats.len() > 1 && Instant::now() < wait_until {
                let t = clock.elapsed().as_millis() as u64;
                let mut all_in_game = true;
                for seat in seats.iter_mut().skip(1) {
                    let _ = seat.endpoint.poll(t);
                    if !seat.endpoint.joiner().in_game() {
                        all_in_game = false;
                    }
                }
                if all_in_game {
                    break;
                }
                std::thread::sleep(LOBBY_POLL);
            }
            return LobbyStepResult::Start { vets: pending_vets };
        }

        if let Some(desc) = seats[0].endpoint.joiner().description().cloned() {
            if desc_changed || !description_validated {
                if let Err(err) = validate_lobby_description(
                    config.game_kind,
                    game_dir,
                    &desc,
                    config.validate_assets,
                ) {
                    warn!("bot-client: lobby validation failed: {err}");
                    leave_all(seats);
                    return LobbyStepResult::Exit(BotOutcome::new(
                        BotExitCode::AssetOrModeError,
                        err,
                        games_played,
                        0,
                        films.to_vec(),
                    ));
                }
                description_validated = true;
            }

            if !*secondaries_spawned && seats[0].joined {
                *secondaries_spawned = true;
                let max_players = usize::try_from(desc.parameters.max_players.max(0)).unwrap_or(16);
                let current_players = seats[0].endpoint.joiner().players().len();
                let open_slots = max_players.saturating_sub(current_players);
                let extra = config.count.saturating_sub(1).min(open_slots);
                for seat_index in 1..=extra {
                    match BotSeat::connect(
                        config,
                        addr,
                        seat_index,
                        ctx.seat_user_ids.get(seat_index).copied().unwrap_or(0),
                        clock.elapsed().as_millis() as u64,
                    ) {
                        Ok(seat) => seats.push(seat),
                        Err(e) => {
                            warn!("bot-client: failed to connect secondary seat {seat_index}: {e}");
                            break;
                        }
                    }
                }
            }

            if description_validated {
                ensure_teams_and_ready(config, seats, &desc);
            }

            if !config.idle_leave.is_zero() {
                let humans = count_lobby_humans(config.game_kind, seats);
                if humans == 0 {
                    let since = *no_humans_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= config.idle_leave {
                        info!("bot-client: no human players in lobby; leaving");
                        leave_all(seats);
                        return LobbyStepResult::Exit(BotOutcome::new(
                            BotExitCode::Ok,
                            "no human players in lobby",
                            games_played,
                            0,
                            films.to_vec(),
                        ));
                    }
                } else {
                    no_humans_since = None;
                }
            }
        }

        if !config.lobby_timeout.is_zero() && lobby_entered.elapsed() >= config.lobby_timeout {
            info!("bot-client: lobby timeout elapsed; leaving");
            leave_all(seats);
            return LobbyStepResult::Exit(BotOutcome::new(
                BotExitCode::Ok,
                "lobby timeout elapsed",
                games_played,
                0,
                films.to_vec(),
            ));
        }

        seats[0].endpoint.wait(LOBBY_POLL);
    }
}

struct MatchOutcome {
    exit_code: BotExitCode,
    reason: String,
    out_of_sync: usize,
    film: Option<PathBuf>,
    stay_for_next: bool,
}

fn send_bot_commands_to_seats(
    primary_id: Option<u8>,
    primary_ep: &mut Endpoint,
    secondaries: &mut [BotSeat],
    cmds: Vec<(u8, u8, Vec<u8>)>,
) -> bool {
    let mut sent = false;
    for (bot_net_id, kind, payload) in cmds {
        if primary_id == Some(bot_net_id) {
            if primary_ep.joiner_mut().send_command(kind, payload) {
                primary_ep.flush();
                sent = true;
            }
        } else if let Some(seat) = secondaries
            .iter_mut()
            .find(|s| s.net_id == Some(bot_net_id))
            && seat.endpoint.joiner_mut().send_command(kind, payload)
        {
            seat.endpoint.flush();
            sent = true;
        }
    }
    sent
}

fn save_bot_film(
    films_dir: Option<&Path>,
    game_num: u32,
    ext: &str,
    data: &[u8],
) -> Option<PathBuf> {
    let dir = films_dir?;
    if let Err(e) = std::fs::create_dir_all(dir) {
        warn!("bot-client: cannot create films_dir {}: {e}", dir.display());
        return None;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let path = dir.join(format!("bot-{game_num:03}-{ts}.{ext}"));
    match std::fs::write(&path, data) {
        Ok(()) => {
            info!("bot-client: wrote film {}", path.display());
            Some(path)
        }
        Err(e) => {
            warn!("bot-client: failed to write film {}: {e}", path.display());
            None
        }
    }
}

fn play_myth2(
    config: &BotClientConfig,
    game_dir: &Path,
    clock: Instant,
    seats: &mut Vec<BotSeat>,
    vets: Vec<u8>,
    game_num: u32,
) -> MatchOutcome {
    let game: NewGameData = match seats[0].endpoint.joiner().new_game_data() {
        Some(Ok(g)) => g,
        Some(Err(e)) => {
            return MatchOutcome {
                exit_code: BotExitCode::RuntimeError,
                reason: format!("invalid Myth II new-game data: {e:?}"),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
        None => {
            return MatchOutcome {
                exit_code: BotExitCode::RuntimeError,
                reason: "missing Myth II new-game data".to_owned(),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
    };

    for seat in seats.iter_mut() {
        seat.reset_for_match();
    }

    let _ = vets;
    let header = mandrake_net::client::film(game.clone(), &[], 0, b"Network Game");
    let mut sim = match start_sim_as(&header, game_dir, &[], NetRole::Joiner) {
        Ok(sim) => sim,
        Err(e) => {
            return MatchOutcome {
                exit_code: BotExitCode::AssetOrModeError,
                reason: format!("failed to load Myth II map: {e:#}"),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
    };
    if config.films_dir.is_some() {
        sim.recorded_commands = Some(Vec::new());
    }

    let bot_ids: Vec<u8> = seats.iter().filter_map(|s| s.net_id).collect();
    let (mesh_id, plugin_paths) = match Recording::from_bytes(&header) {
        Ok(rec) => {
            let plugins: Vec<&str> = rec
                .header
                .active_plugins
                .iter()
                .map(|p| p.name.as_str())
                .collect();
            let paths = if plugins.is_empty() {
                Vec::new()
            } else {
                let base_len = engine_tag_files(game_dir, &[]).paths.len();
                engine_tag_files(game_dir, &plugins)
                    .paths
                    .into_iter()
                    .skip(base_len)
                    .collect()
            };
            (rec.header.mesh_tag_id, paths)
        }
        Err(_) => (FourCC::new([0; 4]), Vec::new()),
    };
    let overrides: BotOverrides = resolve_bot_overrides(
        game_dir,
        mesh_id,
        &plugin_paths,
        config.bot_params.as_deref(),
        config.bot_policy.as_deref(),
    );
    let mut bot_roster = BotMatchRoster::from_world_view_with_overrides(
        &Myth2WorldView::new(&sim),
        game.seed(),
        &bot_ids,
        GameKind::Myth2,
        config.difficulty,
        &overrides,
    );

    let mut primary = seats.remove(0);
    let mut core = NetLoop::new(
        primary.endpoint,
        Box::new(move || clock.elapsed()),
        "bot-game",
    );
    core.map_loaded();

    let mut speed = GameSpeed::new(GameMode::Network, false, NORMAL_INDEX);
    let mut gate = NetGate::new_map();
    let mut polls_clock = PollClock::new(core.elapsed());
    let mut next_bot_tick = 0u32;
    let mut film_path = None;
    let mut written = false;

    loop {
        let begun = Instant::now();
        let (news, _) = core.poll_events(Some(&mut SimNet(&mut sim)), |_| {});
        core.end_poll(Some(&mut SimNet(&mut sim)));
        core.send_outgoing(&mut SimNet(&mut sim), Vec::new(), |_| {});

        if news.host_lost {
            if !seats.is_empty() {
                let promoted = seats.remove(0);
                info!(
                    "bot-client: primary seat {} lost during match; promoting seat {}",
                    primary.seat_index, promoted.seat_index
                );
                core.endpoint.leave();
                primary = BotSeat {
                    seat_index: promoted.seat_index,
                    endpoint: promoted.endpoint,
                    joined: promoted.joined,
                    net_id: promoted.net_id,
                    ready_sent: promoted.ready_sent,
                    team_requested_for: promoted.team_requested_for,
                    team_locked_sent: promoted.team_locked_sent,
                    pregame_loaded_sent: promoted.pregame_loaded_sent,
                    end_loaded_sent: promoted.end_loaded_sent,
                    started: promoted.started,
                    ended: promoted.ended,
                };
                core.endpoint = primary.endpoint;
                core.host_lost = false;
                core.answer_barriers();
            } else {
                core.endpoint.leave();
                return MatchOutcome {
                    exit_code: BotExitCode::Ok,
                    reason: "host closed connection during match".to_owned(),
                    out_of_sync: sim.out_of_sync.len(),
                    film: film_path,
                    stay_for_next: false,
                };
            }
        }

        let now_ms = core.now_ms();
        poll_secondary_seats_slice(seats, now_ms, true, core.is_over());

        if news.started {
            info!("bot-client: Myth II match started");
            polls_clock = PollClock::new(core.elapsed());
            if sim.current_tick >= next_bot_tick && !sim.engine.game.game_over {
                next_bot_tick = sim.current_tick + 1;
                let cmds = bot_roster.tick_wire(&sim);
                send_bot_commands_to_seats(primary.net_id, &mut core.endpoint, seats, cmds);
            }
        }

        let polls = if core.started {
            polls_clock.polls(core.elapsed())
        } else {
            0
        };
        let mut frame = core.frame(
            &mut SimNet(&mut sim),
            &mut Pace {
                speed: &mut speed,
                gate: &mut gate,
            },
            polls,
        );
        while frame.next_body(&mut SimNet(&mut sim)) {
            if sim.current_tick >= next_bot_tick && !sim.engine.game.game_over {
                next_bot_tick = sim.current_tick + 1;
                let cmds = bot_roster.tick_wire(&sim);
                send_bot_commands_to_seats(primary.net_id, &mut core.endpoint, seats, cmds);
            }
            sim.step();
            if sim.current_tick >= next_bot_tick && !sim.engine.game.game_over {
                next_bot_tick = sim.current_tick + 1;
                let cmds = bot_roster.tick_wire(&sim);
                send_bot_commands_to_seats(primary.net_id, &mut core.endpoint, seats, cmds);
            }
        }
        sim.net_end_of_batch(frame.step.requested);
        core.send_outgoing(&mut SimNet(&mut sim), Vec::new(), |_| {});

        if let Some(stop) = &sim.engine_stop {
            let reason = format!("Myth II sim stopped at tick {}: {stop}", sim.current_tick);
            core.endpoint.leave();
            leave_all(seats);
            return MatchOutcome {
                exit_code: BotExitCode::RuntimeError,
                reason,
                out_of_sync: sim.out_of_sync.len(),
                film: film_path,
                stay_for_next: false,
            };
        }

        if sim.engine.game.game_over && !written {
            written = true;
            if let Some(recorded) = sim.recorded_commands.as_deref() {
                let mut recorder = mandrake_rec::writer::Recorder::new(game.clone(), &[]);
                for cmd in recorded {
                    recorder.record_packet(cmd);
                }
                let data = recorder.finish(sim.current_tick);
                let name = format!("Bot Game {game_num}");
                let bytes = mandrake_rec::writer::film_file(
                    name.as_bytes(),
                    mandrake_rec::writer::subgroup_for_name(name.as_bytes(), &[]),
                    &data,
                );
                film_path = save_bot_film(config.films_dir.as_deref(), game_num, "m2rec", &bytes);
            }
            core.map_over();
        }

        if core.ended || (written && core.end_given_up()) {
            let oos = sim.out_of_sync.len();
            primary.endpoint = core.endpoint;
            primary.reset_for_lobby();
            for seat in seats.iter_mut() {
                seat.reset_for_lobby();
            }
            seats.insert(0, primary);
            let exit_code = if oos > 0 {
                BotExitCode::RuntimeError
            } else {
                BotExitCode::Ok
            };
            return MatchOutcome {
                exit_code,
                reason: if oos > 0 {
                    format!("Myth II match finished with {oos} out-of-sync")
                } else {
                    format!("Myth II match finished at tick {}", sim.current_tick)
                },
                out_of_sync: oos,
                film: film_path,
                stay_for_next: oos == 0,
            };
        }

        if let Some(rest) = FRAME.checked_sub(begun.elapsed()) {
            core.endpoint.wait(rest);
        }
    }
}

struct TflIncoming<'a> {
    net: &'a mut TflNetGame,
    tick: u32,
}

impl NetSim for TflIncoming<'_> {
    fn current_tick(&self) -> u32 {
        self.tick
    }
    fn net_horizon(&self) -> Option<u32> {
        Some(self.net.horizon)
    }
    fn queue_incoming_command(&mut self, packet: CommandPacket) {
        self.net.queue_incoming_command(packet);
    }
    fn take_outgoing_commands(&mut self) -> Vec<CommandPacket> {
        self.net.take_outgoing_commands()
    }
    fn update_head(&mut self, _filling: bool) {}
    fn net_game_speed(&self) -> Option<i16> {
        None
    }
    fn ticks_stopped(&self) -> bool {
        false
    }
    fn net_body_may_run(&mut self) -> bool {
        true
    }
}

struct M3Incoming<'a> {
    net: &'a mut M3NetGame,
    tick: u32,
}

impl NetSim for M3Incoming<'_> {
    fn current_tick(&self) -> u32 {
        self.tick
    }
    fn net_horizon(&self) -> Option<u32> {
        Some(self.net.horizon)
    }
    fn queue_incoming_command(&mut self, packet: CommandPacket) {
        self.net.queue_incoming_command(packet);
    }
    fn take_outgoing_commands(&mut self) -> Vec<CommandPacket> {
        self.net.take_outgoing_commands()
    }
    fn update_head(&mut self, _filling: bool) {}
    fn net_game_speed(&self) -> Option<i16> {
        None
    }
    fn ticks_stopped(&self) -> bool {
        false
    }
    fn net_body_may_run(&mut self) -> bool {
        true
    }
}

fn poll_secondary_seats_slice(seats: &mut Vec<BotSeat>, now_ms: u64, loaded: bool, over: bool) {
    let mut removed = Vec::new();
    for (idx, seat) in seats.iter_mut().enumerate() {
        let events = seat.endpoint.poll(now_ms);
        for event in events {
            match event {
                Event::HostLost | Event::StreamError(_) => {
                    info!(
                        "bot-client: secondary seat {} lost connection during match",
                        seat.seat_index
                    );
                    removed.push(idx);
                }
                Event::AllSynced { .. } => {
                    if seat.pregame_loaded_sent && !seat.started {
                        seat.started = true;
                    } else if seat.end_loaded_sent && !seat.ended {
                        seat.ended = true;
                    }
                }
                _ => {}
            }
        }
        if loaded && !seat.pregame_loaded_sent && seat.endpoint.joiner_mut().loaded() {
            seat.pregame_loaded_sent = true;
        }
        if over && seat.started && !seat.end_loaded_sent && seat.endpoint.joiner_mut().loaded() {
            seat.end_loaded_sent = true;
        }
        seat.endpoint.flush();
    }
    for idx in removed.into_iter().rev() {
        let seat = seats.remove(idx);
        seat.endpoint.leave();
    }
}

fn play_tfl(
    config: &BotClientConfig,
    game_dir: &Path,
    clock: Instant,
    seats: &mut Vec<BotSeat>,
    vets: Vec<u8>,
    game_num: u32,
) -> MatchOutcome {
    let description = match seats[0].endpoint.joiner().description().cloned() {
        Some(d) => d,
        None => {
            return MatchOutcome {
                exit_code: BotExitCode::RuntimeError,
                reason: "missing TFL description at start".to_owned(),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
    };
    let game: TflNewGame = match seats[0].endpoint.joiner().tfl_new_game() {
        Some(Ok(g)) => g,
        Some(Err(e)) => {
            return MatchOutcome {
                exit_code: BotExitCode::RuntimeError,
                reason: format!("invalid TFL new-game data: {e:?}"),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
        None => {
            return MatchOutcome {
                exit_code: BotExitCode::RuntimeError,
                reason: "missing TFL new-game data".to_owned(),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
    };
    let words = mandrake_net::tfl::film_checksums(&description);
    let default_words = mandrake_tag::tag_files::tfl_data_checksums(game_dir, None)
        .unwrap_or(DEFAULT_TFL_DATA_WORDS);
    let plugin_path = match crate::tfl_game::resolve_plugin_for_checksum(
        game_dir,
        default_words[1],
        description.field_230,
    ) {
        Ok(p) => p,
        Err(e) => {
            return MatchOutcome {
                exit_code: BotExitCode::AssetOrModeError,
                reason: e,
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
    };

    for seat in seats.iter_mut() {
        seat.reset_for_match();
    }

    let seed_film = crate::tfl_game::film(&game, words, b"", 0, &vets, &[]);
    let mut sim =
        match TflSim::network_game_with_plugin(game_dir, plugin_path.as_deref(), &seed_film) {
            Ok(sim) => sim,
            Err(stop) => {
                return MatchOutcome {
                    exit_code: BotExitCode::AssetOrModeError,
                    reason: format!("failed to load TFL map: {stop}"),
                    out_of_sync: 0,
                    film: None,
                    stay_for_next: false,
                };
            }
        };

    let bot_ids: Vec<u8> = seats.iter().filter_map(|s| s.net_id).collect();
    let plugin_paths: Vec<PathBuf> = plugin_path.iter().cloned().collect();
    let overrides = resolve_bot_overrides(
        game_dir,
        game.parameters.mesh,
        &plugin_paths,
        config.bot_params.as_deref(),
        config.bot_policy.as_deref(),
    );
    let mut bot_roster = BotMatchRoster::from_world_view_with_overrides(
        &TflWorldView::new(&sim),
        game.parameters.seed,
        &bot_ids,
        GameKind::Tfl,
        config.difficulty,
        &overrides,
    );

    let mut primary = seats.remove(0);
    let local_id = i16::from(primary.net_id.unwrap_or(1));
    let mut tfl_net = TflNetGame::new(local_id, 0);
    let mut core = NetLoop::new(
        primary.endpoint,
        Box::new(move || clock.elapsed()),
        "bot-tfl",
    );
    core.map_loaded();

    let mut polls_clock = PollClock::new(core.elapsed());
    let mut next_bot_tick = 0u32;
    let mut film_path = None;
    let mut written = false;

    loop {
        let begun = Instant::now();
        let polls = if core.started && !written {
            polls_clock.polls(core.elapsed())
        } else {
            0
        };
        let tick_before = sim.tick;
        let mut seen_news: Option<NetNews> = None;
        if polls > 0 {
            let tick = sim.tick;
            if let Err(stop) =
                tfl_net.frame(&mut sim, polls.min(i16::MAX as u32) as i16, false, |q| {
                    let mut inc = TflIncoming { net: q, tick };
                    let (news, _) = core.poll_events(Some(&mut inc), |_| {});
                    core.end_poll(Some(&mut inc));
                    core.send_outgoing(&mut inc, Vec::new(), |_| {});
                    seen_news = Some(news);
                })
            {
                core.endpoint.leave();
                leave_all(seats);
                return MatchOutcome {
                    exit_code: BotExitCode::RuntimeError,
                    reason: format!("TFL sim stopped at tick {}: {stop}", sim.tick),
                    out_of_sync: tfl_net.out_of_sync.len(),
                    film: film_path,
                    stay_for_next: false,
                };
            }
        }
        let news = match seen_news {
            Some(n) => n,
            None => {
                let tick = sim.tick;
                let mut inc = TflIncoming {
                    net: &mut tfl_net,
                    tick,
                };
                let (n, _) = core.poll_events(Some(&mut inc), |_| {});
                core.end_poll(Some(&mut inc));
                core.send_outgoing(&mut inc, Vec::new(), |_| {});
                n
            }
        };

        if news.host_lost {
            if !seats.is_empty() {
                let promoted = seats.remove(0);
                core.endpoint.leave();
                primary = promoted;
                core.endpoint = primary.endpoint;
                core.host_lost = false;
                core.answer_barriers();
            } else {
                core.endpoint.leave();
                return MatchOutcome {
                    exit_code: BotExitCode::Ok,
                    reason: "host closed connection during TFL match".to_owned(),
                    out_of_sync: tfl_net.out_of_sync.len(),
                    film: film_path,
                    stay_for_next: false,
                };
            }
        }

        poll_secondary_seats_slice(seats, core.now_ms(), true, core.is_over());

        if news.started || sim.tick != tick_before {
            if news.started {
                info!("bot-client: TFL match started");
                polls_clock = PollClock::new(core.elapsed());
            }
            if core.started && !sim.game_over() && sim.tick >= next_bot_tick {
                next_bot_tick = sim.tick + 1;
                let view = TflWorldView::new(&sim);
                let cmds = bot_roster.tick_view_wire(&view, &view);
                send_bot_commands_to_seats(primary.net_id, &mut core.endpoint, seats, cmds);
            }
        }

        if sim.game_over() && !written {
            written = true;
            if config.films_dir.is_some() {
                let ran: Vec<CommandPacket> = tfl_net
                    .recorded
                    .iter()
                    .filter(|c| c.tick < sim.tick)
                    .cloned()
                    .collect();
                let bytes = crate::tfl_game::film(
                    &game,
                    words,
                    format!("Bot Game {game_num}").as_bytes(),
                    sim.tick,
                    &vets,
                    &ran,
                );
                film_path = save_bot_film(config.films_dir.as_deref(), game_num, "tflrec", &bytes);
            }
            core.map_over();
        }

        if core.ended || (written && core.end_given_up()) {
            let oos = tfl_net.out_of_sync.len();
            primary.endpoint = core.endpoint;
            primary.reset_for_lobby();
            for seat in seats.iter_mut() {
                seat.reset_for_lobby();
            }
            seats.insert(0, primary);
            return MatchOutcome {
                exit_code: if oos > 0 {
                    BotExitCode::RuntimeError
                } else {
                    BotExitCode::Ok
                },
                reason: if oos > 0 {
                    format!("TFL match finished with {oos} out-of-sync")
                } else {
                    format!("TFL match finished at tick {}", sim.tick)
                },
                out_of_sync: oos,
                film: film_path,
                stay_for_next: oos == 0,
            };
        }

        if let Some(rest) = FRAME.checked_sub(begun.elapsed()) {
            core.endpoint.wait(rest);
        }
    }
}

fn play_m3(
    config: &BotClientConfig,
    game_dir: &Path,
    clock: Instant,
    seats: &mut Vec<BotSeat>,
    game_num: u32,
) -> MatchOutcome {
    let game: M3RecordingHeader = match seats[0].endpoint.joiner().m3_new_game() {
        Some(Ok(g)) => g,
        Some(Err(e)) => {
            return MatchOutcome {
                exit_code: BotExitCode::RuntimeError,
                reason: format!("invalid Myth III new-game data: {e:?}"),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
        None => {
            return MatchOutcome {
                exit_code: BotExitCode::RuntimeError,
                reason: "missing Myth III new-game data".to_owned(),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
    };

    for seat in seats.iter_mut() {
        seat.reset_for_match();
    }

    let plugin_names: Vec<&str> = game
        .active_plugins
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    let archive = match mandrake_tag::m3::open_m3_tags_with_plugins(game_dir, &plugin_names, false)
    {
        Ok(a) => a,
        Err(e) => {
            return MatchOutcome {
                exit_code: BotExitCode::AssetOrModeError,
                reason: format!("cannot open Myth III tags: {e}"),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
    };
    let mut sim = match M3Sim::new_network(&archive, game.clone()) {
        Ok(sim) => sim,
        Err(stop) => {
            return MatchOutcome {
                exit_code: BotExitCode::AssetOrModeError,
                reason: format!("failed to load Myth III map: {stop}"),
                out_of_sync: 0,
                film: None,
                stay_for_next: false,
            };
        }
    };

    let bot_ids: Vec<u8> = seats.iter().filter_map(|s| s.net_id).collect();
    let plugin_paths: Vec<PathBuf> = if plugin_names.is_empty() {
        Vec::new()
    } else {
        let base_len = mandrake_tag::m3::m3_tag_files(game_dir).len();
        mandrake_tag::m3::m3_tag_files_with_plugins(game_dir, &plugin_names)
            .paths
            .into_iter()
            .skip(base_len)
            .collect()
    };
    let overrides = resolve_bot_overrides(
        game_dir,
        game.mesh_tag_id,
        &plugin_paths,
        config.bot_params.as_deref(),
        config.bot_policy.as_deref(),
    );
    let mut bot_roster = BotMatchRoster::from_world_view_with_overrides(
        &M3WorldView::new(&sim),
        game.initial_seed,
        &bot_ids,
        GameKind::Myth3,
        config.difficulty,
        &overrides,
    );

    let mut primary = seats.remove(0);
    let local_id = i16::from(primary.net_id.unwrap_or(1));
    let mut m3_net = M3NetGame::new(local_id, 0);
    let mut core = NetLoop::new(
        primary.endpoint,
        Box::new(move || clock.elapsed()),
        "bot-m3",
    );
    core.map_loaded();

    let mut polls_clock = PollClock::new(core.elapsed());
    let mut next_bot_tick = 0u32;
    let mut film_path = None;
    let mut written = false;

    loop {
        let begun = Instant::now();
        let polls = if core.started && !written {
            polls_clock.polls(core.elapsed())
        } else {
            0
        };
        let tick_before = sim.tick;
        let mut seen_news: Option<NetNews> = None;
        if polls > 0 {
            let tick = sim.tick;
            if let Err(stop) =
                m3_net.frame(&mut sim, polls.min(i16::MAX as u32) as i16, false, |q| {
                    let mut inc = M3Incoming { net: q, tick };
                    let (news, _) = core.poll_events(Some(&mut inc), |_| {});
                    core.end_poll(Some(&mut inc));
                    core.send_outgoing(&mut inc, Vec::new(), |_| {});
                    seen_news = Some(news);
                })
            {
                core.endpoint.leave();
                leave_all(seats);
                return MatchOutcome {
                    exit_code: BotExitCode::RuntimeError,
                    reason: format!("Myth III sim stopped at tick {}: {stop}", sim.tick),
                    out_of_sync: m3_net.out_of_sync.len(),
                    film: film_path,
                    stay_for_next: false,
                };
            }
        }
        let news = match seen_news {
            Some(n) => n,
            None => {
                let tick = sim.tick;
                let mut inc = M3Incoming {
                    net: &mut m3_net,
                    tick,
                };
                let (n, _) = core.poll_events(Some(&mut inc), |_| {});
                core.end_poll(Some(&mut inc));
                core.send_outgoing(&mut inc, Vec::new(), |_| {});
                n
            }
        };

        if news.host_lost {
            if !seats.is_empty() {
                let promoted = seats.remove(0);
                core.endpoint.leave();
                primary = promoted;
                core.endpoint = primary.endpoint;
                core.host_lost = false;
                core.answer_barriers();
            } else {
                core.endpoint.leave();
                return MatchOutcome {
                    exit_code: BotExitCode::Ok,
                    reason: "host closed connection during Myth III match".to_owned(),
                    out_of_sync: m3_net.out_of_sync.len(),
                    film: film_path,
                    stay_for_next: false,
                };
            }
        }

        poll_secondary_seats_slice(seats, core.now_ms(), true, core.is_over());

        if news.started || sim.tick != tick_before {
            if news.started {
                info!("bot-client: Myth III match started");
                polls_clock = PollClock::new(core.elapsed());
            }
            if core.started && !sim.game_over() && sim.tick >= next_bot_tick {
                next_bot_tick = sim.tick + 1;
                let view = M3WorldView::new(&sim);
                let cmds = bot_roster.tick_view_wire(&view, &view);
                send_bot_commands_to_seats(primary.net_id, &mut core.endpoint, seats, cmds);
            }
        }

        if sim.game_over() && !written {
            written = true;
            if config.films_dir.is_some() {
                let ran: Vec<CommandPacket> = m3_net
                    .recorded
                    .iter()
                    .filter(|c| c.tick < sim.tick)
                    .cloned()
                    .collect();
                if let Ok(bytes) =
                    crate::m3_game::film(&game, &format!("Bot Game {game_num}"), sim.tick, &ran)
                {
                    film_path =
                        save_bot_film(config.films_dir.as_deref(), game_num, "m3rec", &bytes);
                }
            }
            core.map_over();
        }

        if core.ended || (written && core.end_given_up()) {
            let oos = m3_net.out_of_sync.len();
            primary.endpoint = core.endpoint;
            primary.reset_for_lobby();
            for seat in seats.iter_mut() {
                seat.reset_for_lobby();
            }
            seats.insert(0, primary);
            return MatchOutcome {
                exit_code: if oos > 0 {
                    BotExitCode::RuntimeError
                } else {
                    BotExitCode::Ok
                },
                reason: if oos > 0 {
                    format!("Myth III match finished with {oos} out-of-sync")
                } else {
                    format!("Myth III match finished at tick {}", sim.tick)
                },
                out_of_sync: oos,
                film: film_path,
                stay_for_next: oos == 0,
            };
        }

        if let Some(rest) = FRAME.checked_sub(begun.elapsed()) {
            core.endpoint.wait(rest);
        }
    }
}

pub fn run(config: BotClientConfig) -> BotOutcome {
    if !(1..=MAX_BOT_SEATS).contains(&config.count) {
        return BotOutcome::new(
            BotExitCode::ConfigError,
            format!("invalid bot count {}", config.count),
            0,
            0,
            Vec::new(),
        );
    }

    let prepared_dir = match prepare_game_dir(
        config.game_kind,
        config.data_dir.as_deref(),
        config.plugins_dir.as_deref(),
        config.validate_assets,
    ) {
        Ok(dir) => dir,
        Err(err) => {
            return BotOutcome::new(BotExitCode::ConfigError, err, 0, 0, Vec::new());
        }
    };

    // Each account stays logged in to the room while the bot plays (RoomPresence).
    let mut presences: Vec<RoomPresence> = Vec::new();
    let target_addr = if let Some(lookup) = &config.metaserver {
        for seat in 0..lookup.presences_for(config.count) {
            match RoomPresence::start(config.game_kind, lookup, lookup.login_for(seat), seat == 0) {
                Ok(p) => presences.push(p),
                Err(err) => {
                    return BotOutcome::new(BotExitCode::NetworkError, err, 0, 0, Vec::new());
                }
            }
        }
        presences[0]
            .target()
            .expect("the first presence finds the game")
    } else if let Some(target) = &config.target {
        match resolve_socket_addr(target) {
            Ok(addr) => addr,
            Err(err) => {
                return BotOutcome::new(BotExitCode::NetworkError, err, 0, 0, Vec::new());
            }
        }
    } else {
        return BotOutcome::new(
            BotExitCode::ConfigError,
            "missing target host:port or --metaserver",
            0,
            0,
            Vec::new(),
        );
    };

    let seat_user_ids: Vec<u32> = (0..config.count)
        .map(|seat| {
            if config.user_id != 0 {
                return config.user_id;
            }
            presences
                .get(seat)
                .or(presences.first())
                .and_then(RoomPresence::user_id)
                .unwrap_or(0)
        })
        .collect();

    let clock = Instant::now();
    let primary = match BotSeat::connect(&config, target_addr, 0, seat_user_ids[0], 0) {
        Ok(seat) => seat,
        Err(err) => {
            return BotOutcome::new(
                BotExitCode::NetworkError,
                format!("connect {target_addr}: {err}"),
                0,
                0,
                Vec::new(),
            );
        }
    };

    let mut seats = vec![primary];
    let mut secondaries_spawned = false;
    let mut games_played = 0u32;
    let mut total_oos = 0usize;
    let mut films = Vec::new();

    let lobby_ctx = LobbyContext {
        config: &config,
        game_dir: prepared_dir.path(),
        addr: target_addr,
        seat_user_ids: &seat_user_ids,
        clock,
    };

    loop {
        match run_lobby(
            &lobby_ctx,
            &mut seats,
            &mut secondaries_spawned,
            games_played,
            &films,
        ) {
            LobbyStepResult::Exit(outcome) => return outcome,
            LobbyStepResult::Start { vets } => {
                let next_game_num = games_played + 1;
                for p in &presences {
                    p.set_in_game(true);
                }
                let match_outcome = match config.game_kind {
                    GameKind::Myth2 => play_myth2(
                        &config,
                        prepared_dir.path(),
                        clock,
                        &mut seats,
                        vets,
                        next_game_num,
                    ),
                    GameKind::Tfl => play_tfl(
                        &config,
                        prepared_dir.path(),
                        clock,
                        &mut seats,
                        vets,
                        next_game_num,
                    ),
                    GameKind::Myth3 => play_m3(
                        &config,
                        prepared_dir.path(),
                        clock,
                        &mut seats,
                        next_game_num,
                    ),
                };
                for p in &presences {
                    p.set_in_game(false);
                    if !p.is_connected() {
                        warn!(
                            "bot-client: an account lost its metaserver room; its seat's result won't be recorded"
                        );
                    }
                }
                if let Some(f) = match_outcome.film {
                    films.push(f);
                }
                total_oos += match_outcome.out_of_sync;
                if match_outcome.exit_code != BotExitCode::Ok {
                    leave_all(&mut seats);
                    return BotOutcome::new(
                        match_outcome.exit_code,
                        match_outcome.reason,
                        games_played,
                        total_oos,
                        films,
                    );
                }
                games_played += 1;
                if !match_outcome.stay_for_next
                    || (config.max_games > 0 && games_played >= config.max_games)
                {
                    leave_all(&mut seats);
                    return BotOutcome::new(
                        BotExitCode::Ok,
                        match_outcome.reason,
                        games_played,
                        total_oos,
                        films,
                    );
                }
            }
        }
    }
}

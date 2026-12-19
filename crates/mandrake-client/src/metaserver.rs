use std::collections::BTreeMap;
use std::path::Path;

use mandrake_common::FourCC;
use mandrake_net::metaserver::client::MetaserverEvent;
use mandrake_net::metaserver::wire::{DEFAULT_LOGIN_PORT, GamePlayerTeams, GameScorePacket};
use mandrake_rec::writer::NewGameData;
use mandrake_session::metaserver::{
    DEFAULT_METASERVER_HOST, DEFAULT_METASERVER_PLUGIN, DEFAULT_SERVER_LABEL, MetaserverConfig,
    MetaserverPlugin, MetaserverRequest, MetaserverSessionEvent, MetaserverSettings,
    MetaserverStartupAction, MetaserverStartupTarget, parse_host_port,
};
pub use mandrake_session::metaserver_scoring::{
    MetaserverRecordingStream, RECORDING_COMMAND_CHUNK_SIZE, RECORDING_HEADER_CHUNK_SIZE,
    player_records_from_new_game,
};
use mandrake_session::metaserver_scoring::{
    Myth2RawPlayer, Myth2RawPlayerRanking, Myth2RawTeam, Myth2RawTeamRanking, Myth2ScoreInput,
    build_myth2_game_player_teams, build_myth2_game_score_packet,
};
use mandrake_session::{MetaserverAction, Session, Text};
use mandrake_sim::Simulation;
use mandrake_tag::TagLookup;
use mandrake_tag::tag_files::{dialog_tag_files_with_metaserver, metaserver_plugins};

pub const INMS: FourCC = FourCC(*b"inms");
pub const INMS_HOST_INDEX: usize = 11;
pub const INMS_ROOM_NAMES_BASE: usize = 39;
pub const DEFAULT_WEB_METASERVER_PATH: &str = "/metaserver-ws";
const MAX_HTTP_URL_LEN: usize = 2048;
const MAX_METASERVER_READ_BYTES_PER_POLL: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebOrigin {
    pub is_https: bool,
    pub host: String,
}

impl WebOrigin {
    pub fn from_location(protocol: &str, host: &str) -> Self {
        Self {
            is_https: protocol.trim().eq_ignore_ascii_case("https:"),
            host: host.trim().to_owned(),
        }
    }

    pub fn ws_scheme(&self) -> &'static str {
        if self.is_https { "wss" } else { "ws" }
    }
}

pub fn default_metaserver_game_name(net: &mandrake_session::net::NetSettings) -> Text {
    let name = net.name_text().to_plain_utf8();
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Text::default();
    }
    let mut bytes = mandrake_common::mac_roman::encode(&format!("{trimmed}'s Game"));
    bytes.truncate(31);
    Text(bytes)
}

pub fn web_direct_server(metaserver_host: Option<&str>, site_address: &str) -> Option<Text> {
    if metaserver_host.is_some_and(|h| !h.trim().is_empty()) {
        return None;
    }
    Some(Text(site_address.as_bytes().to_vec()))
}

pub fn web_direct_server_for_room(
    metaserver_host: Option<&str>,
    site_address: &str,
    room: Option<&str>,
) -> Option<Text> {
    if let Some(room) = room.and_then(|r| mandrake_conf::validate_room_code(r.trim()).ok()) {
        return Some(Text(format!("/?room={room}").into_bytes()));
    }
    web_direct_server(metaserver_host, site_address)
}

pub fn web_bridge_spec_from_host_port(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.is_empty()
        || trimmed.contains("://")
        || trimmed.starts_with('/')
        || trimmed.contains('/')
        || trimmed.contains(':')
        || port == 0
        || port == DEFAULT_LOGIN_PORT
    {
        return trimmed.to_owned();
    }
    format!("{trimmed}:{port}")
}

fn has_control_or_whitespace(s: &str) -> bool {
    s.bytes()
        .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
}

fn is_valid_authority(authority: &str) -> bool {
    if authority.is_empty()
        || has_control_or_whitespace(authority)
        || authority
            .bytes()
            .any(|b| matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@'))
    {
        return false;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if addr.is_empty() {
            return false;
        }
        if after.is_empty() {
            return true;
        }
        return after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .is_some_and(|p| p != 0);
    }
    if let Some((host, port)) = authority.split_once(':') {
        return !host.is_empty()
            && !port.contains(':')
            && port.parse::<u16>().is_ok_and(|p| p != 0);
    }
    true
}

fn normalize_bridge_path(raw_path: &str) -> Result<String, String> {
    if has_control_or_whitespace(raw_path)
        || raw_path.bytes().any(|b| matches!(b, b'?' | b'#' | b'\\'))
    {
        return Err(format!("Invalid metaserver bridge path: {raw_path}"));
    }
    let trimmed = raw_path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(DEFAULT_WEB_METASERVER_PATH.to_owned());
    }
    if !trimmed.starts_with('/') {
        return Err(format!("Invalid metaserver bridge path: {raw_path}"));
    }
    if trimmed.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(format!("Invalid metaserver bridge path: {raw_path}"));
    }
    Ok(trimmed.to_owned())
}

pub fn normalize_web_bridge_base(spec: &str, origin: Option<&WebOrigin>) -> Result<String, String> {
    let raw = spec.trim();
    if raw.is_empty() {
        return Err("Metaserver bridge address is not configured.".to_owned());
    }
    if has_control_or_whitespace(raw) || raw.contains('?') || raw.contains('#') {
        return Err(format!("Invalid metaserver bridge address: {raw}"));
    }

    if let Some((scheme_raw, rest)) = raw.split_once("://") {
        let scheme = match scheme_raw.to_ascii_lowercase().as_str() {
            "ws" | "http" => "ws",
            "wss" | "https" => "wss",
            _ => {
                return Err(format!(
                    "Unsupported metaserver bridge scheme: {scheme_raw}"
                ));
            }
        };
        let (authority, path_raw) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if !is_valid_authority(authority) {
            return Err(format!("Invalid metaserver bridge host: {raw}"));
        }
        let path = normalize_bridge_path(path_raw)?;
        return Ok(format!("{scheme}://{authority}{path}"));
    }

    if raw.starts_with('/') {
        if raw.starts_with("//") {
            return Err(format!("Invalid relative metaserver bridge path: {raw}"));
        }
        let origin = origin
            .filter(|o| !o.host.trim().is_empty())
            .ok_or_else(|| {
                format!("Relative metaserver bridge path requires a page origin: {raw}")
            })?;
        let host = origin.host.trim();
        if !is_valid_authority(host) {
            return Err(format!("Invalid page origin host: {host}"));
        }
        let path = normalize_bridge_path(raw)?;
        return Ok(format!("{}://{host}{path}", origin.ws_scheme()));
    }

    let (authority, path_raw) = match raw.find('/') {
        Some(idx) => (&raw[..idx], &raw[idx..]),
        None => (raw, ""),
    };
    if !is_valid_authority(authority) {
        return Err(format!("Invalid metaserver bridge host: {raw}"));
    }
    let path = normalize_bridge_path(path_raw)?;
    let scheme = origin.map_or("ws", WebOrigin::ws_scheme);
    Ok(format!("{scheme}://{authority}{path}"))
}

pub fn web_bridge_login_url(base_spec: &str, origin: Option<&WebOrigin>) -> Result<String, String> {
    let base = normalize_web_bridge_base(base_spec, origin)?;
    Ok(format!("{base}/login"))
}

pub fn web_bridge_room_url(
    base_spec: &str,
    origin: Option<&WebOrigin>,
    room_id: i16,
) -> Result<String, String> {
    let base = normalize_web_bridge_base(base_spec, origin)?;
    Ok(format!("{base}/room/{room_id}"))
}

fn percent_encode_query_value(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[(b >> 4) as usize]));
            out.push(char::from(HEX[(b & 0x0f) as usize]));
        }
    }
    out
}

pub fn web_bridge_game_url(
    base_spec: &str,
    origin: Option<&WebOrigin>,
    target: &str,
) -> Result<String, String> {
    let base = normalize_web_bridge_base(base_spec, origin)?;
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("Metaserver game target is empty.".to_owned());
    }
    let encoded = percent_encode_query_value(trimmed);
    Ok(format!("{base}/game?target={encoded}"))
}

const MAX_INMS_ROOM_NAMES: usize = 128;

pub fn parse_inms_host(lines: &[Vec<u8>]) -> Option<(String, u16)> {
    let raw = lines.get(INMS_HOST_INDEX)?;
    let text = String::from_utf8_lossy(raw);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (host, port) = parse_host_port(trimmed, DEFAULT_LOGIN_PORT);
    if host.is_empty() {
        None
    } else {
        Some((host, port))
    }
}

pub fn extract_inms_room_names(lines: &[Vec<u8>]) -> BTreeMap<i16, Text> {
    let mut names = BTreeMap::new();
    let end = lines
        .len()
        .min(INMS_ROOM_NAMES_BASE.saturating_add(MAX_INMS_ROOM_NAMES));
    for (idx, line) in lines
        .iter()
        .enumerate()
        .take(end)
        .skip(INMS_ROOM_NAMES_BASE)
    {
        if !line.is_empty() {
            let room_id = (idx - INMS_ROOM_NAMES_BASE) as i16;
            names.insert(room_id, Text(line.clone()));
        }
    }
    names
}

pub fn read_inms_strings(game_dir: &Path, metaserver_plugin: Option<&str>) -> Vec<Vec<u8>> {
    let files = dialog_tag_files_with_metaserver(game_dir, None, metaserver_plugin);
    let lookup = TagLookup::open(&files);
    lookup
        .get(FourCC(*b"stli"), INMS)
        .map(|raw| crate::unit_info::string_list(&raw))
        .unwrap_or_default()
}

pub fn discover_installed_plugins(game_dir: &Path) -> Vec<MetaserverPlugin> {
    metaserver_plugins(game_dir)
        .into_iter()
        .map(|name| {
            let lines = read_inms_strings(game_dir, Some(&name));
            let (host, port) =
                parse_inms_host(&lines).unwrap_or_else(|| (String::new(), DEFAULT_LOGIN_PORT));
            MetaserverPlugin { name, host, port }
        })
        .collect()
}

pub fn resolve_startup_plugin(
    game_dir: &Path,
    cli_plugin: Option<&str>,
    saved: &MetaserverSettings,
) -> Option<String> {
    if let Some(plugin) = cli_plugin.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(plugin.to_owned());
    }
    let saved_name = saved.plugin.trim();
    if saved_name.is_empty() || saved_name.eq_ignore_ascii_case(DEFAULT_SERVER_LABEL) {
        return None;
    }
    let installed = metaserver_plugins(game_dir);
    installed
        .into_iter()
        .find(|p| p.eq_ignore_ascii_case(saved_name))
}

pub fn discover_metaserver_config(
    game_dir: &Path,
    mut settings: MetaserverSettings,
    active_plugin: Option<String>,
    cli_host_override: Option<&str>,
) -> MetaserverConfig {
    if let Some(cli_host) = cli_host_override.map(str::trim).filter(|s| !s.is_empty()) {
        settings.host_override = Some(cli_host.to_owned());
    }
    let installed_plugins = discover_installed_plugins(game_dir);
    let lines = read_inms_strings(game_dir, active_plugin.as_deref());
    let (default_host, default_port) = if active_plugin.is_some() {
        parse_inms_host(&lines)
            .unwrap_or_else(|| (DEFAULT_METASERVER_HOST.to_owned(), DEFAULT_LOGIN_PORT))
    } else {
        (DEFAULT_METASERVER_HOST.to_owned(), DEFAULT_LOGIN_PORT)
    };
    let room_names = extract_inms_room_names(&lines);
    MetaserverConfig {
        settings,
        installed_plugins,
        active_plugin,
        default_host,
        default_port,
        room_names,
    }
}

pub fn compute_foundation_checksum(game_dir: &Path, metaserver_plugin: Option<&str>) -> u32 {
    mandrake_tag::tagset::foundation_checksum_with_metaserver(game_dir, metaserver_plugin)
        .ok()
        .flatten()
        .unwrap_or(0)
}

pub fn validate_http_url(raw: &Text) -> Result<String, String> {
    if raw.0.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return Err("refusing to open URL containing control characters".to_owned());
    }
    let text = String::from_utf8_lossy(&raw.0);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("refusing to open empty URL".to_owned());
    }
    if trimmed.len() > MAX_HTTP_URL_LEN {
        return Err(format!(
            "refusing to open URL exceeding {MAX_HTTP_URL_LEN} bytes"
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "refusing to open URL containing whitespace or control characters: {trimmed}"
        ));
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| format!("refusing to open non-HTTP URL: {trimmed}"))?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let host = if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((addr, after_close)) = after_open.split_once(']') else {
            return Err(format!("refusing to open URL with invalid host: {trimmed}"));
        };
        if !after_close.is_empty() && !after_close.starts_with(':') {
            return Err(format!("refusing to open URL with invalid host: {trimmed}"));
        }
        addr
    } else {
        host_port.split_once(':').map_or(host_port, |(h, _)| h)
    };
    if host.is_empty() {
        return Err(format!("refusing to open URL with empty host: {trimmed}"));
    }
    Ok(trimmed.to_owned())
}

pub fn open_url(raw: &Text) -> Result<(), String> {
    let url = validate_http_url(raw)?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        mandrake_common::desktop::open_in_os(Path::new(&url))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let window = web_sys::window().ok_or_else(|| "browser window is unavailable".to_owned())?;
        window
            .open_with_url_and_target_and_features(&url, "_blank", "noopener,noreferrer")
            .map(|_| ())
            .map_err(|e| format!("failed to open URL: {e:?}"))
    }
}

fn myth2_raw_players_from_sim(sim: &Simulation) -> Vec<Myth2RawPlayer> {
    sim.engine
        .players
        .players
        .iter()
        .map(|pl| Myth2RawPlayer {
            id: pl.id,
            team: pl.team,
            active_team: pl.field_0b,
            observer_flag: pl.field_09,
            flags: pl.flags,
        })
        .collect()
}

pub fn metaserver_game_player_teams_from_sim(
    game_id: u32,
    sim: &Simulation,
    game: Option<&NewGameData>,
) -> GamePlayerTeams {
    let players = myth2_raw_players_from_sim(sim);
    build_myth2_game_player_teams(game_id, &players, game)
}

pub fn metaserver_game_score_from_sim(
    game_id: u32,
    sim: &Simulation,
    game: Option<&NewGameData>,
    host_user_id: u32,
) -> GameScorePacket {
    let players = myth2_raw_players_from_sim(sim);
    let view = sim.statistics();
    let (rebuilds, teams, team_rankings, player_rankings) = match view.as_ref() {
        Some(v) => (
            v.statistics.rebuilds,
            v.players
                .teams
                .iter()
                .map(|t| Myth2RawTeam {
                    flags: t.flags,
                    players: t.players,
                    captain_player: t.player,
                })
                .collect::<Vec<_>>(),
            v.statistics
                .team_rankings
                .iter()
                .map(|tr| Myth2RawTeamRanking {
                    team: tr.team,
                    rank: tr.rank,
                })
                .collect::<Vec<_>>(),
            v.statistics
                .player_rankings
                .iter()
                .map(|pr| Myth2RawPlayerRanking {
                    player: pr.player,
                    kills: pr.kills,
                    losses: pr.losses,
                    damage_dealt: pr.damage_dealt,
                    damage_taken: pr.damage_taken,
                })
                .collect::<Vec<_>>(),
        ),
        None => (0, Vec::new(), Vec::new(), Vec::new()),
    };
    let input = Myth2ScoreInput {
        game_type: sim.engine.game_type,
        game_options: sim.engine.game_options,
        end_code: sim.engine.game.end_code,
        current_tick: sim.current_tick,
        has_statistics: view.is_some(),
        statistics_rebuilds: rebuilds,
        players: &players,
        teams: &teams,
        team_rankings: &team_rankings,
        player_rankings: &player_rankings,
    };
    build_myth2_game_score_packet(game_id, &input, game, host_user_id)
}

pub fn normalize_cli_host_override(cli_host: Option<&str>) -> Option<String> {
    cli_host
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn build_metaserver_startup_target(
    args: &crate::args::Args,
    default_game_name: Text,
    default_port: u16,
) -> Option<MetaserverStartupTarget> {
    if !args.metaserver_startup_requested() {
        return None;
    }
    let action = if args.metaserver_host_game {
        let name = if default_game_name.0.is_empty() {
            Text(b"Metaserver Game".to_vec())
        } else {
            default_game_name
        };
        let password = args
            .net_password
            .as_deref()
            .filter(|s| !s.is_empty())
            .map_or_else(Text::default, |s| {
                Text(mandrake_common::mac_roman::encode(s))
            });
        let port = if default_port == 0 {
            mandrake_session::net::DEFAULT_PORT
        } else {
            default_port
        };
        MetaserverStartupAction::HostGame {
            name,
            password,
            port,
            autohost: false,
        }
    } else if args.metaserver_join_host.is_some() || args.metaserver_join_game.is_some() {
        let game_name = args
            .metaserver_join_game
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Text(mandrake_common::mac_roman::encode(s)));
        MetaserverStartupAction::JoinGame {
            host_user_id: args.metaserver_join_host,
            game_name,
        }
    } else {
        MetaserverStartupAction::EnterRoomOnly
    };
    Some(MetaserverStartupTarget {
        room_id: args.metaserver_room,
        action,
    })
}

pub fn resolve_shared_m2_metaserver_host(
    m2_ms: &MetaserverSettings,
    m2_game_dir: Option<&Path>,
) -> String {
    if let Some(ref spec) = m2_ms.host_override {
        let trimmed = spec.trim();
        if !trimmed.is_empty() {
            return parse_host_port(trimmed, DEFAULT_LOGIN_PORT).0;
        }
    }
    let plugin = m2_ms.plugin.trim();
    if plugin.is_empty() || plugin.eq_ignore_ascii_case(DEFAULT_SERVER_LABEL) {
        return DEFAULT_METASERVER_HOST.to_owned();
    }
    if let Some(dir) = m2_game_dir
        && let Some((host, _)) = parse_inms_host(&read_inms_strings(dir, Some(plugin)))
    {
        return host;
    }
    if plugin.eq_ignore_ascii_case(DEFAULT_METASERVER_PLUGIN) {
        return DEFAULT_METASERVER_HOST.to_owned();
    }
    String::new()
}

pub fn resolve_startup_connect_action(
    args: &crate::args::Args,
    active_ms: &MetaserverSettings,
    active_host: &str,
    shared_m2_ms: Option<(&MetaserverSettings, &str)>,
) -> Option<MetaserverAction> {
    if !args.metaserver_startup_requested() {
        return None;
    }
    if args.metaserver_guest {
        return Some(MetaserverAction::ConnectTransient {
            login: Text::default(),
            password: Text::default(),
            guest: true,
            update_appearance: false,
        });
    }
    if !active_ms.login.0.is_empty()
        && active_ms.save_password
        && !active_ms.encoded_password.is_empty()
    {
        let pw = active_ms.password_plaintext();
        if !pw.is_empty() {
            return Some(MetaserverAction::ConnectTransient {
                login: active_ms.login.clone(),
                password: Text(pw),
                guest: false,
                update_appearance: active_ms.update_appearance,
            });
        }
    }
    if active_ms.login.0.is_empty()
        && let Some((m2_ms, m2_host)) = shared_m2_ms
        && !m2_ms.login.0.is_empty()
        && m2_ms.save_password
        && !m2_ms.encoded_password.is_empty()
        && !active_host.trim().is_empty()
        && active_host.trim().eq_ignore_ascii_case(m2_host.trim())
    {
        let pw = m2_ms.password_plaintext();
        if !pw.is_empty() {
            return Some(MetaserverAction::ConnectTransient {
                login: m2_ms.login.clone(),
                password: Text(pw),
                guest: false,
                update_appearance: active_ms.update_appearance,
            });
        }
    }
    None
}

pub fn note_metaserver_action_for_cli_override(
    action: &MetaserverAction,
    cli_host_override: &mut Option<String>,
) {
    if matches!(action, MetaserverAction::SetHostOverride(_)) {
        *cli_host_override = None;
    }
}

pub fn resolve_metaserver_settings_for_disk_save(
    mut ms: MetaserverSettings,
    disk_host_override: &mut Option<String>,
    cli_host_override: &mut Option<String>,
) -> MetaserverSettings {
    if cli_host_override.is_some() && ms.host_override == *cli_host_override {
        ms.host_override = disk_host_override.clone();
    } else {
        *disk_host_override = ms.host_override.clone();
        *cli_host_override = None;
    }
    ms
}

pub fn update_metaserver_user_id(user_id_slot: &mut u32, event: &MetaserverSessionEvent) {
    if let MetaserverSessionEvent::Wire(
        MetaserverEvent::LoggedIn { user_id, .. } | MetaserverEvent::RoomEntered { user_id, .. },
    ) = event
        && *user_id != 0
    {
        *user_id_slot = *user_id;
    }
}

pub fn report_metaserver_score_once(
    session: &mut Session,
    score_reported_for_match: &mut bool,
    is_host: bool,
    build_score: impl FnOnce() -> GameScorePacket,
) -> bool {
    if *score_reported_for_match || !is_host || !session.active_game_is_metaserver() {
        return false;
    }
    *score_reported_for_match = true;
    session.metaserver_event(MetaserverSessionEvent::GameScoringReport(Box::new(
        build_score(),
    )));
    true
}

#[allow(clippy::too_many_arguments)]
pub fn report_myth2_metaserver_map_over(
    session: &mut Session,
    score_reported_for_match: &mut bool,
    recording_stream: &mut MetaserverRecordingStream,
    is_host: bool,
    game_id: u32,
    user_id: u32,
    sim: &Simulation,
    game: Option<&NewGameData>,
) -> bool {
    if !report_metaserver_score_once(session, score_reported_for_match, is_host, || {
        metaserver_game_score_from_sim(game_id, sim, game, user_id)
    }) {
        return false;
    }
    if recording_stream.is_active() {
        let cmds = sim.recorded_commands.as_deref().unwrap_or_default();
        let (final_chunks, ended_tick) = recording_stream.finish(cmds, sim.current_tick);
        for chunk in final_chunks {
            session.metaserver_event(MetaserverSessionEvent::RecordingCommandChunk(chunk));
        }
        if let Some(final_tick) = ended_tick {
            session.metaserver_event(MetaserverSessionEvent::RecordingEnded { final_tick });
        }
    }
    true
}

pub enum ShellMetaserverRequest {
    SwitchPlugin(Option<String>),
    SaveSettings(MetaserverSettings),
    #[cfg(not(target_arch = "wasm32"))]
    ProxyConnect {
        host: String,
        port: u16,
        allow_private: bool,
    },
}

pub struct MetaserverDrainState<'a> {
    pub conn: &'a mut MetaserverConnection,
    pub active_game_id: &'a mut u32,
    pub user_id: &'a mut u32,
    pub score_reported_for_match: &'a mut bool,
    pub recording_stream: Option<&'a mut MetaserverRecordingStream>,
    pub log_prefix: &'static str,
}

pub fn dispatch_common_metaserver_request(
    state: MetaserverDrainState<'_>,
    req: MetaserverRequest,
) -> Option<ShellMetaserverRequest> {
    match req {
        MetaserverRequest::SwitchPlugin(chosen) => {
            Some(ShellMetaserverRequest::SwitchPlugin(chosen))
        }
        MetaserverRequest::SaveSettings(ms) => Some(ShellMetaserverRequest::SaveSettings(ms)),
        MetaserverRequest::OpenUrl(url) => {
            if let Err(err) = open_url(&url) {
                tracing::warn!("{}: {err}", state.log_prefix);
            }
            None
        }
        MetaserverRequest::HostProxyConnect(proxy) => {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let host =
                    String::from_utf8_lossy(mandrake_net::player_data::until_nul(&proxy.host))
                        .trim()
                        .to_owned();
                Some(ShellMetaserverRequest::ProxyConnect {
                    host,
                    port: proxy.port,
                    allow_private: state.conn.allows_private_proxy_connect(),
                })
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = proxy;
                None
            }
        }
        MetaserverRequest::ConfigureGameTransport { .. } => None,
        MetaserverRequest::SetRecordingStream(enabled) => {
            if let Some(stream) = state.recording_stream {
                stream.set_active(enabled);
                let _ = state
                    .conn
                    .send_request(MetaserverRequest::SetRecordingStream(enabled));
            }
            None
        }
        req @ (MetaserverRequest::SendRecordingHeader(_)
        | MetaserverRequest::SendRecordingCommand(_)
        | MetaserverRequest::SendRecordingEnd { .. }) => {
            if state.recording_stream.is_some() {
                let _ = state.conn.send_request(req);
            }
            None
        }
        MetaserverRequest::SendStartGame {
            game_id,
            time_limit_secs,
        } => {
            if game_id != 0 {
                *state.active_game_id = game_id;
            }
            let _ = state.conn.send_request(MetaserverRequest::SendStartGame {
                game_id,
                time_limit_secs,
            });
            None
        }
        MetaserverRequest::SendGamePlayerList {
            game_id,
            player_ids,
        } => {
            if game_id != 0 {
                *state.active_game_id = game_id;
            }
            let _ = state
                .conn
                .send_request(MetaserverRequest::SendGamePlayerList {
                    game_id,
                    player_ids,
                });
            None
        }
        MetaserverRequest::SyncGameRemove => {
            *state.active_game_id = 0;
            *state.score_reported_for_match = false;
            if let Some(stream) = state.recording_stream {
                stream.set_active(false);
            }
            let _ = state.conn.send_request(MetaserverRequest::SyncGameRemove);
            None
        }
        MetaserverRequest::Disconnect => {
            *state.active_game_id = 0;
            *state.user_id = 0;
            *state.score_reported_for_match = false;
            if let Some(stream) = state.recording_stream {
                stream.set_active(false);
            }
            let _ = state.conn.send_request(MetaserverRequest::Disconnect);
            None
        }
        other => {
            let _ = state.conn.send_request(other);
            None
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::io::{self, Read, Write};
    use std::net::{Shutdown, TcpStream, ToSocketAddrs};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use super::MAX_METASERVER_READ_BYTES_PER_POLL;

    use mandrake_net::metaserver::client::{
        ClientPhase, LoginConfig, MetaserverClient, MetaserverEvent, RoomTarget,
    };
    use mandrake_net::metaserver::wire::{
        ChatPacket, GamePlayerTeams, GameScorePacket, MetaserverGameBlob,
    };
    use mandrake_net::transport::Waker;
    use mandrake_session::Text;
    use mandrake_session::metaserver::{MetaserverRequest, MetaserverSessionEvent};

    const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
    const POLL_SLEEP: Duration = Duration::from_millis(10);

    type DialFn = Arc<dyn Fn(&str, u16, &AtomicBool) -> io::Result<TcpStream> + Send + Sync>;

    enum WorkerCommand {
        ConnectLogin {
            host: String,
            port: u16,
            config: LoginConfig,
        },
        ConnectRoom(RoomTarget),
        SendChangeRoom(i16),
        Disconnect,
        SendRoomChat(ChatPacket),
        SendWhisper {
            target_id: u32,
            chat: ChatPacket,
        },
        QueryBuddies,
        QueryOrder,
        UpdateBuddy {
            player_id: u32,
            add: bool,
        },
        SearchPlayers(Vec<u8>),
        QueryPlayerInfo(u32),
        UpdatePlayerInfo {
            city: Vec<u8>,
            state: Vec<u8>,
            country: Vec<u8>,
            quote: Vec<u8>,
        },
        SetInGame(bool),
        SetPlayerMode(u16),
        RequestFullUpdate,
        SyncGameAdd {
            port: u16,
            order_index: u16,
            blob: Box<MetaserverGameBlob>,
        },
        SyncGameUpdate {
            port: u16,
            order_index: u16,
            blob: Box<MetaserverGameBlob>,
        },
        SyncGameRemove,
        ResetScoring,
        SendGamePlayerList {
            game_id: u32,
            player_ids: Vec<u32>,
        },
        SendGamePlayerTeams(GamePlayerTeams),
        SendStartGame {
            time_limit_secs: i32,
        },
        SendGameScore(Box<GameScorePacket>),
        SetRecordingStream(bool),
        SendRecordingHeader(Vec<u8>),
        SendRecordingCommand(Vec<u8>),
        SendRecordingEnd {
            final_tick: u32,
        },
        Shutdown,
    }

    pub struct MetaserverConnection {
        cmd_tx: mpsc::Sender<WorkerCommand>,
        evt_rx: mpsc::Receiver<MetaserverSessionEvent>,
        waker: Arc<Mutex<Option<Waker>>>,
        shutdown: Arc<AtomicBool>,
        peer_is_private: Arc<AtomicBool>,
        active_proxy_dials: Arc<AtomicUsize>,
        handle: Option<JoinHandle<()>>,
        active: bool,
    }

    impl Default for MetaserverConnection {
        fn default() -> Self {
            Self::new()
        }
    }

    impl MetaserverConnection {
        pub fn new() -> Self {
            Self::with_dialer(Arc::new(connect_tcp))
        }

        fn with_dialer(dial: DialFn) -> Self {
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let (evt_tx, evt_rx) = mpsc::channel();
            let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
            let worker_waker = waker.clone();
            let shutdown = Arc::new(AtomicBool::new(false));
            let worker_shutdown = shutdown.clone();
            let peer_is_private = Arc::new(AtomicBool::new(false));
            let worker_peer_is_private = peer_is_private.clone();
            let handle = thread::Builder::new()
                .name("m2-metaserver".to_owned())
                .spawn(move || {
                    worker_loop(
                        cmd_rx,
                        evt_tx,
                        worker_waker,
                        worker_shutdown,
                        worker_peer_is_private,
                        dial,
                    )
                })
                .ok();
            Self {
                cmd_tx,
                evt_rx,
                waker,
                shutdown,
                peer_is_private,
                active_proxy_dials: Arc::new(AtomicUsize::new(0)),
                handle,
                active: false,
            }
        }

        pub fn is_active(&self) -> bool {
            self.active
        }

        pub(crate) fn allows_private_proxy_connect(&self) -> bool {
            self.peer_is_private.load(Ordering::Acquire)
        }

        pub(crate) fn proxy_dial_counter(&self) -> &Arc<AtomicUsize> {
            &self.active_proxy_dials
        }

        pub fn set_waker(&self, waker: Option<Waker>) {
            let mut slot = self.waker.lock().unwrap_or_else(|e| e.into_inner());
            *slot = waker;
        }

        pub fn send_request(&mut self, request: MetaserverRequest) -> Option<MetaserverRequest> {
            let cmd = match request {
                MetaserverRequest::ConnectLogin { host, port, config } => {
                    self.active = true;
                    WorkerCommand::ConnectLogin { host, port, config }
                }
                MetaserverRequest::ConnectRoom(target) => {
                    self.active = true;
                    WorkerCommand::ConnectRoom(target)
                }
                MetaserverRequest::SendChangeRoom(room_id) => {
                    WorkerCommand::SendChangeRoom(room_id)
                }
                MetaserverRequest::Disconnect => {
                    self.active = false;
                    WorkerCommand::Disconnect
                }
                MetaserverRequest::SendRoomChat(chat) => WorkerCommand::SendRoomChat(chat),
                MetaserverRequest::SendWhisper { target_id, chat } => {
                    WorkerCommand::SendWhisper { target_id, chat }
                }
                MetaserverRequest::QueryBuddies => WorkerCommand::QueryBuddies,
                MetaserverRequest::QueryOrder => WorkerCommand::QueryOrder,
                MetaserverRequest::UpdateBuddy { player_id, add } => {
                    WorkerCommand::UpdateBuddy { player_id, add }
                }
                MetaserverRequest::SearchPlayers(query) => WorkerCommand::SearchPlayers(query.0),
                MetaserverRequest::QueryPlayerInfo(id) => WorkerCommand::QueryPlayerInfo(id),
                MetaserverRequest::UpdatePlayerInfo {
                    city,
                    state,
                    country,
                    quote,
                } => WorkerCommand::UpdatePlayerInfo {
                    city: city.0,
                    state: state.0,
                    country: country.0,
                    quote: quote.0,
                },
                MetaserverRequest::SetInGame(in_game) => WorkerCommand::SetInGame(in_game),
                MetaserverRequest::SetPlayerMode(mode) => WorkerCommand::SetPlayerMode(mode),
                MetaserverRequest::RequestFullUpdate => WorkerCommand::RequestFullUpdate,
                MetaserverRequest::SyncGameAdd {
                    port,
                    order_index,
                    blob,
                } => WorkerCommand::SyncGameAdd {
                    port,
                    order_index,
                    blob,
                },
                MetaserverRequest::SyncGameUpdate {
                    port,
                    order_index,
                    blob,
                } => WorkerCommand::SyncGameUpdate {
                    port,
                    order_index,
                    blob,
                },
                MetaserverRequest::SyncGameRemove => WorkerCommand::SyncGameRemove,
                MetaserverRequest::ResetScoring => WorkerCommand::ResetScoring,
                MetaserverRequest::SendGamePlayerList {
                    game_id,
                    player_ids,
                } => WorkerCommand::SendGamePlayerList {
                    game_id,
                    player_ids,
                },
                MetaserverRequest::SendGamePlayerTeams(teams) => {
                    WorkerCommand::SendGamePlayerTeams(teams)
                }
                MetaserverRequest::SendStartGame {
                    time_limit_secs, ..
                } => WorkerCommand::SendStartGame { time_limit_secs },
                MetaserverRequest::SendGameScore(score) => WorkerCommand::SendGameScore(score),
                MetaserverRequest::SetRecordingStream(enabled) => {
                    WorkerCommand::SetRecordingStream(enabled)
                }
                MetaserverRequest::SendRecordingHeader(bytes) => {
                    WorkerCommand::SendRecordingHeader(bytes)
                }
                MetaserverRequest::SendRecordingCommand(bytes) => {
                    WorkerCommand::SendRecordingCommand(bytes)
                }
                MetaserverRequest::SendRecordingEnd { final_tick } => {
                    WorkerCommand::SendRecordingEnd { final_tick }
                }
                other => return Some(other),
            };
            let _ = self.cmd_tx.send(cmd);
            None
        }

        pub fn poll(&mut self) -> Vec<MetaserverSessionEvent> {
            let mut events = Vec::new();
            while let Ok(ev) = self.evt_rx.try_recv() {
                if matches!(
                    ev,
                    MetaserverSessionEvent::Wire(MetaserverEvent::Disconnected)
                        | MetaserverSessionEvent::TransportError { .. }
                ) {
                    self.active = false;
                }
                events.push(ev);
            }
            events
        }
    }

    impl Drop for MetaserverConnection {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    enum PendingConnectKind {
        Login {
            host: String,
            port: u16,
            config: LoginConfig,
        },
        Room {
            host: String,
            port: u16,
        },
    }

    struct PendingConnect {
        rx: mpsc::Receiver<io::Result<TcpStream>>,
        cancel: Arc<AtomicBool>,
        deadline: Instant,
        kind: PendingConnectKind,
    }

    struct WorkerState {
        epoch: Instant,
        client: Option<MetaserverClient>,
        stream: Option<TcpStream>,
        pending_connect: Option<PendingConnect>,
        login_host: String,
        peer_is_private: Arc<AtomicBool>,
        dial: DialFn,
        held_listing: Option<HeldListing>,
    }

    /// A game to be listed once the router has been asked to forward its port: the metaserver
    /// tests the port as it lists the game, and proxies a host it can't reach.
    struct HeldListing {
        port: u16,
        order_index: u16,
        blob: Box<MetaserverGameBlob>,
        until: Instant,
    }

    impl HeldListing {
        fn is_due(&self) -> bool {
            Instant::now() >= self.until || !crate::port_forward::first_attempt_pending(self.port)
        }
    }

    impl WorkerState {
        fn now_ms(&self) -> u64 {
            self.epoch.elapsed().as_millis() as u64
        }

        /// Takes a command that waits with, or changes, the held listing; gives back the others.
        fn hold_listing(&mut self, cmd: WorkerCommand) -> Option<WorkerCommand> {
            match cmd {
                WorkerCommand::SyncGameAdd {
                    port,
                    order_index,
                    blob,
                } if crate::port_forward::first_attempt_pending(port) => {
                    self.held_listing = Some(HeldListing {
                        port,
                        order_index,
                        blob,
                        until: Instant::now() + crate::port_forward::FIRST_ATTEMPT_WAIT,
                    });
                    None
                }
                WorkerCommand::SyncGameUpdate {
                    port,
                    order_index,
                    blob,
                } => match self.held_listing.as_mut() {
                    Some(held) => {
                        held.port = port;
                        held.order_index = order_index;
                        held.blob = blob;
                        None
                    }
                    None => Some(WorkerCommand::SyncGameUpdate {
                        port,
                        order_index,
                        blob,
                    }),
                },
                WorkerCommand::SyncGameRemove if self.held_listing.take().is_some() => None,
                cmd @ (WorkerCommand::SyncGameAdd { .. }
                | WorkerCommand::ConnectLogin { .. }
                | WorkerCommand::ConnectRoom(_)
                | WorkerCommand::Disconnect
                | WorkerCommand::Shutdown) => {
                    self.held_listing = None;
                    Some(cmd)
                }
                cmd @ (WorkerCommand::SendGamePlayerList { .. }
                | WorkerCommand::SendGamePlayerTeams(_)
                | WorkerCommand::SendStartGame { .. }) => {
                    self.send_held_listing();
                    Some(cmd)
                }
                cmd => Some(cmd),
            }
        }

        fn send_held_listing(&mut self) {
            let now_ms = self.now_ms();
            if let Some(held) = self.held_listing.take()
                && let Some(client) = self.client.as_mut()
            {
                client.add_game(held.port, held.order_index, &held.blob, now_ms);
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            let (Some(client), Some(stream)) = (self.client.as_mut(), self.stream.as_mut()) else {
                return Ok(());
            };
            loop {
                let pending = client.peek_outgoing();
                if pending.is_empty() {
                    return Ok(());
                }
                match stream.write(pending) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "metaserver socket closed on write",
                        ));
                    }
                    Ok(n) => client.consume_outgoing(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
        }

        fn flush_best_effort(&mut self) {
            let _ = self.flush();
        }

        fn close_stream(&mut self) {
            if let Some(stream) = self.stream.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }

        fn flush_and_close_gracefully(&mut self) {
            let Some(mut stream) = self.stream.take() else {
                return;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
            if let Some(client) = self.client.as_mut() {
                loop {
                    let pending = client.peek_outgoing();
                    if pending.is_empty() {
                        break;
                    }
                    match stream.write(pending) {
                        Ok(0) => break,
                        Ok(n) => client.consume_outgoing(n),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Write);
            // Drain buffered unread server bytes briefly before closing so Windows
            // Winsock does not emit a TCP RST that discards preceding final frames.
            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
            let mut scratch = [0u8; 1024];
            let mut drained = 0usize;
            while drained < 16 * 1024 {
                match stream.read(&mut scratch) {
                    Ok(0) => break,
                    Ok(n) => drained += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }

        fn cancel_pending_connect(&mut self) {
            if let Some(pending) = self.pending_connect.take() {
                pending.cancel.store(true, Ordering::Release);
            }
        }

        fn start_connect(&mut self, host: String, port: u16, kind: PendingConnectKind) {
            self.cancel_pending_connect();
            let (tx, rx) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            let dial_cancel = cancel.clone();
            let dial = self.dial.clone();
            let dial_host = host;
            let dial_tx = tx.clone();
            let spawned = thread::Builder::new()
                .name("m2-meta-dial".to_owned())
                .spawn(move || {
                    let result = (dial)(&dial_host, port, &dial_cancel);
                    if dial_cancel.load(Ordering::Acquire) {
                        if let Ok(stream) = result {
                            let _ = stream.shutdown(Shutdown::Both);
                        }
                        return;
                    }
                    let _ = dial_tx.send(result);
                });
            if let Err(err) = spawned {
                let _ = tx.send(Err(err));
            }
            self.pending_connect = Some(PendingConnect {
                rx,
                cancel,
                deadline: Instant::now() + CONNECT_TIMEOUT,
                kind,
            });
        }

        fn poll_pending_connect(
            &mut self,
            evt_tx: &mpsc::Sender<MetaserverSessionEvent>,
            waker: &Arc<Mutex<Option<Waker>>>,
        ) {
            let Some(pending) = self.pending_connect.as_ref() else {
                return;
            };
            let result = match pending.rx.try_recv() {
                Ok(res) => res,
                Err(mpsc::TryRecvError::Disconnected) => Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "metaserver connect aborted",
                )),
                Err(mpsc::TryRecvError::Empty) => {
                    if Instant::now() >= pending.deadline {
                        pending.cancel.store(true, Ordering::Release);
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out connecting to metaserver",
                        ))
                    } else {
                        return;
                    }
                }
            };
            let Some(pending) = self.pending_connect.take() else {
                return;
            };
            let now_ms = self.now_ms();
            match pending.kind {
                PendingConnectKind::Login { host, port, config } => match result {
                    Ok(stream) => {
                        let is_private = stream
                            .peer_addr()
                            .is_ok_and(|addr| mandrake_net::is_private_or_special_ip(addr.ip()));
                        self.peer_is_private.store(is_private, Ordering::Release);
                        let client = MetaserverClient::new(config, now_ms);
                        self.stream = Some(stream);
                        self.client = Some(client);
                        if let Err(err) = self.flush() {
                            self.close_stream();
                            self.client = None;
                            emit(
                                evt_tx,
                                waker,
                                MetaserverSessionEvent::TransportError {
                                    message: Text(
                                        format!("Metaserver send failed: {err}").into_bytes(),
                                    ),
                                    fatal: false,
                                },
                            );
                        }
                    }
                    Err(err) => {
                        self.peer_is_private.store(false, Ordering::Release);
                        emit(
                            evt_tx,
                            waker,
                            MetaserverSessionEvent::TransportError {
                                message: Text(
                                    format!("Unable to connect to {host}:{port}: {err}")
                                        .into_bytes(),
                                ),
                                fatal: false,
                            },
                        );
                    }
                },
                PendingConnectKind::Room { host, port } => match result {
                    Ok(stream) => {
                        let is_private = stream
                            .peer_addr()
                            .is_ok_and(|addr| mandrake_net::is_private_or_special_ip(addr.ip()));
                        self.peer_is_private.store(is_private, Ordering::Release);
                        self.stream = Some(stream);
                        if let Err(err) = self.flush() {
                            self.close_stream();
                            if let Some(client) = self.client.as_mut() {
                                let ev = client.connection_lost();
                                emit(evt_tx, waker, MetaserverSessionEvent::Wire(ev));
                            }
                            self.client = None;
                            emit(
                                evt_tx,
                                waker,
                                MetaserverSessionEvent::TransportError {
                                    message: Text(
                                        format!("Room handshake failed: {err}").into_bytes(),
                                    ),
                                    fatal: false,
                                },
                            );
                        }
                    }
                    Err(err) => {
                        self.peer_is_private.store(false, Ordering::Release);
                        self.client = None;
                        emit(
                            evt_tx,
                            waker,
                            MetaserverSessionEvent::TransportError {
                                message: Text(
                                    format!("Unable to connect to room {host}:{port}: {err}")
                                        .into_bytes(),
                                ),
                                fatal: false,
                            },
                        );
                    }
                },
            }
        }
    }

    fn connect_tcp(host: &str, port: u16, cancel: &AtomicBool) -> io::Result<TcpStream> {
        let trimmed = host.trim();
        if trimmed.is_empty() || port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Metaserver address is not configured.",
            ));
        }
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "metaserver connect cancelled",
            ));
        }
        let addrs: Vec<_> = (trimmed, port).to_socket_addrs()?.collect();
        if addrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("Could not resolve metaserver host {trimmed}:{port}"),
            ));
        }
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut last_err = None;
        for addr in addrs {
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "metaserver connect cancelled",
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                last_err = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("Timed out connecting to {trimmed}:{port}"),
                ));
                break;
            }
            match TcpStream::connect_timeout(&addr, remaining) {
                Ok(stream) => {
                    if cancel.load(Ordering::Acquire) {
                        let _ = stream.shutdown(Shutdown::Both);
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "metaserver connect cancelled",
                        ));
                    }
                    let _ = stream.set_nodelay(true);
                    stream.set_nonblocking(true)?;
                    return Ok(stream);
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                format!("Could not connect to {trimmed}:{port}"),
            )
        }))
    }

    fn emit(
        evt_tx: &mpsc::Sender<MetaserverSessionEvent>,
        waker: &Arc<Mutex<Option<Waker>>>,
        event: MetaserverSessionEvent,
    ) {
        if evt_tx.send(event).is_ok() {
            let wake = waker.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(wake) = wake {
                wake();
            }
        }
    }

    fn handle_command(
        cmd: WorkerCommand,
        st: &mut WorkerState,
        evt_tx: &mpsc::Sender<MetaserverSessionEvent>,
        waker: &Arc<Mutex<Option<Waker>>>,
    ) -> bool {
        let now_ms = st.now_ms();
        let Some(cmd) = st.hold_listing(cmd) else {
            return true;
        };
        match cmd {
            WorkerCommand::Shutdown => {
                st.cancel_pending_connect();
                st.peer_is_private.store(false, Ordering::Release);
                if let Some(client) = st.client.as_mut() {
                    client.logout(now_ms);
                }
                st.flush_and_close_gracefully();
                st.client = None;
                return false;
            }
            WorkerCommand::Disconnect => {
                st.cancel_pending_connect();
                st.peer_is_private.store(false, Ordering::Release);
                if let Some(client) = st.client.as_mut() {
                    client.logout(now_ms);
                }
                st.flush_and_close_gracefully();
                st.client = None;
            }
            WorkerCommand::ConnectLogin { host, port, config } => {
                st.cancel_pending_connect();
                st.peer_is_private.store(false, Ordering::Release);
                st.close_stream();
                st.client = None;
                st.login_host = host.clone();
                st.start_connect(
                    host.clone(),
                    port,
                    PendingConnectKind::Login { host, port, config },
                );
            }
            WorkerCommand::ConnectRoom(target) => {
                st.cancel_pending_connect();
                st.peer_is_private.store(false, Ordering::Release);
                st.flush_best_effort();
                st.close_stream();
                let host = if target.host.trim().is_empty() {
                    st.login_host.clone()
                } else {
                    target.host.clone()
                };
                let prepared = st
                    .client
                    .as_mut()
                    .and_then(|c| c.connect_room(target.room_id, now_ms));
                if prepared.is_none() {
                    st.client = None;
                    emit(
                        evt_tx,
                        waker,
                        MetaserverSessionEvent::TransportError {
                            message: Text(
                                b"Cannot enter room without an active login token.".to_vec(),
                            ),
                            fatal: false,
                        },
                    );
                    return true;
                }
                st.start_connect(
                    host.clone(),
                    target.port,
                    PendingConnectKind::Room {
                        host,
                        port: target.port,
                    },
                );
            }
            WorkerCommand::SendChangeRoom(room_id) => {
                if let Some(client) = st.client.as_mut() {
                    client.send_change_room(room_id, now_ms);
                    st.flush_best_effort();
                }
            }
            WorkerCommand::SendRoomChat(chat) => {
                if let Some(client) = st.client.as_mut() {
                    client.send_room_chat(&chat, now_ms);
                }
            }
            WorkerCommand::SendWhisper { target_id, chat } => {
                if let Some(client) = st.client.as_mut() {
                    client.send_whisper(target_id, &chat, now_ms);
                }
            }
            WorkerCommand::QueryBuddies => {
                if let Some(client) = st.client.as_mut() {
                    client.query_buddies(now_ms);
                }
            }
            WorkerCommand::QueryOrder => {
                if let Some(client) = st.client.as_mut() {
                    client.query_order(now_ms);
                }
            }
            WorkerCommand::UpdateBuddy { player_id, add } => {
                if let Some(client) = st.client.as_mut() {
                    client.update_buddy(player_id, add, now_ms);
                }
            }
            WorkerCommand::SearchPlayers(query) => {
                if let Some(client) = st.client.as_mut() {
                    client.search_players(&query, now_ms);
                }
            }
            WorkerCommand::QueryPlayerInfo(player_id) => {
                if let Some(client) = st.client.as_mut() {
                    client.query_player_info(player_id, now_ms);
                }
            }
            WorkerCommand::UpdatePlayerInfo {
                city,
                state,
                country,
                quote,
            } => {
                if let Some(client) = st.client.as_mut() {
                    client.update_player_info(&city, &state, &country, &quote, now_ms);
                }
            }
            WorkerCommand::SetInGame(in_game) => {
                if let Some(client) = st.client.as_mut() {
                    client.set_in_game(in_game, now_ms);
                }
            }
            WorkerCommand::SetPlayerMode(mode) => {
                if let Some(client) = st.client.as_mut() {
                    client.set_player_mode(mode, now_ms);
                }
            }
            WorkerCommand::RequestFullUpdate => {
                if let Some(client) = st.client.as_mut() {
                    client.request_full_update(now_ms);
                }
            }
            WorkerCommand::SyncGameAdd {
                port,
                order_index,
                blob,
            } => {
                if let Some(client) = st.client.as_mut() {
                    client.add_game(port, order_index, &blob, now_ms);
                }
            }
            WorkerCommand::SyncGameUpdate {
                port,
                order_index,
                blob,
            } => {
                if let Some(client) = st.client.as_mut() {
                    client.update_game(port, order_index, &blob, now_ms);
                }
            }
            WorkerCommand::SyncGameRemove => {
                if let Some(client) = st.client.as_mut() {
                    client.remove_game(now_ms);
                }
            }
            WorkerCommand::ResetScoring => {
                if let Some(client) = st.client.as_mut() {
                    client.reset_game_scoring(now_ms);
                }
            }
            WorkerCommand::SendGamePlayerList {
                game_id,
                player_ids,
            } => {
                if let Some(client) = st.client.as_mut() {
                    client.send_game_player_list(game_id, &player_ids, now_ms);
                }
            }
            WorkerCommand::SendGamePlayerTeams(teams) => {
                if let Some(client) = st.client.as_mut() {
                    client.send_game_player_teams(teams, now_ms);
                }
            }
            WorkerCommand::SendStartGame { time_limit_secs } => {
                if let Some(client) = st.client.as_mut() {
                    client.send_start_game(time_limit_secs, now_ms);
                }
            }
            WorkerCommand::SendGameScore(score) => {
                if let Some(client) = st.client.as_mut() {
                    client.send_game_score(*score, now_ms);
                }
            }
            WorkerCommand::SetRecordingStream(enabled) => {
                if let Some(client) = st.client.as_mut() {
                    client.set_recording_stream_enabled(enabled);
                }
            }
            WorkerCommand::SendRecordingHeader(bytes) => {
                if let Some(client) = st.client.as_mut() {
                    client.send_recording_header(&bytes, now_ms);
                }
            }
            WorkerCommand::SendRecordingCommand(bytes) => {
                if let Some(client) = st.client.as_mut() {
                    client.send_recording_command(&bytes, now_ms);
                }
            }
            WorkerCommand::SendRecordingEnd { final_tick } => {
                if let Some(client) = st.client.as_mut() {
                    client.send_recording_end(final_tick, now_ms);
                }
            }
        }
        true
    }

    fn worker_loop(
        cmd_rx: mpsc::Receiver<WorkerCommand>,
        evt_tx: mpsc::Sender<MetaserverSessionEvent>,
        waker: Arc<Mutex<Option<Waker>>>,
        shutdown: Arc<AtomicBool>,
        peer_is_private: Arc<AtomicBool>,
        dial: DialFn,
    ) {
        let mut st = WorkerState {
            epoch: Instant::now(),
            client: None,
            stream: None,
            pending_connect: None,
            login_host: String::new(),
            peer_is_private,
            dial,
            held_listing: None,
        };
        let mut read_buf = [0u8; 4096];

        loop {
            if shutdown.load(Ordering::Acquire) {
                st.cancel_pending_connect();
                st.close_stream();
                break;
            }
            if st.stream.is_none() && st.pending_connect.is_none() {
                let Ok(cmd) = cmd_rx.recv() else {
                    break;
                };
                if !handle_command(cmd, &mut st, &evt_tx, &waker) {
                    break;
                }
            } else {
                match cmd_rx.recv_timeout(POLL_SLEEP) {
                    Ok(cmd) => {
                        if !handle_command(cmd, &mut st, &evt_tx, &waker) {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }

            loop {
                match cmd_rx.try_recv() {
                    Ok(cmd) => {
                        if !handle_command(cmd, &mut st, &evt_tx, &waker) {
                            return;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            }

            if shutdown.load(Ordering::Acquire) {
                st.cancel_pending_connect();
                st.close_stream();
                break;
            }

            st.poll_pending_connect(&evt_tx, &waker);

            if st.stream.is_none() || st.client.is_none() {
                continue;
            }

            let mut socket_closed = false;
            let mut socket_err: Option<io::Error> = None;
            let mut protocol_disconnected = false;
            let mut events = Vec::new();
            let now_ms = st.now_ms();

            if st.held_listing.as_ref().is_some_and(HeldListing::is_due) {
                st.send_held_listing();
            }
            if let Err(err) = st.flush() {
                socket_err = Some(err);
            }

            let mut total_read = 0usize;
            if socket_err.is_none()
                && let (Some(stream), Some(client)) = (st.stream.as_mut(), st.client.as_mut())
            {
                while total_read < MAX_METASERVER_READ_BYTES_PER_POLL {
                    let cap = (MAX_METASERVER_READ_BYTES_PER_POLL - total_read).min(read_buf.len());
                    match stream.read(&mut read_buf[..cap]) {
                        Ok(0) => {
                            socket_closed = true;
                            break;
                        }
                        Ok(n) => {
                            total_read += n;
                            client.receive(&read_buf[..n]);
                            events.extend(client.poll(now_ms));
                            if client.phase() == ClientPhase::Disconnected {
                                protocol_disconnected = true;
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            socket_err = Some(e);
                            break;
                        }
                    }
                }
            }

            if total_read == 0
                && !protocol_disconnected
                && let Some(client) = st.client.as_mut()
            {
                events.extend(client.poll(now_ms));
                if client.phase() == ClientPhase::Disconnected {
                    protocol_disconnected = true;
                }
            }

            for ev in events {
                emit(&evt_tx, &waker, MetaserverSessionEvent::Wire(ev));
            }

            if protocol_disconnected {
                st.close_stream();
                st.client = None;
                continue;
            }

            if socket_err.is_none()
                && !socket_closed
                && let Err(err) = st.flush()
            {
                socket_err = Some(err);
            }

            if let Some(err) = socket_err {
                st.close_stream();
                if let Some(client) = st.client.as_mut() {
                    let _ = client.connection_lost();
                }
                st.client = None;
                emit(
                    &evt_tx,
                    &waker,
                    MetaserverSessionEvent::TransportError {
                        message: Text(format!("Metaserver connection error: {err}").into_bytes()),
                        fatal: false,
                    },
                );
            } else if socket_closed {
                // Login servers close the login socket immediately after sending the room list;
                // keep the client state alive so the upcoming ConnectRoom can use the token.
                let waiting_for_room_connect = st.client.as_ref().is_some_and(|c| {
                    c.phase() == ClientPhase::LoginReady && c.room_token().is_some()
                });
                st.close_stream();
                if !waiting_for_room_connect {
                    if let Some(client) = st.client.as_mut() {
                        let ev = client.connection_lost();
                        emit(&evt_tx, &waker, MetaserverSessionEvent::Wire(ev));
                    }
                    st.client = None;
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn sample_login_config() -> LoginConfig {
            LoginConfig {
                login_host: "192.0.2.1".to_owned(),
                login_port: 6321,
                login: b"player".to_vec(),
                password: b"secret".to_vec(),
                guest: false,
                update_appearance: false,
                player_data: mandrake_net::metaserver::wire::MetaserverPlayerData {
                    icon_index: 0,
                    caste_index: 0,
                    in_game: 0,
                    colors: [0; 8],
                    unused_14: 0,
                    version: 0,
                    build: 471,
                    unused_1a: [0; 6],
                    name: b"player".to_vec(),
                    team_name: Vec::new(),
                },
                language: 0,
                game_kind: mandrake_net::game_kind::GameKind::Myth2,
            }
        }

        #[test]
        fn a_listing_waits_for_the_first_port_forward_attempt() {
            let mut st = WorkerState {
                epoch: Instant::now(),
                client: None,
                stream: None,
                pending_connect: None,
                login_host: String::new(),
                peer_is_private: Arc::new(AtomicBool::new(false)),
                dial: Arc::new(|_, _, _| Err(io::ErrorKind::Other.into())),
                held_listing: None,
            };
            let blob = |players: u8| {
                let body = vec![0u8; mandrake_net::game_description::FIXED_SIZE + 2];
                let description =
                    mandrake_net::game_description::GameDescription::read(&body).unwrap();
                let mut blob = MetaserverGameBlob::from_game_description(&description, 1);
                blob.player_count = players;
                Box::new(blob)
            };
            let add = |port| WorkerCommand::SyncGameAdd {
                port,
                order_index: 0,
                blob: blob(1),
            };
            const PORT: u16 = 34_532;
            assert!(st.hold_listing(add(PORT)).is_some(), "nothing to wait for");

            let attempt = crate::port_forward::pretend_first_attempt(PORT);
            assert!(st.hold_listing(add(PORT)).is_none());
            let update = WorkerCommand::SyncGameUpdate {
                port: PORT,
                order_index: 0,
                blob: blob(2),
            };
            assert!(st.hold_listing(update).is_none());
            let held = st.held_listing.as_ref().unwrap();
            assert_eq!(
                held.blob.player_count, 2,
                "the newest description is listed"
            );
            assert!(!held.is_due());
            assert!(st.hold_listing(WorkerCommand::QueryBuddies).is_some());
            assert!(st.held_listing.is_some());
            drop(attempt);
            assert!(st.held_listing.as_ref().unwrap().is_due());

            assert!(st.hold_listing(WorkerCommand::SyncGameRemove).is_none());
            assert!(
                st.held_listing.is_none(),
                "a game never listed isn't removed"
            );
            assert!(st.hold_listing(WorkerCommand::SyncGameRemove).is_some());
        }

        #[test]
        fn drop_aborts_stalled_connect_promptly() {
            let (started_tx, started_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let saw_cancel = Arc::new(AtomicBool::new(false));
            let saw_cancel_d = saw_cancel.clone();

            let mut conn = MetaserverConnection::with_dialer(Arc::new(move |_, _, cancel| {
                let _ = started_tx.send(());
                let rx = release_rx.lock().unwrap();
                let _ = rx.recv_timeout(Duration::from_secs(30));
                saw_cancel_d.store(cancel.load(Ordering::Acquire), Ordering::Release);
                Err(io::Error::new(io::ErrorKind::TimedOut, "stalled"))
            }));

            conn.send_request(MetaserverRequest::ConnectLogin {
                host: "192.0.2.1".to_owned(),
                port: 6321,
                config: sample_login_config(),
            });
            started_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("dialer should start");

            let drop_started = Instant::now();
            drop(conn);
            let elapsed = drop_started.elapsed();
            let _ = release_tx.send(());

            assert!(
                elapsed < Duration::from_millis(500),
                "MetaserverConnection::drop blocked for {elapsed:?}"
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            while !saw_cancel.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(saw_cancel.load(Ordering::Acquire));
        }

        #[test]
        fn disconnect_cancels_in_flight_connect_without_stale_error() {
            let (started_tx, started_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let saw_cancel = Arc::new(AtomicBool::new(false));
            let saw_cancel_d = saw_cancel.clone();

            let mut conn = MetaserverConnection::with_dialer(Arc::new(move |_, _, cancel| {
                let _ = started_tx.send(());
                let rx = release_rx.lock().unwrap();
                let _ = rx.recv_timeout(Duration::from_secs(5));
                saw_cancel_d.store(cancel.load(Ordering::Acquire), Ordering::Release);
                Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))
            }));

            conn.send_request(MetaserverRequest::ConnectLogin {
                host: "192.0.2.1".to_owned(),
                port: 6321,
                config: sample_login_config(),
            });
            started_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("dialer should start");

            conn.send_request(MetaserverRequest::Disconnect);
            thread::sleep(Duration::from_millis(40));
            let _ = release_tx.send(());
            thread::sleep(Duration::from_millis(40));

            assert!(saw_cancel.load(Ordering::Acquire));
            assert!(
                conn.poll().is_empty(),
                "cancelled connect must not emit stale TransportError"
            );
        }

        #[test]
        fn protocol_error_disconnects_and_tracks_private_peer_flag() {
            use std::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut discard = [0u8; 256];
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = stream.read(&mut discard);
                let _ = stream.write_all(&[0xde, 0xad, 0x00, 0x10, 0, 0, 0, 0]);
                thread::sleep(Duration::from_millis(200));
            });

            let mut conn = MetaserverConnection::new();
            assert!(!conn.allows_private_proxy_connect());
            conn.send_request(MetaserverRequest::ConnectLogin {
                host: addr.ip().to_string(),
                port: addr.port(),
                config: sample_login_config(),
            });

            let deadline = Instant::now() + Duration::from_secs(3);
            let mut saw_protocol_err = false;
            let mut saw_disconnected = false;
            let mut saw_private = false;
            while Instant::now() < deadline && !(saw_protocol_err && saw_disconnected) {
                if conn.allows_private_proxy_connect() {
                    saw_private = true;
                }
                for ev in conn.poll() {
                    match ev {
                        MetaserverSessionEvent::Wire(MetaserverEvent::ProtocolError(_)) => {
                            saw_protocol_err = true;
                        }
                        MetaserverSessionEvent::Wire(MetaserverEvent::Disconnected) => {
                            saw_disconnected = true;
                        }
                        _ => {}
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert!(saw_private, "loopback peer should set private flag");
            assert!(saw_protocol_err, "bad magic should emit ProtocolError");
            assert!(saw_disconnected, "bad magic should emit Disconnected");
            assert!(!conn.is_active());

            conn.send_request(MetaserverRequest::Disconnect);
            let reset_deadline = Instant::now() + Duration::from_secs(1);
            while conn.allows_private_proxy_connect() && Instant::now() < reset_deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(!conn.allows_private_proxy_connect());
            let _ = server.join();
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use std::io;
    use std::time::Duration;

    use mandrake_net::metaserver::client::{
        ClientPhase, LoginConfig, MetaserverClient, MetaserverEvent,
    };
    use mandrake_net::transport::{ByteStream, Waker};
    use mandrake_session::Text;
    use mandrake_session::metaserver::{MetaserverRequest, MetaserverSessionEvent};

    use super::MAX_METASERVER_READ_BYTES_PER_POLL;
    use crate::clock::Instant;
    use crate::web::net_ws::{Socket, State as SocketState};

    const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

    enum PendingConnectKind {
        Login { url: String, config: LoginConfig },
        Room { url: String, room_id: i16 },
    }

    struct PendingConnect {
        socket: Socket,
        since: Instant,
        kind: PendingConnectKind,
    }

    pub struct MetaserverConnection {
        epoch: Instant,
        client: Option<MetaserverClient>,
        socket: Option<Socket>,
        pending_connect: Option<PendingConnect>,
        bridge_base: Option<String>,
        pending_events: Vec<MetaserverSessionEvent>,
        read_buf: Vec<u8>,
        active: bool,
    }

    impl Default for MetaserverConnection {
        fn default() -> Self {
            Self::new()
        }
    }

    impl MetaserverConnection {
        pub fn new() -> Self {
            Self {
                epoch: Instant::now(),
                client: None,
                socket: None,
                pending_connect: None,
                bridge_base: None,
                pending_events: Vec::new(),
                read_buf: Vec::new(),
                active: false,
            }
        }

        pub fn is_active(&self) -> bool {
            self.active
        }

        pub fn bridge_base(&self) -> Option<&str> {
            self.bridge_base.as_deref()
        }

        pub fn set_waker(&self, _waker: Option<Waker>) {}

        fn now_ms(&self) -> u64 {
            self.epoch.elapsed().as_millis() as u64
        }

        fn close_socket(&mut self) {
            if let Some(mut socket) = self.socket.take() {
                socket.close();
            }
            self.read_buf.clear();
        }

        fn cancel_pending_connect(&mut self) {
            if let Some(mut pending) = self.pending_connect.take() {
                pending.socket.close();
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            let (Some(client), Some(socket)) = (self.client.as_mut(), self.socket.as_mut()) else {
                return Ok(());
            };
            loop {
                let pending = client.peek_outgoing();
                if pending.is_empty() {
                    return Ok(());
                }
                match socket.write(pending) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "metaserver socket closed on write",
                        ));
                    }
                    Ok(n) => client.consume_outgoing(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
        }

        fn flush_best_effort(&mut self) {
            let _ = self.flush();
        }

        fn disconnect_inner(&mut self) {
            let now_ms = self.now_ms();
            self.cancel_pending_connect();
            if let Some(client) = self.client.as_mut() {
                client.logout(now_ms);
            }
            self.flush_best_effort();
            self.close_socket();
            self.client = None;
            self.active = false;
        }

        fn poll_pending_connect(&mut self) {
            let state = match self.pending_connect.as_ref() {
                Some(pending) => pending.socket.state(),
                None => return,
            };
            match state {
                SocketState::Connecting => {
                    let timed_out = self
                        .pending_connect
                        .as_ref()
                        .is_some_and(|p| p.since.elapsed() >= CONNECT_TIMEOUT);
                    if !timed_out {
                        return;
                    }
                    let Some(mut pending) = self.pending_connect.take() else {
                        return;
                    };
                    pending.socket.close();
                    self.active = false;
                    let url = match pending.kind {
                        PendingConnectKind::Login { url, .. } => url,
                        PendingConnectKind::Room { url, .. } => {
                            self.client = None;
                            url
                        }
                    };
                    self.pending_events
                        .push(MetaserverSessionEvent::TransportError {
                            message: Text(
                                format!("Timed out connecting to metaserver ({url})").into_bytes(),
                            ),
                            fatal: false,
                        });
                }
                SocketState::Closed => {
                    let Some(pending) = self.pending_connect.take() else {
                        return;
                    };
                    let why = pending.socket.why();
                    self.active = false;
                    let detail = if why.is_empty() {
                        String::new()
                    } else {
                        format!(": {why}")
                    };
                    let msg = match pending.kind {
                        PendingConnectKind::Login { url, .. } => {
                            format!("Unable to connect to {url}{detail}")
                        }
                        PendingConnectKind::Room { url, room_id } => {
                            self.client = None;
                            format!("Unable to connect to room {room_id} ({url}){detail}")
                        }
                    };
                    self.pending_events
                        .push(MetaserverSessionEvent::TransportError {
                            message: Text(msg.into_bytes()),
                            fatal: false,
                        });
                }
                SocketState::Open => {
                    let Some(pending) = self.pending_connect.take() else {
                        return;
                    };
                    let now_ms = self.now_ms();
                    match pending.kind {
                        PendingConnectKind::Login { url, config } => {
                            self.socket = Some(pending.socket);
                            self.client = Some(MetaserverClient::new(config, now_ms));
                            if let Err(err) = self.flush() {
                                self.close_socket();
                                self.client = None;
                                self.active = false;
                                self.pending_events
                                    .push(MetaserverSessionEvent::TransportError {
                                        message: Text(
                                            format!("Metaserver send failed ({url}): {err}")
                                                .into_bytes(),
                                        ),
                                        fatal: false,
                                    });
                            }
                        }
                        PendingConnectKind::Room { url, .. } => {
                            self.socket = Some(pending.socket);
                            if let Err(err) = self.flush() {
                                self.close_socket();
                                if let Some(client) = self.client.as_mut() {
                                    let ev = client.connection_lost();
                                    self.pending_events.push(MetaserverSessionEvent::Wire(ev));
                                }
                                self.client = None;
                                self.active = false;
                                self.pending_events
                                    .push(MetaserverSessionEvent::TransportError {
                                        message: Text(
                                            format!("Room handshake failed ({url}): {err}")
                                                .into_bytes(),
                                        ),
                                        fatal: false,
                                    });
                            }
                        }
                    }
                }
            }
        }

        pub fn send_request(&mut self, request: MetaserverRequest) -> Option<MetaserverRequest> {
            let now_ms = self.now_ms();
            match request {
                MetaserverRequest::ConnectLogin { host, port, config } => {
                    self.cancel_pending_connect();
                    self.close_socket();
                    self.client = None;
                    let spec = super::web_bridge_spec_from_host_port(&host, port);
                    let origin = crate::web::site_origin();
                    let base = match super::normalize_web_bridge_base(&spec, origin.as_ref()) {
                        Ok(base) => base,
                        Err(msg) => {
                            self.bridge_base = None;
                            self.active = false;
                            self.pending_events
                                .push(MetaserverSessionEvent::TransportError {
                                    message: Text(msg.into_bytes()),
                                    fatal: false,
                                });
                            return None;
                        }
                    };
                    let url = format!("{base}/login");
                    self.bridge_base = Some(base);
                    match Socket::open(&url) {
                        Ok(socket) => {
                            tracing::info!("metaserver: connecting to {}", socket.url());
                            self.active = true;
                            self.pending_connect = Some(PendingConnect {
                                socket,
                                since: Instant::now(),
                                kind: PendingConnectKind::Login { url, config },
                            });
                        }
                        Err(err) => {
                            self.active = false;
                            self.pending_events
                                .push(MetaserverSessionEvent::TransportError {
                                    message: Text(
                                        format!("Unable to connect to {url}: {err}").into_bytes(),
                                    ),
                                    fatal: false,
                                });
                        }
                    }
                }
                MetaserverRequest::ConnectRoom(target) => {
                    self.cancel_pending_connect();
                    self.flush_best_effort();
                    self.close_socket();
                    let prepared = self
                        .client
                        .as_mut()
                        .and_then(|c| c.connect_room(target.room_id, now_ms));
                    if prepared.is_none() {
                        self.client = None;
                        self.active = false;
                        self.pending_events
                            .push(MetaserverSessionEvent::TransportError {
                                message: Text(
                                    b"Cannot enter room without an active login token.".to_vec(),
                                ),
                                fatal: false,
                            });
                        return None;
                    }
                    let origin = crate::web::site_origin();
                    let fallback_spec =
                        super::web_bridge_spec_from_host_port(&target.host, target.port);
                    let base_spec = self.bridge_base.as_deref().unwrap_or(&fallback_spec);
                    let url = match super::web_bridge_room_url(
                        base_spec,
                        origin.as_ref(),
                        target.room_id,
                    ) {
                        Ok(url) => url,
                        Err(msg) => {
                            self.client = None;
                            self.active = false;
                            self.pending_events
                                .push(MetaserverSessionEvent::TransportError {
                                    message: Text(msg.into_bytes()),
                                    fatal: false,
                                });
                            return None;
                        }
                    };
                    match Socket::open(&url) {
                        Ok(socket) => {
                            tracing::info!("metaserver: connecting to room {}", socket.url());
                            self.active = true;
                            self.pending_connect = Some(PendingConnect {
                                socket,
                                since: Instant::now(),
                                kind: PendingConnectKind::Room {
                                    url,
                                    room_id: target.room_id,
                                },
                            });
                        }
                        Err(err) => {
                            self.client = None;
                            self.active = false;
                            self.pending_events
                                .push(MetaserverSessionEvent::TransportError {
                                    message: Text(
                                        format!(
                                            "Unable to connect to room {} ({url}): {err}",
                                            target.room_id
                                        )
                                        .into_bytes(),
                                    ),
                                    fatal: false,
                                });
                        }
                    }
                }
                MetaserverRequest::SendChangeRoom(room_id) => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_change_room(room_id, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::Disconnect => {
                    self.disconnect_inner();
                }
                MetaserverRequest::SendRoomChat(chat) => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_room_chat(&chat, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SendWhisper { target_id, chat } => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_whisper(target_id, &chat, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::QueryBuddies => {
                    if let Some(client) = self.client.as_mut() {
                        client.query_buddies(now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::QueryOrder => {
                    if let Some(client) = self.client.as_mut() {
                        client.query_order(now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::UpdateBuddy { player_id, add } => {
                    if let Some(client) = self.client.as_mut() {
                        client.update_buddy(player_id, add, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SearchPlayers(query) => {
                    if let Some(client) = self.client.as_mut() {
                        client.search_players(&query.0, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::QueryPlayerInfo(player_id) => {
                    if let Some(client) = self.client.as_mut() {
                        client.query_player_info(player_id, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::UpdatePlayerInfo {
                    city,
                    state,
                    country,
                    quote,
                } => {
                    if let Some(client) = self.client.as_mut() {
                        client.update_player_info(&city.0, &state.0, &country.0, &quote.0, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SetInGame(in_game) => {
                    if let Some(client) = self.client.as_mut() {
                        client.set_in_game(in_game, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SetPlayerMode(mode) => {
                    if let Some(client) = self.client.as_mut() {
                        client.set_player_mode(mode, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::RequestFullUpdate => {
                    if let Some(client) = self.client.as_mut() {
                        client.request_full_update(now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SyncGameAdd {
                    port,
                    order_index,
                    blob,
                } => {
                    if let Some(client) = self.client.as_mut() {
                        client.add_game(port, order_index, &blob, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SyncGameUpdate {
                    port,
                    order_index,
                    blob,
                } => {
                    if let Some(client) = self.client.as_mut() {
                        client.update_game(port, order_index, &blob, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SyncGameRemove => {
                    if let Some(client) = self.client.as_mut() {
                        client.remove_game(now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::ResetScoring => {
                    if let Some(client) = self.client.as_mut() {
                        client.reset_game_scoring(now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SendGamePlayerList {
                    game_id,
                    player_ids,
                } => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_game_player_list(game_id, &player_ids, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SendGamePlayerTeams(teams) => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_game_player_teams(teams, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SendStartGame {
                    time_limit_secs, ..
                } => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_start_game(time_limit_secs, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SendGameScore(score) => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_game_score(*score, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SetRecordingStream(enabled) => {
                    if let Some(client) = self.client.as_mut() {
                        client.set_recording_stream_enabled(enabled);
                    }
                }
                MetaserverRequest::SendRecordingHeader(bytes) => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_recording_header(&bytes, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SendRecordingCommand(bytes) => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_recording_command(&bytes, now_ms);
                        self.flush_best_effort();
                    }
                }
                MetaserverRequest::SendRecordingEnd { final_tick } => {
                    if let Some(client) = self.client.as_mut() {
                        client.send_recording_end(final_tick, now_ms);
                        self.flush_best_effort();
                    }
                }
                other => return Some(other),
            }
            None
        }

        pub fn poll(&mut self) -> Vec<MetaserverSessionEvent> {
            self.poll_pending_connect();

            if self.socket.is_some() && self.client.is_some() {
                let mut socket_closed = false;
                let mut socket_err: Option<io::Error> = None;
                let mut protocol_disconnected = false;

                if let Err(err) = self.flush() {
                    socket_err = Some(err);
                }

                if socket_err.is_none()
                    && let Some(socket) = self.socket.as_mut()
                {
                    match socket.read(&mut self.read_buf) {
                        Ok(()) => {
                            if socket.state() == SocketState::Closed {
                                socket_closed = true;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                            socket_closed = true;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) => {
                            socket_err = Some(e);
                        }
                    }
                }

                let now_ms = self.now_ms();
                if let Some(client) = self.client.as_mut() {
                    let mut consumed = 0usize;
                    let limit = self.read_buf.len().min(MAX_METASERVER_READ_BYTES_PER_POLL);
                    while consumed < limit {
                        let end = (consumed + 4096).min(limit);
                        client.receive(&self.read_buf[consumed..end]);
                        consumed = end;
                        for ev in client.poll(now_ms) {
                            if matches!(ev, MetaserverEvent::Disconnected) {
                                self.active = false;
                            }
                            self.pending_events.push(MetaserverSessionEvent::Wire(ev));
                        }
                        if client.phase() == ClientPhase::Disconnected {
                            protocol_disconnected = true;
                            break;
                        }
                    }
                    if consumed > 0 {
                        self.read_buf.drain(..consumed);
                    } else if !protocol_disconnected {
                        for ev in client.poll(now_ms) {
                            if matches!(ev, MetaserverEvent::Disconnected) {
                                self.active = false;
                            }
                            self.pending_events.push(MetaserverSessionEvent::Wire(ev));
                        }
                        if client.phase() == ClientPhase::Disconnected {
                            protocol_disconnected = true;
                        }
                    }
                }

                if protocol_disconnected {
                    self.close_socket();
                    self.client = None;
                    self.active = false;
                } else {
                    if socket_err.is_none()
                        && !socket_closed
                        && let Err(err) = self.flush()
                    {
                        socket_err = Some(err);
                    }

                    if let Some(err) = socket_err {
                        self.close_socket();
                        if let Some(client) = self.client.as_mut() {
                            let _ = client.connection_lost();
                        }
                        self.client = None;
                        self.active = false;
                        self.pending_events
                            .push(MetaserverSessionEvent::TransportError {
                                message: Text(
                                    format!("Metaserver connection error: {err}").into_bytes(),
                                ),
                                fatal: false,
                            });
                    } else if socket_closed && self.read_buf.is_empty() {
                        // Login servers close the login socket immediately after sending the room list;
                        // keep the client state alive so the upcoming ConnectRoom can use the token.
                        let waiting_for_room_connect = self.client.as_ref().is_some_and(|c| {
                            c.phase() == ClientPhase::LoginReady && c.room_token().is_some()
                        });
                        self.close_socket();
                        if !waiting_for_room_connect {
                            if let Some(client) = self.client.as_mut() {
                                let ev = client.connection_lost();
                                self.pending_events.push(MetaserverSessionEvent::Wire(ev));
                            }
                            self.client = None;
                            self.active = false;
                        }
                    }
                }
            }

            std::mem::take(&mut self.pending_events)
        }
    }

    impl Drop for MetaserverConnection {
        fn drop(&mut self) {
            self.disconnect_inner();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::MetaserverConnection;
#[cfg(target_arch = "wasm32")]
pub use wasm::MetaserverConnection;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_direct_server_for_room_uses_relative_root_query() {
        assert_eq!(
            web_direct_server_for_room(None, "/myth2-ws", Some("Dwarves42")),
            Some(Text(b"/?room=dwarves42".to_vec()))
        );
        assert_eq!(
            web_direct_server_for_room(None, "/myth2-ws", None),
            Some(Text(b"/myth2-ws".to_vec()))
        );
        assert_eq!(
            web_direct_server_for_room(Some("play.example.com"), "/myth2-ws", Some("bad/room")),
            None
        );
        assert_eq!(
            web_direct_server_for_room(Some("play.example.com"), "/myth2-ws", None),
            None
        );
    }

    #[test]
    fn cli_host_override_preserves_disk_override_until_user_edits_host() {
        assert_eq!(normalize_cli_host_override(Some("   ")), None);
        assert_eq!(
            normalize_cli_host_override(Some(" 127.0.0.1:6400 ")).as_deref(),
            Some("127.0.0.1:6400")
        );

        let mut disk = Some("saved.example:6321".to_owned());
        let mut cli = normalize_cli_host_override(Some("127.0.0.1:6400"));

        let saved_with_cli = resolve_metaserver_settings_for_disk_save(
            MetaserverSettings {
                host_override: Some("127.0.0.1:6400".to_owned()),
                ..MetaserverSettings::default()
            },
            &mut disk,
            &mut cli,
        );
        assert_eq!(
            saved_with_cli.host_override.as_deref(),
            Some("saved.example:6321")
        );
        assert_eq!(cli.as_deref(), Some("127.0.0.1:6400"));

        note_metaserver_action_for_cli_override(
            &MetaserverAction::SetHostOverride(Some("custom.example:6322".to_owned())),
            &mut cli,
        );
        assert!(cli.is_none());

        let saved_after_edit = resolve_metaserver_settings_for_disk_save(
            MetaserverSettings {
                host_override: Some("custom.example:6322".to_owned()),
                ..MetaserverSettings::default()
            },
            &mut disk,
            &mut cli,
        );
        assert_eq!(
            saved_after_edit.host_override.as_deref(),
            Some("custom.example:6322")
        );
        assert_eq!(disk.as_deref(), Some("custom.example:6322"));
    }

    #[test]
    fn metaserver_startup_helpers_build_targets_and_resolve_credentials() {
        use crate::args::Args;
        use clap::Parser;

        let bare = Args::try_parse_from(["mandrake"]).unwrap();
        assert_eq!(
            build_metaserver_startup_target(&bare, Text(b"Alric's Game".to_vec()), 3453),
            None
        );
        assert_eq!(
            resolve_startup_connect_action(
                &bare,
                &MetaserverSettings::default(),
                DEFAULT_METASERVER_HOST,
                None,
            ),
            None
        );

        let room_only = Args::try_parse_from(["mandrake", "--metaserver-room", "4"]).unwrap();
        assert_eq!(
            build_metaserver_startup_target(&room_only, Text(b"Alric's Game".to_vec()), 3453),
            Some(MetaserverStartupTarget {
                room_id: Some(4),
                action: MetaserverStartupAction::EnterRoomOnly,
            })
        );

        let host_args = Args::try_parse_from([
            "mandrake",
            "--metaserver-room",
            "2",
            "--metaserver-host-game",
            "--net-password",
            "scrim",
        ])
        .unwrap();
        assert_eq!(
            build_metaserver_startup_target(&host_args, Text::default(), 0),
            Some(MetaserverStartupTarget {
                room_id: Some(2),
                action: MetaserverStartupAction::HostGame {
                    name: Text(b"Metaserver Game".to_vec()),
                    password: Text(b"scrim".to_vec()),
                    port: mandrake_session::net::DEFAULT_PORT,
                    autohost: false,
                },
            })
        );

        let join_args = Args::try_parse_from([
            "mandrake",
            "--metaserver-room",
            "1",
            "--metaserver-join-host",
            "77",
            "--metaserver-join-game",
            "Autumn Cup",
        ])
        .unwrap();
        assert_eq!(
            build_metaserver_startup_target(&join_args, Text(b"Alric's Game".to_vec()), 3453),
            Some(MetaserverStartupTarget {
                room_id: Some(1),
                action: MetaserverStartupAction::JoinGame {
                    host_user_id: Some(77),
                    game_name: Some(Text(b"Autumn Cup".to_vec())),
                },
            })
        );

        let mut saved = MetaserverSettings {
            login: Text(b"Alric".to_vec()),
            save_password: true,
            update_appearance: true,
            ..MetaserverSettings::default()
        };
        saved.set_password_plaintext(b"secret123");

        assert_eq!(
            resolve_startup_connect_action(&room_only, &saved, DEFAULT_METASERVER_HOST, None),
            Some(MetaserverAction::ConnectTransient {
                login: Text(b"Alric".to_vec()),
                password: Text(b"secret123".to_vec()),
                guest: false,
                update_appearance: true,
            })
        );

        let guest_args =
            Args::try_parse_from(["mandrake", "--metaserver-room", "4", "--metaserver-guest"])
                .unwrap();
        assert_eq!(
            resolve_startup_connect_action(&guest_args, &saved, DEFAULT_METASERVER_HOST, None),
            Some(MetaserverAction::ConnectTransient {
                login: Text::default(),
                password: Text::default(),
                guest: true,
                update_appearance: false,
            })
        );

        let empty_sub = MetaserverSettings {
            update_appearance: false,
            ..MetaserverSettings::default()
        };
        assert_eq!(
            resolve_startup_connect_action(
                &room_only,
                &empty_sub,
                "META.BAGRADA.NET",
                Some((&saved, DEFAULT_METASERVER_HOST)),
            ),
            Some(MetaserverAction::ConnectTransient {
                login: Text(b"Alric".to_vec()),
                password: Text(b"secret123".to_vec()),
                guest: false,
                update_appearance: false,
            })
        );

        assert_eq!(
            resolve_startup_connect_action(
                &room_only,
                &empty_sub,
                DEFAULT_METASERVER_HOST,
                Some((&saved, "gos.example")),
            ),
            None,
            "must not reuse shared Myth II credentials against a different metaserver host"
        );

        let non_empty_unsaved = MetaserverSettings {
            login: Text(b"SubAccount".to_vec()),
            save_password: false,
            ..MetaserverSettings::default()
        };
        assert_eq!(
            resolve_startup_connect_action(
                &room_only,
                &non_empty_unsaved,
                DEFAULT_METASERVER_HOST,
                Some((&saved, DEFAULT_METASERVER_HOST)),
            ),
            None,
            "must not overwrite an explicit sub-game login that has no saved password"
        );

        assert_eq!(
            resolve_shared_m2_metaserver_host(&MetaserverSettings::default(), None),
            DEFAULT_METASERVER_HOST
        );
        assert_eq!(
            resolve_shared_m2_metaserver_host(
                &MetaserverSettings {
                    host_override: Some("custom.example:6322".to_owned()),
                    ..MetaserverSettings::default()
                },
                None,
            ),
            "custom.example"
        );
        assert_eq!(
            resolve_shared_m2_metaserver_host(
                &MetaserverSettings {
                    plugin: "GateofStormsNet".to_owned(),
                    ..MetaserverSettings::default()
                },
                None,
            ),
            ""
        );
    }
}

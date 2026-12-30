//! The control connection (`[control] bind`): a program on this machine, rather than a player,
//! owns the game. JSON, one object a line, over TCP; docs/server.md has the messages.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use mandrake_common::{game_options, mac_roman};
use mandrake_net::endpoint::Host;
use mandrake_net::game_description::{
    GAME_NAME_MAX, GameDescription, MAX_PLAYERS, MAX_PLUGINS, Plugin, PluginList,
};
use mandrake_net::ours::is_remote_bot_record;
use mandrake_net::player_data::until_nul;
use mandrake_tag::mesh_links::CampaignTags;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

const MAX_LINE: u64 = 64 * 1024;
const OUT_QUEUE: usize = 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const STATE_INTERVAL: Duration = Duration::from_millis(100);
const TICKS_A_SECOND: i32 = 30;
const NO_TIME_LIMIT: i32 = -1;
const CHAT_MAX: usize = 200;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    State,
    Maps,
    Game(GameChange),
    Start {
        #[serde(default)]
        drop_unready: bool,
    },
    Boot {
        player: u8,
    },
    Lock {
        locked: bool,
    },
    Password {
        password: String,
    },
    Say {
        text: String,
        #[serde(default)]
        player: Option<u8>,
        #[serde(default)]
        name: Option<String>,
    },
    End,
    Lobby,
    Close,
    /// Unit trades the server makes for team captains when a game starts: with `auto`, for every
    /// team a person captains, planned as the server's bots plan theirs. Captains can also ask with
    /// `/autotrade`, in the lobby or in planning time. `templates` are trades to make in place of
    /// the bots' plan, for teams whose army they fit (the website's templates mined from films), and
    /// `splits` how such teams share units out, which the server then does for the captain;
    /// each command replaces the last one's.
    Trades {
        auto: bool,
        #[serde(default)]
        templates: Vec<crate::trades::Template>,
        /// How teams with an army share units out, by team size: after the server makes a team's
        /// trade, or when the game has no trading, the captain's units are handed out that way.
        #[serde(default)]
        splits: Vec<crate::detach::Split>,
    },
    /// A `.bot` command (`arg` is what follows it): a player's, which the controller allows, or
    /// without `player` the controller's own, such as `max` to fill the map's empty starts. With a
    /// controller, players' own `.bot` commands go to it as chat and do nothing by themselves.
    Bots {
        #[serde(default)]
        player: Option<u8>,
        arg: String,
    },
    /// Shows the players as these aliases, dealt in join order, or with none as themselves.
    Anonymous {
        #[serde(default)]
        aliases: Option<Vec<AliasSpec>>,
    },
}

/// An alias for anonymous games. Colours are 0xRRGGBB.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AliasSpec {
    pub name: String,
    #[serde(default)]
    pub team: String,
    #[serde(default)]
    pub primary: u32,
    #[serde(default)]
    pub secondary: u32,
    #[serde(default = "no_caste")]
    pub caste: i16,
    #[serde(default)]
    pub coat_of_arms: u16,
}

fn no_caste() -> i16 {
    -1
}

const MAX_ALIASES: usize = 64;
const ALIAS_NAME_MAX: usize = 31;

impl AliasSpec {
    /// The aliases as the lobby uses them; None turns them off.
    pub fn to_aliases(
        specs: &Option<Vec<AliasSpec>>,
    ) -> Result<Option<Vec<mandrake_net::topology::Alias>>, String> {
        let Some(specs) = specs else {
            return Ok(None);
        };
        if specs.is_empty() || specs.len() > MAX_ALIASES {
            return Err(format!(
                "aliases: 1 to {MAX_ALIASES}, or none to show players as themselves"
            ));
        }
        let text = |s: &str, what: &str| {
            let b = mac_roman::encode(s);
            if b.len() > ALIAS_NAME_MAX || b.contains(&0) {
                return Err(format!(
                    "{what}: at most {ALIAS_NAME_MAX} characters of Mac Roman"
                ));
            }
            Ok(b)
        };
        let color = |rgb: u32| {
            let c = |shift: u32| ((rgb >> shift) & 0xff) as u16 * 0x101;
            [c(16), c(8), c(0), 0]
        };
        specs
            .iter()
            .map(|a| {
                let name = text(&a.name, "alias name")?;
                if name.is_empty() {
                    return Err("alias name: empty".to_owned());
                }
                let (p, q) = (color(a.primary), color(a.secondary));
                Ok(mandrake_net::topology::Alias {
                    name,
                    team_name: text(&a.team, "alias team")?,
                    colors: [p[0], p[1], p[2], p[3], q[0], q[1], q[2], q[3]],
                    caste: a.caste,
                    coat_of_arms: a.coat_of_arms,
                })
            })
            .collect::<Result<Vec<_>, String>>()
            .map(Some)
    }
}

/// The owner's Game Options; what isn't given stays as it is.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GameChange {
    pub name: Option<String>,
    pub map: Option<String>,
    pub plugins: Option<Vec<PluginChoice>>,
    pub game_type: Option<i16>,
    /// Seconds; 0 is no limit.
    pub time_limit: Option<i32>,
    pub planning_time: Option<i32>,
    pub difficulty: Option<i16>,
    pub max_players: Option<i16>,
    pub teams: Option<bool>,
    pub alliances: Option<bool>,
    pub unit_trading: Option<bool>,
    pub veterans: Option<bool>,
    pub show_enemy: Option<bool>,
    pub cooperative: Option<bool>,
    pub deathmatch: Option<bool>,
    pub tfl: Option<bool>,
    pub anti_clump: Option<bool>,
    /// A co-op game shows its prologue and epilogue.
    pub narration: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginChoice {
    pub name: String,
    #[serde(default)]
    pub checksum: Option<u32>,
}

const OPTION_BITS: [(&str, u32); 10] = [
    ("teams", game_options::TEAMS),
    ("alliances", game_options::ALLIANCES),
    ("unit_trading", game_options::UNIT_TRADING),
    ("veterans", game_options::VETERANS),
    ("show_enemy", game_options::SHOW_ENEMY),
    ("cooperative", game_options::COOPERATIVE),
    ("deathmatch", game_options::DEATHMATCH),
    ("tfl", game_options::TFL),
    ("anti_clump", game_options::ANTI_CLUMP),
    ("narration", game_options::NARRATION),
];

impl GameChange {
    /// `d` with the change made. The caller still checks it as it does a player's.
    pub fn apply(&self, d: &GameDescription, game_dir: &Path) -> Result<GameDescription, String> {
        let mut d = d.clone();
        if let Some(name) = &self.name {
            let name = mac_roman::encode(name);
            if name.is_empty() || name.len() >= GAME_NAME_MAX || name.contains(&0) {
                return Err(format!(
                    "name: 1 to {} characters of Mac Roman",
                    GAME_NAME_MAX - 1
                ));
            }
            d.game_name = name;
        }
        if let Some(map) = &self.map {
            let tag = mac_roman::encode(map);
            d.parameters.mesh = tag
                .try_into()
                .map_err(|_| format!("map {map:?}: a four-character tag"))?;
            d.map_name = Vec::new();
            if self.plugins.is_none() {
                d.plugins = mandrake_session::net::plugins_for_map(&[]);
            }
        }
        if let Some(chosen) = &self.plugins {
            if chosen.len() >= MAX_PLUGINS {
                return Err(format!("at most {} plugins", MAX_PLUGINS - 1));
            }
            let plugins = chosen
                .iter()
                .map(|p| installed_plugin(game_dir, p))
                .collect::<Result<Vec<_>, _>>()?;
            d.plugins = mandrake_session::net::plugins_for_map(&plugins);
            if PluginList::read(&d.plugins.to_bytes()).ok().as_ref() != Some(&d.plugins) {
                return Err("the plugins' names don't fit in a game description".into());
            }
        }
        let p = &mut d.parameters;
        p.plugin_count = d.plugins.0.len() as u16;
        if let Some(t) = self.game_type {
            if !(0..=15).contains(&t) {
                return Err(format!("game_type {t}: 0 to 15"));
            }
            p.game_type = t;
        }
        if let Some(s) = self.time_limit {
            p.time_limit = if s == 0 { NO_TIME_LIMIT } else { ticks(s)? };
        }
        if let Some(s) = self.planning_time {
            // Myth's host dialog offers up to ten minutes.
            if !(0..=600).contains(&s) {
                return Err(format!("planning_time {s}: 0 to 600 seconds"));
            }
            p.planning_time = ticks(s)?;
        }
        if let Some(v) = self.difficulty {
            if !(0..=4).contains(&v) {
                return Err(format!("difficulty {v}: 0 to 4"));
            }
            p.difficulty = v;
        }
        if let Some(n) = self.max_players {
            if !(2..=MAX_PLAYERS as i16).contains(&n) {
                return Err(format!("max_players {n}: 2 to {MAX_PLAYERS}"));
            }
            p.max_players = n;
        }
        let wanted = [
            self.teams,
            self.alliances,
            self.unit_trading,
            self.veterans,
            self.show_enemy,
            self.cooperative,
            self.deathmatch,
            self.tfl,
            self.anti_clump,
            self.narration,
        ];
        for ((_, bit), on) in OPTION_BITS.iter().zip(wanted) {
            match on {
                Some(true) => p.options |= bit,
                Some(false) => p.options &= !bit,
                None => {}
            }
        }
        p.options |= game_options::HOST_OBSERVER;
        Ok(d)
    }
}

fn ticks(seconds: i32) -> Result<i32, String> {
    seconds
        .checked_mul(TICKS_A_SECOND)
        .filter(|t| *t >= 0)
        .ok_or_else(|| format!("{seconds} seconds"))
}

fn installed_plugin(game_dir: &Path, choice: &PluginChoice) -> Result<Plugin, String> {
    let files = mandrake_tag::engine_tag_files(game_dir, &[choice.name.as_str()]);
    let missing = || format!("the plugin {:?} isn't on the server", choice.name);
    if !files.missing_plugins.is_empty() {
        return Err(missing());
    }
    let archive = files
        .paths
        .last()
        .and_then(|p| std::fs::File::open(p).ok())
        .and_then(|f| mandrake_tag::TagArchive::from_reader(Box::new(f)).ok())
        .ok_or_else(missing)?;
    let header = archive.header();
    let checksum = u32::from_be_bytes(header.checksum);
    if choice.checksum.is_some_and(|c| c != checksum) {
        return Err(format!(
            "the server's plugin {:?} has another checksum",
            choice.name
        ));
    }
    Ok(Plugin {
        checksum,
        name: mac_roman::encode(&choice.name),
        url: until_nul(&header.description).to_vec(),
    })
}

/// Every network map in the game folder, with what a [`GameChange`] needs to choose it. Campaign
/// levels, which network games play cooperatively, come last, with `"cooperative": true`.
pub fn maps(game_dir: &Path) -> Value {
    let tags = CampaignTags::open(game_dir);
    let catalog = mandrake_session::catalog::Catalog::from_tags(&tags);
    let installed: Vec<Plugin> = tags
        .plugins
        .iter()
        .map(|p| Plugin {
            checksum: p.checksum as u32,
            name: mac_roman::encode(&p.name),
            url: Vec::new(),
        })
        .collect();
    let versus = mandrake_session::net::net_mapsets(
        &catalog.net_mapsets,
        &installed,
        mandrake_session::catalog::ENTRY_NET_MASK,
        &catalog.net_max_teams,
    );
    let cooperative = mandrake_session::net::net_mapsets(
        &catalog.campaigns,
        &installed,
        mandrake_session::rules::ENTRY_SOLO,
        &catalog.net_max_teams,
    );
    let mut out = Vec::new();
    for (sets, coop) in [(&versus, false), (&cooperative, true)] {
        for set in sets {
            for map in &set.maps {
                let plugins = if map.plugins.is_empty() {
                    &set.plugins
                } else {
                    &map.plugins
                };
                let types = if coop {
                    Vec::new()
                } else {
                    let mask = mandrake_session::net::game_type_mask(map.flags);
                    (0..16)
                        .filter(|t| mask & (1 << t) != 0)
                        .collect::<Vec<u32>>()
                };
                let mut entry = json!({
                    "map": mac_roman::decode(&map.mesh.0),
                    "name": mac_roman::decode(until_nul(&map.name.0)),
                    "mapset": mac_roman::decode(until_nul(&set.name.0)),
                    "game_types": types,
                    "max_teams": map.max_teams,
                    "plugins": plugins.iter().map(plugin_json).collect::<Vec<_>>(),
                });
                if coop {
                    entry["cooperative"] = json!(true);
                }
                out.push(entry);
            }
        }
    }
    Value::Array(out)
}

fn plugin_json(p: &Plugin) -> Value {
    json!({ "name": mac_roman::decode(until_nul(&p.name)), "checksum": p.checksum })
}

pub fn state(host: &Host, phase: &str, games: u32, password: bool) -> Value {
    let d = host.lobby().description();
    let p = &d.parameters;
    let mut plugins = d.plugins.clone();
    plugins.remove_gameplay_versions();
    let mut game = json!({
        "name": mac_roman::decode(until_nul(&d.game_name)),
        "map": mac_roman::decode(&p.mesh),
        "map_name": mac_roman::decode(until_nul(&d.map_name)),
        "plugins": plugins.0.iter().map(plugin_json).collect::<Vec<_>>(),
        "game_type": p.game_type,
        "time_limit": if p.time_limit < 0 { 0 } else { p.time_limit / TICKS_A_SECOND },
        "planning_time": p.planning_time / TICKS_A_SECOND,
        "difficulty": p.difficulty,
        "max_players": p.max_players,
    });
    for (name, bit) in OPTION_BITS {
        game[name] = Value::Bool(p.options & bit != 0);
    }
    let players: Vec<Value> = host
        .topology()
        .joined()
        .filter(|p| p.id != 0)
        .map(|p| {
            json!({
                "id": p.id,
                "name": mac_roman::decode(until_nul(&p.data.appearance.name)),
                "real_name": mac_roman::decode(host.topology().real_name(p.id as u8).unwrap_or_default()),
                "team_name": mac_roman::decode(until_nul(&p.data.appearance.team_name)),
                "team": p.data.team,
                "ready": p.data.ready != 0,
                "bot": host.topology().is_bot(p.id as u8) || is_remote_bot_record(&p.data),
                "remote_bot": is_remote_bot_record(&p.data),
                "user_id": if p.data.metaserver != 0 { p.data.metaserver_id.max(0) } else { 0 },
            })
        })
        .collect();
    json!({
        "event": "state",
        "phase": phase,
        "games": games,
        "game": game,
        "players": players,
        "locked": !host.topology().accepting(),
        "anonymous": host.topology().anonymous(),
        "password": password,
    })
}

struct ActiveControlConn {
    id: u64,
    tx: SyncSender<String>,
    stream: TcpStream,
}

type Out = Arc<Mutex<Option<ActiveControlConn>>>;

fn lock(out: &Out) -> MutexGuard<'_, Option<ActiveControlConn>> {
    out.lock().unwrap_or_else(PoisonError::into_inner)
}

fn send(out: &Out, message: &Value) {
    let mut out = lock(out);
    if let Some(conn) = &*out
        && let Err(e) = conn.tx.try_send(message.to_string())
    {
        if matches!(e, TrySendError::Full(_)) {
            warn!("control: the controller doesn't read: disconnected");
        }
        let _ = conn.stream.shutdown(Shutdown::Both);
        *out = None;
    }
}

pub struct Request {
    id: Value,
    pub command: Command,
}

pub struct Control {
    requests: Receiver<Request>,
    out: Out,
    last: Value,
    checked: Option<Instant>,
    /// The controller has closed the server.
    pub closed: bool,
}

impl Control {
    pub fn listen(listener: TcpListener, game_dir: PathBuf) -> std::io::Result<Control> {
        Self::listen_with_timeouts(listener, game_dir, HEARTBEAT_INTERVAL, WRITE_TIMEOUT)
    }

    pub fn listen_with_timeouts(
        listener: TcpListener,
        game_dir: PathBuf,
        heartbeat_interval: Duration,
        write_timeout: Duration,
    ) -> std::io::Result<Control> {
        let (tx, requests) = mpsc::channel();
        let out: Out = Arc::default();
        let theirs = Arc::clone(&out);
        std::thread::Builder::new()
            .name("control".into())
            .spawn(move || {
                let mut next_conn_id = 0u64;
                for stream in listener.incoming() {
                    match stream {
                        Ok(s) => {
                            next_conn_id = next_conn_id.wrapping_add(1);
                            let conn_id = next_conn_id;
                            if let Some(prev) = lock(&theirs).take() {
                                info!("control: preempting existing controller connection");
                                let _ = prev.stream.shutdown(Shutdown::Both);
                            }
                            let dir = game_dir.clone();
                            let tx_req = tx.clone();
                            let out_slot = Arc::clone(&theirs);
                            let _ = std::thread::Builder::new()
                                .name(format!("control-conn-{conn_id}"))
                                .spawn(move || {
                                    serve(
                                        conn_id,
                                        s,
                                        &dir,
                                        &tx_req,
                                        &out_slot,
                                        heartbeat_interval,
                                        write_timeout,
                                    );
                                });
                        }
                        Err(e) => {
                            warn!("control: accept: {e}");
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })?;
        Ok(Control {
            requests,
            out,
            last: Value::Null,
            checked: None,
            closed: false,
        })
    }

    pub fn connected(&self) -> bool {
        lock(&self.out).is_some()
    }

    pub fn next_request(&mut self) -> Option<Request> {
        self.requests.try_recv().ok()
    }

    pub fn event(&self, event: Value) {
        send(&self.out, &event);
    }

    pub fn chat(&self, player: u8, text: &[u8]) {
        self.event(json!({
            "event": "chat",
            "player": player,
            "text": mac_roman::decode(until_nul(text)),
        }));
    }

    pub fn reply(&self, request: &Request, result: Result<Value, String>) {
        reply(&self.out, &request.id, result);
    }

    /// Sends the state when it isn't what the controller last had.
    pub fn update(&mut self, now: bool, make: impl FnOnce() -> Value) {
        if !now && self.checked.is_some_and(|t| t.elapsed() < STATE_INTERVAL) {
            return;
        }
        self.checked = Some(Instant::now());
        let state = make();
        if state != self.last {
            send(&self.out, &state);
            self.last = state;
        }
    }

    pub fn resend(&mut self) {
        self.last = Value::Null;
        self.checked = None;
    }
}

fn reply(out: &Out, id: &Value, result: Result<Value, String>) {
    send(
        out,
        &match result {
            Ok(result) => json!({ "reply": id, "ok": true, "result": result }),
            Err(why) => json!({ "reply": id, "ok": false, "error": why }),
        },
    );
}

fn serve(
    conn_id: u64,
    stream: TcpStream,
    game_dir: &Path,
    requests: &Sender<Request>,
    out: &Out,
    heartbeat_interval: Duration,
    write_timeout: Duration,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(write_timeout));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let Ok(ctrl_handle) = stream.try_clone() else {
        return;
    };
    let (tx, rx) = mpsc::sync_channel::<String>(OUT_QUEUE);
    let out_for_writer = Arc::clone(out);
    let writing = std::thread::spawn(move || {
        loop {
            match rx.recv_timeout(heartbeat_interval) {
                Ok(mut line) => {
                    line.push('\n');
                    if writer.write_all(line.as_bytes()).is_err() {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if writer.write_all(b"{\"event\":\"heartbeat\"}\n").is_err() {
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let mut slot = lock(&out_for_writer);
        if slot.as_ref().is_some_and(|c| c.id == conn_id) {
            *slot = None;
        }
        drop(slot);
        let _ = writer.shutdown(Shutdown::Both);
    });
    *lock(out) = Some(ActiveControlConn {
        id: conn_id,
        tx,
        stream: ctrl_handle,
    });
    info!("control: connected");
    let _ = requests.send(Request {
        id: Value::Null,
        command: Command::State,
    });
    let mut lines = BufReader::new(stream);
    loop {
        let mut line = Vec::new();
        match (&mut lines).take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(n) if n > 0 && line.ends_with(b"\n") => {}
            _ => break,
        }
        let Ok(Value::Object(mut fields)) = serde_json::from_slice::<Value>(&line) else {
            warn!("control: not a JSON object: disconnected");
            break;
        };
        let id = fields.remove("id").unwrap_or(Value::Null);
        match serde_json::from_value(Value::Object(fields)) {
            Ok(Command::Maps) => reply(out, &id, Ok(maps(game_dir))),
            Ok(command) => {
                if requests.send(Request { id, command }).is_err() {
                    break;
                }
            }
            Err(e) => reply(out, &id, Err(e.to_string())),
        }
    }
    {
        let mut slot = lock(out);
        if slot.as_ref().is_some_and(|c| c.id == conn_id) {
            *slot = None;
        }
    }
    let _ = lines.get_ref().shutdown(Shutdown::Both);
    let _ = writing.join();
    info!("control: disconnected");
}

/// A server line's text as the game sends it.
pub fn chat_text(text: &str) -> Vec<u8> {
    let mut text = mac_roman::encode(text);
    text.retain(|&c| c >= 0x20);
    text.truncate(CHAT_MAX);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bots_runs_a_players_bot_command() {
        let c: Command =
            serde_json::from_str(r#"{"cmd":"bots","player":3,"arg":"2 hard"}"#).unwrap();
        assert_eq!(
            c,
            Command::Bots {
                player: Some(3),
                arg: "2 hard".to_owned()
            }
        );
        let own: Command = serde_json::from_str(r#"{"cmd":"bots","arg":"max"}"#).unwrap();
        assert_eq!(
            own,
            Command::Bots {
                player: None,
                arg: "max".to_owned()
            }
        );
    }

    #[test]
    fn trades_turns_automatic_trades_on_or_off() {
        let c: Command = serde_json::from_str(r#"{"cmd":"trades","auto":true}"#).unwrap();
        assert_eq!(
            c,
            Command::Trades {
                auto: true,
                templates: Vec::new(),
                splits: Vec::new()
            }
        );
        assert!(serde_json::from_str::<Command>(r#"{"cmd":"trades"}"#).is_err());
        let c: Command = serde_json::from_str(
            r#"{"cmd":"trades","auto":false,"templates":[{"army":"dwar:2:0:4:1","counts":[3],"min_size":3}]}"#,
        )
        .unwrap();
        assert_eq!(
            c,
            Command::Trades {
                auto: false,
                templates: vec![crate::trades::Template {
                    army: "dwar:2:0:4:1".into(),
                    counts: vec![3],
                    min_size: 3
                }],
                splits: Vec::new()
            }
        );
        let c: Command = serde_json::from_str(
            r#"{"cmd":"trades","auto":true,"splits":[{"army":"owned:Thrall=4","size":2,"roles":[{"Thrall":2.5},{"Thrall":1.5}]}]}"#,
        )
        .unwrap();
        let Command::Trades { splits, .. } = c else {
            panic!("{c:?}")
        };
        assert_eq!(splits.len(), 1);
        assert_eq!((splits[0].size, splits[0].roles[1]["Thrall"]), (2, 1.5));
    }

    #[test]
    fn anonymous_takes_aliases_or_none() {
        let c: Command = serde_json::from_str(
            r#"{"cmd":"anonymous","aliases":[{"name":"Grim Wight","team":"The Grim Wights","primary":16711680,"caste":4}]}"#,
        )
        .unwrap();
        let Command::Anonymous { aliases } = &c else {
            panic!("{c:?}")
        };
        let a = &AliasSpec::to_aliases(aliases).unwrap().unwrap()[0];
        assert_eq!(
            (a.name.as_slice(), a.caste, a.coat_of_arms),
            (&b"Grim Wight"[..], 4, 0)
        );
        assert_eq!(a.colors, [0xffff, 0, 0, 0, 0, 0, 0, 0]);
        let off: Command = serde_json::from_str(r#"{"cmd":"anonymous"}"#).unwrap();
        assert_eq!(off, Command::Anonymous { aliases: None });
        for bad in [
            r#"[]"#,
            r#"[{"name":""}]"#,
            r#"[{"name":"a name of more than thirty-one letters"}]"#,
        ] {
            let c: Command =
                serde_json::from_str(&format!(r#"{{"cmd":"anonymous","aliases":{bad}}}"#)).unwrap();
            let Command::Anonymous { aliases } = &c else {
                panic!()
            };
            assert!(AliasSpec::to_aliases(aliases).is_err(), "{bad}");
        }
    }

    fn description() -> GameDescription {
        mandrake_session::net::host_description(
            &mandrake_session::Text(b"Server".to_vec()),
            &mandrake_session::Text::default(),
            0,
        )
    }

    fn change(json: &str) -> GameChange {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_change_keeps_what_it_doesnt_name() {
        let before = description();
        let d = change(r#"{"map":"52ro","game_type":9,"time_limit":600,"teams":false}"#)
            .apply(&before, Path::new("."))
            .unwrap();
        assert_eq!(&d.parameters.mesh, b"52ro");
        assert_eq!(d.parameters.game_type, 9);
        assert_eq!(d.parameters.time_limit, 18_000);
        assert_eq!(d.parameters.options & game_options::TEAMS, 0);
        assert_ne!(d.parameters.options & game_options::HOST_OBSERVER, 0);
        assert_eq!(d.parameters.difficulty, before.parameters.difficulty);
        assert_eq!(d.game_name, before.game_name);
        assert_eq!(d.plugins, before.plugins, "only the gameplay version");
        let d = change(r#"{"time_limit":0,"planning_time":45,"narration":true}"#)
            .apply(&d, Path::new("."))
            .unwrap();
        assert_eq!(d.parameters.time_limit, NO_TIME_LIMIT);
        assert_eq!(d.parameters.planning_time, 45 * 30);
        assert_ne!(d.parameters.options & game_options::NARRATION, 0);
        assert_eq!(&d.parameters.mesh, b"52ro");
    }

    #[test]
    fn a_bad_change_is_refused() {
        for bad in [
            r#"{"map":"toolong"}"#,
            r#"{"name":""}"#,
            r#"{"name":"a name of more than thirty-one letters"}"#,
            r#"{"game_type":16}"#,
            r#"{"time_limit":-5}"#,
            r#"{"time_limit":2000000000}"#,
            r#"{"planning_time":601}"#,
            r#"{"max_players":17}"#,
            r#"{"difficulty":5}"#,
            r#"{"plugins":[{"name":"not here"}]}"#,
        ] {
            assert!(
                change(bad).apply(&description(), Path::new(".")).is_err(),
                "{bad}"
            );
        }
        assert!(serde_json::from_str::<GameChange>(r#"{"mapp":"52ro"}"#).is_err());
    }

    #[test]
    fn new_loopback_controller_preempts_previous_socket_and_receives_heartbeats() {
        use std::io::{BufRead, BufReader};
        use std::net::Ipv4Addr;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let control = Control::listen_with_timeouts(
            listener,
            PathBuf::from("."),
            Duration::from_millis(35),
            Duration::from_millis(80),
        )
        .unwrap();

        let client1 = TcpStream::connect(addr).unwrap();
        client1
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !control.connected() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }

        let client2 = TcpStream::connect(addr).unwrap();
        client2
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let mut reader1 = BufReader::new(client1);
        let mut drained = String::new();
        let mut saw_eof = false;
        for _ in 0..8 {
            drained.clear();
            match reader1.read_line(&mut drained) {
                Ok(0) => {
                    saw_eof = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => {
                    saw_eof = true;
                    break;
                }
            }
        }
        assert!(saw_eof, "first controller connection must be preempted");

        let mut reader2 = BufReader::new(client2);
        let mut line = String::new();
        let mut saw_heartbeat = false;
        for _ in 0..6 {
            line.clear();
            let n = reader2.read_line(&mut line).unwrap();
            if n > 0 && line.contains("\"event\":\"heartbeat\"") {
                saw_heartbeat = true;
                break;
            }
        }
        assert!(
            saw_heartbeat,
            "active controller should receive heartbeat lines"
        );

        control.event(json!({"event": "custom_ping"}));
        let mut saw_custom = false;
        for _ in 0..6 {
            line.clear();
            let n = reader2.read_line(&mut line).unwrap();
            if n > 0 && line.contains("\"event\":\"custom_ping\"") {
                saw_custom = true;
                break;
            }
        }
        assert!(saw_custom, "second controller should receive server events");
    }
}

use std::collections::{BTreeMap, BTreeSet};

use mandrake_common::game_options;
use mandrake_rec::writer::NewGameData;

use super::joiner::{Event, Joiner};
use crate::game_description::{GameDescription, NewGameError};
use crate::game_kind::GameKind;
use crate::lobby::{
    BarrierKind, ChatTo, FLAG_NO_TEAM_CHANGE, HostLobby, boot_unready, chat_message,
    configuration_broadcast, host_options_records, leave_every_team, restart_records,
};
use crate::midgame::{self, Catchup, Midgame};
use crate::netsave::{Progress, SavedGame};
use crate::ours::{Ours, SERVER_MARK};
use crate::player_data::{JoinRequest, PlayerData};
use crate::server::Server;
use crate::tfl::TflWireMode;
use crate::topology::{Denial, HOST_NET_ID, HostTopology, NET_LAYER_SENDER, Outgoing, Player};
use crate::wire::{
    Body, Chat, Command, Frame, Message, Splitter, TO_ALL, TO_HOST, WireError, encode_greeting,
};

pub const JOIN_REQUEST_TIMEOUT_MS: u64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    Accepted { id: u8 },
    Refused,
    Joined { id: u8, name: Vec<u8> },
    Denied { id: u8, denial: Denial },
    PlayerChanged { id: u8 },
    PlayerLeft { id: u8, joined: bool, arrived: bool },
    ConfigurationRequest { from: u8, code: u16, value: u32 },
    Arrived { id: u8 },
    CaughtUp { id: u8, tick: i32 },
    Ours { from: u8, ours: Ours },
    BarrierDone { kind: BarrierKind },
    ServerStarted,
    ServerStopped,
    Chat { from: u8, chat: Chat },
    RecordRefused { from: u8, id: u16 },
    NotRelayed { from: u8, to: u8, kind: u16 },
    CommandRefused { from: u8, kind: u8 },
    Undecoded { id: u8, error: WireError },
    StreamError { id: u8, error: WireError },
}

#[derive(Debug, Clone)]
pub struct HostOptions {
    pub player: JoinRequest,
    pub password: Vec<u8>,
    pub description: GameDescription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMode {
    pub use_greeting: bool,
    pub on_metaserver: bool,
    pub kind: Option<GameKind>,
    pub tfl_wire: TflWireMode,
}

impl Default for HostMode {
    fn default() -> Self {
        Self::LAN
    }
}

impl HostMode {
    pub const LAN: Self = Self {
        use_greeting: true,
        on_metaserver: false,
        kind: None,
        tfl_wire: TflWireMode::Mandrake,
    };
    pub const METASERVER: Self = Self {
        use_greeting: false,
        on_metaserver: true,
        kind: None,
        tfl_wire: TflWireMode::Mandrake,
    };

    pub const fn tfl(tfl_wire: TflWireMode) -> Self {
        Self {
            use_greeting: true,
            on_metaserver: false,
            kind: Some(GameKind::Tfl),
            tfl_wire,
        }
    }

    pub const fn tfl_metaserver(tfl_wire: TflWireMode) -> Self {
        Self::METASERVER
            .with_kind(GameKind::Tfl)
            .with_tfl_wire(tfl_wire)
    }

    pub const fn with_kind(mut self, kind: GameKind) -> Self {
        self.kind = Some(kind);
        self
    }

    pub const fn with_tfl_wire(mut self, tfl_wire: TflWireMode) -> Self {
        self.tfl_wire = tfl_wire;
        self
    }
}

const MAX_UNDECODED_PER_PEER: usize = 32;

const MAX_PEER_OUT_BYTES: usize = 256 * 1024;
const DEDICATED_CMD_BYTES_BURST: u64 = 8 * 1024;
const DEDICATED_CMD_BYTES_PER_SEC: u64 = 4 * 1024;
const DEDICATED_CMD_COUNT_BURST: u64 = 32;
const DEDICATED_CMD_COUNT_PER_SEC: u64 = 20;
const DEDICATED_CHAT_BYTES_BURST: u64 = 4 * 1024;
const DEDICATED_CHAT_BYTES_PER_SEC: u64 = 2 * 1024;
const DEDICATED_CHAT_COUNT_BURST: u64 = 10;
const DEDICATED_CHAT_COUNT_PER_SEC: u64 = 4;

#[derive(Debug, Clone, Copy)]
struct RateBucket {
    milli_tokens: u64,
    milli_capacity: u64,
    per_sec: u64,
    last_ms: Option<u64>,
}

impl RateBucket {
    const fn new(capacity: u64, per_sec: u64) -> Self {
        let milli_capacity = capacity * 1000;
        Self {
            milli_tokens: milli_capacity,
            milli_capacity,
            per_sec,
            last_ms: None,
        }
    }

    fn refill(&mut self, now_ms: u64) {
        if let Some(prev) = self.last_ms {
            let elapsed = now_ms.saturating_sub(prev);
            let gain = elapsed.saturating_mul(self.per_sec);
            self.milli_tokens = self
                .milli_tokens
                .saturating_add(gain)
                .min(self.milli_capacity);
        }
        self.last_ms = Some(now_ms);
    }

    fn can_take(&self, cost: u64) -> bool {
        cost.saturating_mul(1000) <= self.milli_tokens
    }

    fn debit(&mut self, cost: u64) {
        self.milli_tokens = self.milli_tokens.saturating_sub(cost.saturating_mul(1000));
    }
}

#[derive(Debug, Clone)]
struct Peer {
    splitter: Splitter,
    out: Vec<u8>,
    udp_port: Option<u16>,
    arrived_ms: Option<u64>,
    accepted_ms: Option<u64>,
    undecoded: usize,
    closing: bool,
    overflowed: bool,
    cmd_bytes: RateBucket,
    cmd_count: RateBucket,
    chat_bytes: RateBucket,
    chat_count: RateBucket,
}

impl Peer {
    fn new(use_greeting: bool, greeting: Option<u16>) -> Peer {
        let splitter = if use_greeting {
            Splitter::with_greeting()
        } else {
            Splitter::without_greeting()
        };
        let out = if use_greeting {
            greeting
                .map(|p| encode_greeting(p).to_vec())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Peer {
            splitter,
            out,
            udp_port: None,
            arrived_ms: None,
            accepted_ms: None,
            undecoded: 0,
            closing: false,
            overflowed: false,
            cmd_bytes: RateBucket::new(DEDICATED_CMD_BYTES_BURST, DEDICATED_CMD_BYTES_PER_SEC),
            cmd_count: RateBucket::new(DEDICATED_CMD_COUNT_BURST, DEDICATED_CMD_COUNT_PER_SEC),
            chat_bytes: RateBucket::new(DEDICATED_CHAT_BYTES_BURST, DEDICATED_CHAT_BYTES_PER_SEC),
            chat_count: RateBucket::new(DEDICATED_CHAT_COUNT_BURST, DEDICATED_CHAT_COUNT_PER_SEC),
        }
    }

    fn allow_command(&mut self, wire_bytes: usize, now_ms: u64) -> bool {
        self.cmd_bytes.refill(now_ms);
        self.cmd_count.refill(now_ms);
        let bytes = wire_bytes as u64;
        if !self.cmd_bytes.can_take(bytes) || !self.cmd_count.can_take(1) {
            return false;
        }
        self.cmd_bytes.debit(bytes);
        self.cmd_count.debit(1);
        true
    }

    fn allow_chat(&mut self, wire_bytes: usize, now_ms: u64) -> bool {
        self.chat_bytes.refill(now_ms);
        self.chat_count.refill(now_ms);
        let bytes = wire_bytes as u64;
        if !self.chat_bytes.can_take(bytes) || !self.chat_count.can_take(1) {
            return false;
        }
        self.chat_bytes.debit(bytes);
        self.chat_count.debit(1);
        true
    }
}

#[derive(Debug, Clone)]
pub struct Host {
    kind: GameKind,
    topology: HostTopology,
    lobby: HostLobby,
    server: Server,
    peers: BTreeMap<u8, Peer>,
    bots: BTreeMap<u8, Joiner>,
    bot_team_mode: bool,
    local: Joiner,
    udp_port: u16,
    events: Vec<HostEvent>,
    messages: Vec<Vec<u8>>,
    advertising: bool,
    after_game_ids: Option<Vec<u8>>,
    dedicated: bool,
    closed: bool,
    midgame: Midgame,
    saved: Option<SavedGame>,
    progress: Progress,
    server_hidden_from: BTreeSet<u8>,
    game_observers: BTreeSet<u8>,
    tfl_sim_players: usize,
    use_greeting: bool,
}

fn about_server(m: &Message) -> bool {
    let host = u16::from(HOST_NET_ID);
    match &m.body {
        Body::NewPlayer { id, .. } | Body::PlayerDeleted { id } => *id == host,
        Body::PlayerSyncData { id, .. } => *id == host,
        _ => false,
    }
}

fn is_private_bot_chat(chat: &Chat) -> bool {
    if chat.words[5] != crate::lobby::chat::PLAYER || chat.words[6] != u16::from(HOST_NET_ID) {
        return false;
    }
    let text = crate::player_data::until_nul(&chat.text);
    text == b".bot"
        || (text.starts_with(b".bot") && text.get(4).is_some_and(u8::is_ascii_whitespace))
}

const DESTINATION_AT: usize = 4;

fn dedicated_allows(m: &Message) -> bool {
    let to_host_player = m.to == HOST_NET_ID;
    match &m.body {
        Body::Chat(_) => true,
        Body::PlayerSyncData { .. } | Body::RequestMoreCommands => to_host_player,
        Body::Configuration { flags, .. } => to_host_player && flags & 1 != 0,
        _ => false,
    }
}

fn i16_at(p: &[u8], at: usize) -> Option<i16> {
    Some(i16::from_be_bytes(p.get(at..at + 2)?.try_into().ok()?))
}

fn u16_at(p: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(p.get(at..at + 2)?.try_into().ok()?))
}

fn skip_counted_array(p: &[u8], at: usize, elem_size: usize) -> Option<usize> {
    let count = usize::try_from(i16_at(p, at)?).ok()?;
    let bytes = count.checked_mul(elem_size)?;
    let end = at.checked_add(2)?.checked_add(bytes)?;
    (end <= p.len()).then_some(end)
}

fn valid_sync_formation(p: &[u8]) -> bool {
    if p.len() < 40 {
        return false;
    }
    let positive_fields = [0, 4, 8, 12, 22]
        .into_iter()
        .all(|off| i16_at(p, off).is_some_and(|v| v > 0));
    let nonzero_arcs = [26, 28]
        .into_iter()
        .all(|off| i16_at(p, off).is_some_and(|v| v != 0));
    positive_fields && nonzero_arcs
}

fn valid_detach_target(p: &[u8], sim_players: usize) -> bool {
    let Some(target) = i16_at(p, 2) else {
        return false;
    };
    if target != -1 && (target < 0 || (target as usize) >= sim_players) {
        return false;
    }
    skip_counted_array(p, 4, 2).is_some()
}

fn valid_dedicated_command(
    game: GameKind,
    c: &Command,
    sender_is_observer: bool,
    unit_trading: bool,
    sim_players: usize,
) -> bool {
    let p = &c.payload;
    match game {
        GameKind::Myth2 => match c.kind {
            2 => skip_counted_array(p, 4, 2).is_some(),
            3 => {
                let (Some(flags), Some(formation)) = (u16_at(p, 0), i16_at(p, 2)) else {
                    return false;
                };
                if flags & 8 != 0 && !matches!(formation, 0..=11 | 13) {
                    return false;
                }
                let Some(at) = skip_counted_array(p, 8, 2) else {
                    return false;
                };
                let Some(end) = skip_counted_array(p, at, 8) else {
                    return false;
                };
                if flags & 0x80 != 0 {
                    end.checked_add(8).is_some_and(|need| need <= p.len())
                } else {
                    true
                }
            }
            4 => skip_counted_array(p, 2, 2)
                .and_then(|at| skip_counted_array(p, at, 2))
                .is_some(),
            5 => skip_counted_array(p, 16, 2).is_some(),
            6 => skip_counted_array(p, 8, 2).is_some(),
            7 => skip_counted_array(p, 2, 2).is_some(),
            8 => skip_counted_array(p, 12, 2).is_some(),
            10 => p.len() >= 2,
            11 => valid_detach_target(p, sim_players),
            12 => !sender_is_observer && unit_trading && skip_counted_array(p, 2, 2).is_some(),
            13 => skip_counted_array(p, 2, 2).is_some(),
            14 => p.len() >= 8,
            15 => skip_counted_array(p, 2, 2).is_some(),
            16 => valid_sync_formation(p),
            17..=20 => skip_counted_array(p, 4, 2).is_some(),
            _ => false,
        },
        GameKind::Tfl => match c.kind {
            2 => skip_counted_array(p, 4, 2).is_some(),
            3 => {
                let (Some(flags), Some(formation)) = (u16_at(p, 0), u16_at(p, 2)) else {
                    return false;
                };
                let Some(at) = skip_counted_array(p, 8, 2) else {
                    return false;
                };
                let Some(wp_count) = i16_at(p, at) else {
                    return false;
                };
                if skip_counted_array(p, at, 8).is_none() {
                    return false;
                }
                if flags & 8 != 0 && (wp_count <= 0 || formation > 9) {
                    return false;
                }
                true
            }
            4 => skip_counted_array(p, 2, 2)
                .and_then(|at| skip_counted_array(p, at, 2))
                .is_some(),
            5 => skip_counted_array(p, 16, 2).is_some(),
            6 => skip_counted_array(p, 8, 2).is_some(),
            7 => skip_counted_array(p, 2, 2).is_some(),
            9 => p.len() >= 2,
            10 => valid_detach_target(p, sim_players),
            11 => !sender_is_observer && skip_counted_array(p, 2, 2).is_some(),
            12 => skip_counted_array(p, 2, 2).is_some(),
            _ => false,
        },
        GameKind::Myth3 => match c.kind {
            2 => skip_counted_array(p, 4, 2).is_some(),
            3 => {
                let (Some(flags), Some(formation)) = (u16_at(p, 0), i16_at(p, 2)) else {
                    return false;
                };
                if flags & 8 != 0 && !matches!(formation, 0..=11 | 13) {
                    return false;
                }
                let Some(at) = skip_counted_array(p, 8, 2) else {
                    return false;
                };
                let Some(end) = skip_counted_array(p, at, 8) else {
                    return false;
                };
                if flags & 0x80 != 0 {
                    end.checked_add(8).is_some_and(|need| need <= p.len())
                } else {
                    true
                }
            }
            4 => skip_counted_array(p, 2, 2)
                .and_then(|at| skip_counted_array(p, at, 2))
                .is_some(),
            5 => skip_counted_array(p, 16, 2).is_some(),
            6 | 7 => skip_counted_array(p, 8, 2).is_some(),
            8 => u16_at(p, 2).is_some_and(|len| {
                4usize
                    .checked_add(usize::from(len))
                    .is_some_and(|end| end <= p.len())
            }),
            9 => skip_counted_array(p, 12, 2).is_some(),
            11 => p.len() >= 2,
            12 => valid_detach_target(p, sim_players),
            13 => !sender_is_observer && unit_trading && skip_counted_array(p, 2, 2).is_some(),
            14 => skip_counted_array(p, 2, 2).is_some(),
            15 => p.len() >= 8,
            16 => skip_counted_array(p, 2, 2).is_some(),
            17 => valid_sync_formation(p),
            _ => false,
        },
    }
}

impl Host {
    pub fn new(options: HostOptions, udp_port: u16, now_ms: u64) -> Host {
        Self::new_with_mode(options, HostMode::LAN, udp_port, now_ms)
    }

    pub fn new_with_mode(options: HostOptions, mode: HostMode, udp_port: u16, now_ms: u64) -> Host {
        let HostOptions {
            mut player,
            password,
            description,
        } = options;
        let max = description.parameters.max_players.max(1) as usize;
        let dedicated = player.player.field_22 == SERVER_MARK;
        player.password = password.clone();
        if mode.on_metaserver {
            player.player.metaserver = 1;
        }
        if description.parameters.options & game_options::HOST_OBSERVER != 0 {
            player.player.flags |= FLAG_NO_TEAM_CHANGE;
        } else {
            player.player.flags &= !FLAG_NO_TEAM_CHANGE;
        }
        let kind = mode.kind.unwrap_or_else(|| {
            if mode.tfl_wire == TflWireMode::Stock15 {
                GameKind::Tfl
            } else {
                GameKind::of(&description)
            }
        });
        let mut local =
            Joiner::new_with_greeting(kind, player, udp_port, now_ms, mode.use_greeting);
        local.server = true;
        if mode.use_greeting {
            local.receive(&encode_greeting(udp_port));
        }
        let mut peers = BTreeMap::new();
        peers.insert(HOST_NET_ID, Peer::new(mode.use_greeting, None));
        Host {
            kind,
            topology: HostTopology::new_with_metaserver(max, password, mode.on_metaserver),
            lobby: HostLobby::new_as(kind, mode.tfl_wire, description),
            server: Server::new(kind),
            peers,
            bots: BTreeMap::new(),
            bot_team_mode: false,
            local,
            udp_port,
            events: Vec::new(),
            messages: Vec::new(),
            advertising: true,
            after_game_ids: None,
            dedicated,
            closed: false,
            midgame: Midgame::default(),
            saved: None,
            progress: Progress::default(),
            server_hidden_from: BTreeSet::new(),
            game_observers: BTreeSet::new(),
            tfl_sim_players: 0,
            use_greeting: mode.use_greeting,
        }
    }

    pub fn use_greeting(&self) -> bool {
        self.use_greeting
    }

    pub fn on_metaserver(&self) -> bool {
        self.topology.on_metaserver()
    }

    pub fn is_dedicated(&self) -> bool {
        self.dedicated
    }

    fn hides_server_from(&self, id: u8) -> bool {
        self.dedicated
            && self.kind() == GameKind::Tfl
            && id != HOST_NET_ID
            && self
                .topology
                .player(id)
                .is_some_and(|p| !crate::ours::is_mandrake_joiner_record(&p.data))
    }

    pub fn server_hidden_from(&self, id: u8) -> bool {
        self.server_hidden_from.contains(&id)
    }

    pub fn advertising(&self) -> bool {
        self.advertising
    }

    pub fn lan_answer(&self, at: std::net::SocketAddrV4) -> Option<crate::lan::Answer> {
        self.advertising.then(|| {
            crate::lan::Answer::new(*at.ip(), at.port(), &self.lobby.description().game_name)
        })
    }

    pub fn set_internal_messages(&mut self, messages: Vec<Vec<u8>>) {
        self.local.set_internal_messages(messages.clone());
        self.messages = messages;
    }

    pub fn accept(&mut self) -> Option<u8> {
        let greeting = self.use_greeting.then_some(self.udp_port);
        match self.topology.accept() {
            Some(id) => {
                self.peers
                    .insert(id, Peer::new(self.use_greeting, greeting));
                self.events.push(HostEvent::Accepted { id });
                Some(id)
            }
            None => {
                self.events.push(HostEvent::Refused);
                None
            }
        }
    }

    pub fn accept_outbound_peer(&mut self) -> Option<u8> {
        match self.topology.accept() {
            Some(id) => {
                self.peers.insert(id, Peer::new(false, None));
                self.events.push(HostEvent::Accepted { id });
                Some(id)
            }
            None => {
                self.events.push(HostEvent::Refused);
                None
            }
        }
    }

    pub fn receive(&mut self, id: u8, bytes: &[u8]) {
        if id != HOST_NET_ID
            && !self.bots.contains_key(&id)
            && let Some(p) = self.peers.get_mut(&id)
            && !p.closing
        {
            p.splitter.push(bytes);
        }
    }

    pub fn receive_at(&mut self, id: u8, bytes: &[u8], arrived_ms: u64) {
        self.receive(id, bytes);
        if id != HOST_NET_ID
            && !self.bots.contains_key(&id)
            && let Some(p) = self.peers.get_mut(&id)
            && !p.closing
        {
            p.arrived_ms = Some(arrived_ms);
        }
    }

    pub fn take_outgoing(&mut self, id: u8) -> Vec<u8> {
        match self.peers.get_mut(&id) {
            Some(p) if id != HOST_NET_ID && !self.bots.contains_key(&id) => {
                std::mem::take(&mut p.out)
            }
            _ => Vec::new(),
        }
    }

    pub fn peek_outgoing(&self, id: u8) -> &[u8] {
        match self.peers.get(&id) {
            Some(p) if id != HOST_NET_ID && !self.bots.contains_key(&id) => &p.out,
            _ => &[],
        }
    }

    pub fn consume_outgoing(&mut self, id: u8, n: usize) {
        if id != HOST_NET_ID
            && !self.bots.contains_key(&id)
            && let Some(p) = self.peers.get_mut(&id)
        {
            let n = n.min(p.out.len());
            if n == p.out.len() {
                p.out.clear();
            } else if n > 0 {
                p.out.drain(..n);
            }
        }
    }

    pub fn has_connection(&self, id: u8) -> bool {
        id != HOST_NET_ID
            && !self.bots.contains_key(&id)
            && self
                .peers
                .get(&id)
                .is_some_and(|p| !p.closing && !p.overflowed)
    }

    pub fn connection_lost(&mut self, id: u8) {
        if id == HOST_NET_ID || self.bots.contains_key(&id) {
            return;
        }
        if let Some(p) = self.peers.get_mut(&id)
            && p.splitter.pending() > 0
        {
            p.closing = true;
            return;
        }
        self.remove(id);
    }

    pub fn take_events(&mut self) -> Vec<HostEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn set_bot_evict_cap(&mut self, cap: Option<usize>) {
        self.topology.set_bot_evict_cap(cap);
    }

    pub fn bot_evict_cap(&self) -> Option<usize> {
        self.topology.bot_evict_cap()
    }

    pub fn is_bot(&self, id: u8) -> bool {
        self.bots.contains_key(&id)
    }

    pub fn bot_ids(&self) -> Vec<u8> {
        self.topology.bot_ids()
    }

    pub fn bot_team_mode(&self) -> bool {
        self.bot_team_mode
    }

    pub fn set_bot_team_mode(&mut self, teamed: bool) {
        let teams_enabled = self.lobby.description().parameters.options & game_options::TEAMS != 0;
        self.bot_team_mode = teamed && teams_enabled;
        self.sync_bot_team();
    }

    fn bot_target_team(&self, bots: &[u8]) -> i32 {
        let teams_enabled = self.lobby.description().parameters.options & game_options::TEAMS != 0;
        if self.bot_team_mode && teams_enabled && bots.len() >= 2 {
            i32::from(bots[0])
        } else {
            crate::player_data::NONE
        }
    }

    fn sync_bot_team(&mut self) {
        let teams_enabled = self.lobby.description().parameters.options & game_options::TEAMS != 0;
        if !teams_enabled {
            self.bot_team_mode = false;
        }
        let bots = self.bot_ids();
        let target_team = self.bot_target_team(&bots);
        let mut records = Vec::new();
        for id in bots {
            if let Some(p) = self.topology.player(id)
                && (p.data.team != target_team || p.data.team_locked != 1 || p.data.ready != 1)
            {
                let mut r = p.data.clone();
                r.net_id = i32::from(id);
                r.team = target_team;
                r.team_locked = 1;
                r.ready = 1;
                records.push(r);
            }
        }
        if !records.is_empty() {
            self.host_records(records);
        }
    }

    pub fn add_bot(&mut self, name: &[u8], colors: [u16; 8], now_ms: u64) -> Option<u8> {
        if self.server.is_running() || self.lobby.barrier().is_some() {
            return None;
        }
        let id = self.topology.accept_bot()?;
        let mut player = PlayerData::new(name, name, colors);
        player.net_id = i32::from(id);
        player.team = crate::player_data::NONE;
        player.team_locked = 1;
        player.ready = 1;
        player.metaserver = u8::from(self.topology.on_metaserver());
        player.metaserver_id = crate::player_data::NONE;
        player.field_22 = crate::ours::BOT_MARK;
        match self.kind {
            GameKind::Tfl => {
                player.version = crate::player_data::TFL_PLAYER_VERSION;
                player.build = crate::player_data::TFL_BUILD_NUMBER;
            }
            GameKind::Myth3 => {
                player.version = crate::player_data::M3_PLAYER_VERSION;
                player.build = crate::player_data::M3_BUILD_NUMBER;
            }
            GameKind::Myth2 => {}
        }
        let request = JoinRequest {
            name: name.to_vec(),
            password: self.topology.password().to_vec(),
            player,
        };
        let mut bot = Joiner::new_with_greeting(self.kind, request, 0, now_ms, false);
        bot.hello_sent = true;
        let up = bot.take_outgoing();
        let mut peer = Peer::new(false, None);
        peer.splitter.push(&up);
        self.peers.insert(id, peer);
        self.bots.insert(id, bot);
        self.read_peer(id, now_ms);
        self.drive_bots(now_ms);
        if self.topology.player(id).is_none() {
            self.remove(id);
            return None;
        }
        self.sync_bot_team();
        self.drive_bots(now_ms);
        Some(id)
    }

    pub fn remove_bot(&mut self, id: u8) -> bool {
        if !self.bots.contains_key(&id) {
            return false;
        }
        self.remove(id);
        true
    }

    pub fn send_bot_command(&mut self, bot_id: u8, kind: u8, payload: Vec<u8>) -> bool {
        let Some(bot) = self.bots.get_mut(&bot_id) else {
            return false;
        };
        bot.send_command(kind, payload)
    }

    fn drive_bots(&mut self, now_ms: u64) {
        if self.bots.is_empty() {
            return;
        }
        for pass in 0..4 {
            let bot_ids: Vec<u8> = self.bots.keys().copied().collect();
            let mut any_work = false;
            for id in bot_ids {
                let down = self
                    .peers
                    .get_mut(&id)
                    .map(|p| std::mem::take(&mut p.out))
                    .unwrap_or_default();
                if pass > 0 && down.is_empty() {
                    continue;
                }
                let reply = if let Some(bot) = self.bots.get_mut(&id) {
                    if !down.is_empty() {
                        bot.receive(&down);
                    }
                    let events = bot.poll(now_ms);
                    for ev in events {
                        match ev {
                            Event::Configuration {
                                flags: 0,
                                code: crate::lobby::code::START,
                                ..
                            } if !bot.in_game() => {
                                bot.new_map();
                            }
                            Event::BeginSync { .. } => {
                                let _ = bot.loaded();
                            }
                            _ => {}
                        }
                    }
                    bot.take_outgoing()
                } else {
                    Vec::new()
                };
                if !reply.is_empty() {
                    any_work = true;
                    if let Some(peer) = self.peers.get_mut(&id) {
                        peer.splitter.push(&reply);
                    }
                    self.read_peer(id, now_ms);
                } else if !down.is_empty() {
                    any_work = true;
                }
            }
            if !any_work {
                break;
            }
        }
    }

    pub fn poll(&mut self, now_ms: u64) -> Vec<Event> {
        let up = self.local.take_outgoing();
        if let Some(p) = self.peers.get_mut(&HOST_NET_ID) {
            p.splitter.push(&up);
        }
        let bot_ids: Vec<u8> = self.bots.keys().copied().collect();
        for id in bot_ids {
            if let Some(bot) = self.bots.get_mut(&id) {
                let bot_up = bot.take_outgoing();
                if !bot_up.is_empty()
                    && let Some(p) = self.peers.get_mut(&id)
                {
                    p.splitter.push(&bot_up);
                }
            }
        }
        let ids: Vec<u8> = self.peers.keys().copied().collect();
        for id in ids {
            self.read_peer(id, now_ms);
            if let Some(p) = self.peers.get_mut(&id) {
                p.arrived_ms = None;
            }
        }
        let closing: Vec<u8> = self
            .peers
            .iter()
            .filter_map(|(&id, p)| p.closing.then_some(id))
            .collect();
        for id in closing {
            self.remove(id);
        }
        self.drop_unjoined(now_ms);
        self.barrier_after_leaving(now_ms);
        if let Some(c) = self.server.idle(now_ms) {
            self.send_command(c);
        }
        self.ping(now_ms);
        self.stream_history(now_ms);
        self.drive_bots(now_ms);
        let overflowed: Vec<u8> = self
            .peers
            .iter()
            .filter_map(|(&id, p)| {
                (id != HOST_NET_ID && !self.bots.contains_key(&id) && p.overflowed).then_some(id)
            })
            .collect();
        for id in overflowed {
            self.remove(id);
        }
        let down = self
            .peers
            .get_mut(&HOST_NET_ID)
            .map(|p| std::mem::take(&mut p.out))
            .unwrap_or_default();
        self.local.receive(&down);
        let mut events = self.local.poll(now_ms);
        let latencies = self
            .topology
            .joined_ids()
            .into_iter()
            .filter_map(|id| Some((u16::from(id), self.server.latency(id)?)))
            .collect();
        self.local.set_latencies(latencies, &mut events);
        events
    }

    fn drop_unjoined(&mut self, now_ms: u64) {
        let mut late = Vec::new();
        for (&id, p) in self.peers.iter_mut() {
            if id == HOST_NET_ID
                || self.bots.contains_key(&id)
                || self.topology.player(id).is_some()
            {
                continue;
            }
            let since = *p.accepted_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= JOIN_REQUEST_TIMEOUT_MS {
                late.push(id);
            }
        }
        for id in late {
            self.remove(id);
        }
    }

    fn read_peer(&mut self, id: u8, now_ms: u64) {
        loop {
            let Some(peer) = self.peers.get_mut(&id) else {
                return;
            };
            let bytes = match peer.splitter.next_frame() {
                Ok(Some(Frame::Greeting(port))) => {
                    peer.udp_port = Some(port);
                    continue;
                }
                Ok(Some(Frame::Message(bytes))) => bytes,
                Ok(None) => return,
                Err(error) => {
                    self.events.push(HostEvent::StreamError { id, error });
                    if id != HOST_NET_ID {
                        self.remove(id);
                    }
                    return;
                }
            };
            let kind = self.kind();
            match Message::decode(&bytes).map(|m| kind.decoded(m)) {
                Ok(mut m) => {
                    m.from = id;
                    self.route(id, m, now_ms);
                }
                Err(error) => {
                    self.events.push(HostEvent::Undecoded { id, error });
                    if id != HOST_NET_ID
                        && let Some(peer) = self.peers.get_mut(&id)
                    {
                        peer.undecoded += 1;
                        if peer.undecoded >= MAX_UNDECODED_PER_PEER {
                            self.remove(id);
                            return;
                        }
                    }
                }
            }
        }
    }

    fn route(&mut self, from: u8, mut m: Message, now_ms: u64) {
        if self.dedicated && from != HOST_NET_ID && m.to != TO_HOST && !dedicated_allows(&m) {
            if self.topology.player(from).is_some() {
                self.events.push(HostEvent::NotRelayed {
                    from,
                    to: m.to,
                    kind: m.body.kind(),
                });
            }
            return;
        }
        if m.to != TO_HOST && self.topology.player(from).is_none() {
            return;
        }
        if self.dedicated
            && from != HOST_NET_ID
            && m.to != TO_HOST
            && let Body::Chat(chat) = &m.body
        {
            let wire_len =
                crate::wire::HEADER_SIZE + crate::wire::CHAT_FIXED_SIZE + chat.text.len() + 1;
            if !self
                .peers
                .get_mut(&from)
                .is_some_and(|p| p.allow_chat(wire_len, now_ms))
            {
                return;
            }
        }
        if from != HOST_NET_ID
            && let Body::Chat(chat) = &mut m.body
        {
            self.topology.disguise_chat(from, chat);
        }
        match m.to {
            TO_HOST => self.for_host(from, m, now_ms),
            TO_ALL => self.broadcast(&m),
            HOST_NET_ID => match &m.body {
                Body::PlayerSyncData { value, .. } => self.sync_data(from, *value, now_ms),
                Body::RequestMoreCommands => self.more_commands(from),
                Body::Configuration {
                    code: crate::lobby::code::SEAT,
                    value,
                    ..
                } if self.is_bot(from)
                    || (*value as i32 >= 0
                        && u8::try_from(*value as i32).is_ok_and(|t| self.is_bot(t))) => {}
                Body::Chat(chat) => {
                    if from != HOST_NET_ID {
                        self.events.push(HostEvent::Chat {
                            from,
                            chat: chat.clone(),
                        });
                    }
                    if !(self.dedicated && from != HOST_NET_ID && is_private_bot_chat(chat)) {
                        self.queue(HOST_NET_ID, &m);
                    }
                }
                _ => self.queue(HOST_NET_ID, &m),
            },
            to => {
                if self.topology.player(to).is_some() {
                    self.queue(to, &m);
                }
            }
        }
    }

    fn for_host(&mut self, from: u8, m: Message, now_ms: u64) {
        let joined = self.topology.player(from).is_some();
        match m.body {
            Body::JoinRequest { .. } if !joined => self.handle_join_request(from, &m.body),
            Body::PlayerDataChanged { id, player_data } if joined => {
                let own = id == u16::from(from);
                let changed = match u8::try_from(id) {
                    Ok(net_id) if self.dedicated && from != HOST_NET_ID && !own => self
                        .topology
                        .team_ended(from, net_id, &player_data)
                        .map(|out| (net_id, out)),
                    Ok(net_id) => self
                        .topology
                        .player_changed(net_id, &player_data)
                        .map(|out| (net_id, out)),
                    Err(_) => None,
                };
                if let Some((net_id, out)) = changed {
                    self.send_all(out);
                    self.events.push(HostEvent::PlayerChanged { id: net_id });
                } else if self.dedicated && from != HOST_NET_ID && !own {
                    self.events.push(HostEvent::RecordRefused { from, id });
                }
            }
            Body::Command(c) if joined => {
                if self.dedicated && from != HOST_NET_ID {
                    let wire_len = crate::wire::HEADER_SIZE
                        + crate::wire::COMMAND_HEADER_SIZE
                        + c.payload.len();
                    let arrived = self.lobby.arrived().contains(&from);
                    let unit_trading = self.lobby.description().parameters.options
                        & game_options::UNIT_TRADING
                        != 0;
                    let sender_is_observer = self.game_observers.contains(&from);
                    if !self.server.is_running()
                        || !arrived
                        || !valid_dedicated_command(
                            self.kind(),
                            &c,
                            sender_is_observer,
                            unit_trading,
                            self.sim_players(),
                        )
                    {
                        self.events
                            .push(HostEvent::CommandRefused { from, kind: c.kind });
                        return;
                    }
                    if !self
                        .peers
                        .get_mut(&from)
                        .is_some_and(|p| p.allow_command(wire_len, now_ms))
                    {
                        return;
                    }
                }
                let was_unused = self.server.history_unused();
                let c = self.server.stamp(from, c, now_ms);
                self.send_command(c);
                if !was_unused && self.server.history_unused() {
                    self.on_history_overflow();
                }
            }
            Body::ServerCommand(0) if from == HOST_NET_ID => {
                self.server.start(now_ms);
                self.events.push(HostEvent::ServerStarted);
            }
            Body::ServerCommand(1) if from == HOST_NET_ID => {
                self.server.stop();
                self.events.push(HostEvent::ServerStopped);
            }
            Body::Pong { sdl_ticks } if joined && from != HOST_NET_ID => {
                let arrived = self.peers.get(&from).and_then(|p| p.arrived_ms);
                self.server
                    .pong(from, sdl_ticks, arrived.map_or(now_ms, |at| at.min(now_ms)))
            }
            Body::Configuration { code, value, .. } if joined => {
                if code == crate::lobby::code::SEAT
                    && (self.is_bot(from)
                        || (value as i32 >= 0
                            && u8::try_from(value as i32).is_ok_and(|t| self.is_bot(t))))
                {
                    return;
                }
                self.events
                    .push(HostEvent::ConfigurationRequest { from, code, value });
            }
            Body::PlayerSyncData { value, .. } if joined => self.sync_data(from, value, now_ms),
            Body::SavedGameProgress { tick } if joined => self.progress.set(from, tick),
            Body::Ours(ours) if joined && from != HOST_NET_ID => {
                self.events.push(HostEvent::Ours { from, ours })
            }
            _ => {}
        }
    }

    fn handle_join_request(&mut self, from: u8, body: &Body) {
        let in_play = self.in_play();
        let gameplay = self.midgame.gameplay;
        let not_arrived = self
            .topology
            .joined_ids()
            .into_iter()
            .filter(|id| !self.lobby.arrived().contains(id))
            .count();
        let sim_players = self.midgame.sim_players();
        let check_myth2_version =
            (self.dedicated || !self.bots.is_empty()) && self.kind == GameKind::Myth2;
        let validated = self.topology.validate_join_request(from, body, |record| {
            if check_myth2_version
                && !crate::lobby::VERSION_RANGE.contains(&u32::from(record.version))
            {
                return Err(Denial::Version);
            }
            if !in_play {
                return Ok(());
            }
            midgame::check_join(record, gameplay, not_arrived, sim_players).map_err(Denial::Midgame)
        });
        let checked = validated.and_then(|(name, data)| {
            let is_new_human = from != HOST_NET_ID && !self.bots.contains_key(&from);
            if is_new_human
                && self.topology.active_seat_count() + 1 > self.topology.effective_limit()
            {
                if let Some(&evicted) = self.bots.keys().next_back() {
                    self.remove_bot(evicted);
                } else {
                    return Err(Denial::Full);
                }
            }
            Ok(self.topology.commit_join(from, name, data))
        });
        match checked {
            Ok(out) => {
                if self.hides_server_from(from) {
                    self.server_hidden_from.insert(from);
                }
                self.send_all(out);
                let name = self
                    .topology
                    .player(from)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                self.events.push(HostEvent::Joined { id: from, name });
                if in_play {
                    self.begin_midgame(from);
                } else {
                    let d = self.lobby.description_message();
                    self.broadcast(&d);
                    self.broadcast_saved_game();
                }
            }
            Err(denial) => {
                let body = denial.body_with(&self.messages);
                self.queue(from, &Message::new(from, NET_LAYER_SENDER, body));
                self.events.push(HostEvent::Denied { id: from, denial });
            }
        }
    }

    fn sync_data(&mut self, from: u8, value: u16, now_ms: u64) {
        if self.topology.player(from).is_none() {
            return;
        }
        if value & 1 != 0 && self.server.is_running() && self.midgame.start.is_some() {
            self.midgame_sync_data(from);
            return;
        }
        self.events.push(HostEvent::Arrived { id: from });
        let ids = self.topology.joined_ids();
        let done = self.lobby.sync_data(from, &ids);
        self.barrier_done(done, now_ms);
    }

    fn barrier_after_leaving(&mut self, now_ms: u64) {
        let ids = self.topology.joined_ids();
        let done = self.lobby.barrier_done(&ids);
        self.barrier_done(done, now_ms);
    }

    fn barrier_done(&mut self, done: Option<(BarrierKind, Vec<Message>)>, now_ms: u64) {
        if let Some((kind, entries)) = done {
            for e in &entries {
                self.broadcast(e);
            }
            self.events.push(HostEvent::BarrierDone { kind });
            if kind == BarrierKind::Start {
                self.server.start(now_ms);
                self.events.push(HostEvent::ServerStarted);
                self.enable_midgame_joining();
            }
        }
    }

    fn send_command(&mut self, c: Command) {
        let Ok(bytes) = Message::new(TO_ALL, HOST_NET_ID, Body::Command(c)).encode() else {
            return;
        };
        let arrived: Vec<u8> = self.lobby.arrived().iter().copied().collect();
        for to in arrived {
            if self.topology.player(to).is_some() {
                self.queue_encoded(to, &bytes);
            }
        }
    }

    fn queue_encoded(&mut self, to: u8, bytes: &[u8]) {
        let is_virtual = to == HOST_NET_ID || self.bots.contains_key(&to);
        if let Some(p) = self.peers.get_mut(&to) {
            if !is_virtual && p.out.len().saturating_add(bytes.len()) > MAX_PEER_OUT_BYTES {
                p.overflowed = true;
                return;
            }
            let start = p.out.len();
            p.out.extend_from_slice(bytes);
            p.out[start + DESTINATION_AT] = to;
        }
    }

    fn ping(&mut self, now_ms: u64) {
        if self.kind == GameKind::Tfl {
            return;
        }
        let ids = self.table_order();
        let Some((sdl_ticks, latencies)) = self.server.ping(now_ms, &ids, HOST_NET_ID) else {
            return;
        };
        let Ok(bytes) = Message::new(
            TO_ALL,
            HOST_NET_ID,
            Body::Ping {
                sdl_ticks,
                latencies,
            },
        )
        .encode() else {
            return;
        };
        for to in ids {
            let version = self.topology.player(to).map_or(0, |p| p.data.version);
            if to != HOST_NET_ID && version > game_options::VERSION_ID_NO_PINGS {
                self.queue_encoded(to, &bytes);
            }
        }
    }

    fn remove(&mut self, id: u8) {
        let was_bot = self.bots.remove(&id).is_some();
        if self.peers.remove(&id).is_none() && !was_bot {
            return;
        }
        self.server_hidden_from.remove(&id);
        self.game_observers.remove(&id);
        let arrived = self.lobby.arrived().contains(&id);
        self.lobby.remove(id);
        self.midgame.joining.remove(&id);
        let (player, out) = self.topology.remove(id);
        self.send_all(out);
        self.events.push(HostEvent::PlayerLeft {
            id,
            joined: player.is_some(),
            arrived,
        });
        if was_bot {
            self.sync_bot_team();
        }
    }

    fn queue(&mut self, to: u8, m: &Message) {
        if self.server_hidden_from.contains(&to) && about_server(m) {
            return;
        }
        let is_virtual = to == HOST_NET_ID || self.bots.contains_key(&to);
        let bytes = self.kind().encode(m);
        if let (Some(p), Ok(bytes)) = (self.peers.get_mut(&to), bytes) {
            if !is_virtual && p.out.len().saturating_add(bytes.len()) > MAX_PEER_OUT_BYTES {
                p.overflowed = true;
                return;
            }
            p.out.extend_from_slice(&bytes);
        }
    }

    fn send_all(&mut self, out: Vec<Outgoing>) {
        for (to, m) in out {
            self.queue(to, &m);
        }
    }

    pub(super) fn broadcast(&mut self, m: &Message) {
        let Ok(bytes) = self.kind().encode(m) else {
            return;
        };
        let hidden = about_server(m);
        for to in self.topology.joined_ids() {
            if hidden && self.server_hidden_from.contains(&to) {
                continue;
            }
            let is_virtual = to == HOST_NET_ID || self.bots.contains_key(&to);
            if let Some(p) = self.peers.get_mut(&to) {
                if !is_virtual && p.out.len().saturating_add(bytes.len()) > MAX_PEER_OUT_BYTES {
                    p.overflowed = true;
                    continue;
                }
                p.out.extend_from_slice(&bytes);
            }
        }
    }

    pub fn local(&self) -> &Joiner {
        &self.local
    }

    pub fn local_mut(&mut self) -> &mut Joiner {
        &mut self.local
    }

    pub fn topology(&self) -> &HostTopology {
        &self.topology
    }

    pub fn lobby(&self) -> &HostLobby {
        &self.lobby
    }

    pub fn take_round_trips(&mut self) -> Vec<(u8, u32, u32, u16)> {
        self.server.take_round_trips()
    }

    pub fn server(&self) -> &Server {
        &self.server
    }

    pub fn server_mut(&mut self) -> &mut Server {
        &mut self.server
    }

    fn sim_players(&self) -> usize {
        match self.kind() {
            GameKind::Myth2 => {
                let n = self.midgame.sim_players();
                if n > 0 {
                    n
                } else {
                    self.topology.joined_ids().len()
                }
            }
            GameKind::Tfl | GameKind::Myth3 => self.tfl_sim_players,
        }
    }

    fn on_history_overflow(&mut self) {
        if self.in_play() {
            self.topology.set_accepting(false);
            self.advertising = false;
            let joining: Vec<u8> = self.midgame.joining.keys().copied().collect();
            for id in joining {
                self.remove(id);
            }
        }
    }

    pub fn kind(&self) -> GameKind {
        self.kind
    }

    pub fn tfl_wire(&self) -> TflWireMode {
        self.lobby.tfl_wire()
    }

    pub fn tick(&self, now_ms: u64) -> i32 {
        self.server.tick(now_ms)
    }

    pub fn set_description(&mut self, description: GameDescription) {
        self.topology
            .set_max_players(description.parameters.max_players.max(1) as usize);
        self.lobby.set_description(description);
        let d = self.lobby.description_message();
        self.broadcast(&d);
        self.broadcast_saved_game();
        self.sync_bot_team();
    }

    pub fn send_description_to(&mut self, to: u8) {
        let mut d = self.lobby.description_message();
        d.to = to;
        self.queue(to, &d);
        if let Some(save) = &self.saved {
            let m = save.message(HOST_NET_ID);
            self.queue(to, &m);
        }
    }

    pub fn send_ours(&mut self, to: u8, ours: Ours) {
        if to != HOST_NET_ID {
            self.queue(to, &Message::new(to, HOST_NET_ID, Body::Ours(ours)));
        }
    }

    pub fn restart_game(&mut self) {
        if self.kind() == GameKind::Tfl {
            self.after_game_ids = Some(self.topology.joined_ids());
        }
        self.clear_ready();
        self.configure(crate::lobby::code::START, 0);
        self.lobby_opened();
    }

    fn lobby_opened(&mut self) {
        if self.lobby.kind() == GameKind::Tfl {
            return;
        }
        let d = self.lobby.reopen();
        self.broadcast(&d);
        let Some(me) = self.topology.player(HOST_NET_ID) else {
            return;
        };
        let mut record = me.data.clone();
        record.net_id = i32::from(HOST_NET_ID);
        if self.lobby.description().parameters.options & game_options::HOST_OBSERVER != 0 {
            record.flags |= FLAG_NO_TEAM_CHANGE;
        } else {
            record.flags &= !FLAG_NO_TEAM_CHANGE;
        }
        let mut records = vec![record];
        let bots = self.bot_ids();
        let target_team = self.bot_target_team(&bots);
        for id in bots {
            if let Some(p) = self.topology.player(id) {
                let mut r = p.data.clone();
                r.net_id = i32::from(id);
                r.ready = 1;
                r.team = target_team;
                r.team_locked = 1;
                records.push(r);
            }
        }
        self.host_records(records);
    }

    pub fn clear_ready(&mut self) {
        let players = self.table_players();
        self.host_records(restart_records(&players));
    }

    fn table_order(&self) -> Vec<u8> {
        let joined = self.topology.joined_ids();
        let mut ids: Vec<u8> = self
            .local
            .topology
            .list_order()
            .iter()
            .filter_map(|&id| u8::try_from(id).ok())
            .filter(|id| joined.contains(id))
            .collect();
        for id in joined {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    fn table_players(&self) -> Vec<Player> {
        self.table_order()
            .into_iter()
            .filter_map(|id| self.topology.player(id).cloned())
            .collect()
    }

    fn host_records(&mut self, records: Vec<PlayerData>) {
        for r in records {
            let id = r.net_id as u8;
            if let Some(out) = self.topology.player_changed(id, &r.to_bytes()) {
                self.send_all(out);
                self.events.push(HostEvent::PlayerChanged { id });
            }
        }
    }

    pub fn set_options(&mut self, description: GameDescription) {
        let old = self.lobby.description().parameters.options;
        let new = description.parameters.options;
        let players = self.table_players();
        self.host_records(host_options_records(
            &players,
            u16::from(HOST_NET_ID),
            old,
            new,
        ));
        self.set_description(description);
        self.clear_ready();
        if new & game_options::TEAMS == 0 {
            self.bot_team_mode = false;
            let players = self.table_players();
            self.host_records(leave_every_team(&players));
        }
        self.sync_bot_team();
    }

    pub fn configure(&mut self, code: u16, value: u32) {
        if code == crate::lobby::code::START && !self.server.is_running() {
            self.advertising = true;
            self.topology.set_accepting(true);
        }
        self.broadcast(&configuration_broadcast(code, value));
    }

    pub fn set_password(&mut self, password: Vec<u8>) {
        self.topology.set_password(password);
    }

    /// Shows the players as these aliases, or with None as themselves: in the lobby only, as
    /// everyone has to order the players alike when the game starts.
    pub fn set_aliases(&mut self, aliases: Option<Vec<crate::topology::Alias>>) {
        let out = self.topology.set_aliases(aliases);
        self.send_all(out);
        for id in self.topology.joined_ids() {
            if id != HOST_NET_ID {
                self.events.push(HostEvent::PlayerChanged { id });
            }
        }
    }

    pub fn set_accepting(&mut self, accepting: bool) {
        self.topology.set_accepting(accepting);
        self.closed = !accepting;
    }

    pub fn start(&mut self, machine_ticks: u32) {
        if let Some(v) = self.lobby.start_vets() {
            self.broadcast(&v);
        }
        let [description, start] = self.lobby.start(machine_ticks);
        self.broadcast(&description);
        self.broadcast_saved_game();
        self.broadcast(&start);
        self.server.new_game();
        self.progress.clear();
        if self.saved.is_some() {
            self.server.set_tick_override(Some(0));
        }
        self.midgame = self.start_midgame();
        self.game_observers.clear();
        if matches!(self.kind(), GameKind::Myth2 | GameKind::Myth3) {
            let first_observer = self
                .topology
                .joined()
                .find(|p| p.data.flags & FLAG_NO_TEAM_CHANGE != 0)
                .map(|p| i32::from(p.id));
            for p in self.topology.joined() {
                if (p.data.flags & FLAG_NO_TEAM_CHANGE != 0
                    || first_observer.is_some_and(|obs| p.data.team == obs))
                    && let Ok(id) = u8::try_from(p.id)
                {
                    self.game_observers.insert(id);
                }
            }
        }
        self.tfl_sim_players = match self.kind() {
            GameKind::Tfl => self
                .topology
                .joined()
                .filter(|p| !self.dedicated || p.id != u16::from(HOST_NET_ID))
                .count(),
            GameKind::Myth2 | GameKind::Myth3 => self.topology.joined().count(),
        };
        let keep_history = self.midgame.start.is_some()
            && !self.closed
            && midgame::reopens(&self.lobby.description().parameters, self.midgame.gameplay);
        self.server.set_keep_history(keep_history);
        self.topology.set_accepting(false);
        self.advertising = false;
    }

    fn broadcast_saved_game(&mut self) {
        if self.kind == GameKind::Tfl {
            return;
        }
        if let Some(save) = &self.saved {
            let m = save.message(HOST_NET_ID);
            self.broadcast(&m);
        }
    }

    pub fn set_saved_game(&mut self, saved: Option<SavedGame>) {
        let mut d = self.lobby.description().clone();
        if saved.is_some() {
            d.parameters.flags |= 1;
        } else {
            d.parameters.flags &= !1;
        }
        self.local.saved = saved.clone();
        self.saved = saved;
        self.set_description(d);
    }

    pub fn saved_game(&self) -> Option<&SavedGame> {
        self.saved.as_ref()
    }

    pub fn all_players_reached_game_time(&self, tick: i64) -> bool {
        self.progress
            .all_reached(&self.topology.joined_ids(), HOST_NET_ID, tick)
    }

    pub fn saved_game_progress(&self, id: u8) -> u32 {
        self.progress.of(id)
    }

    pub fn send_spoofed(&mut self, command: Command, tick: u32, now_ms: u64) {
        self.server.set_tick_override(Some(tick));
        let c = self.server.send_own(command, now_ms);
        self.send_command(c);
    }

    pub fn set_tick_override(&mut self, tick: Option<u32>) {
        self.server.set_tick_override(tick);
    }

    pub fn resume_clock_at(&mut self, tick: u32, now_ms: u64) {
        self.server.resume_at(tick, now_ms);
    }

    pub fn begin_barrier(&mut self, kind: BarrierKind) {
        if kind == BarrierKind::End && self.server.is_running() {
            self.server.stop();
            self.events.push(HostEvent::ServerStopped);
        }
        if kind == BarrierKind::End && self.midgame.start.is_some() {
            self.topology.set_accepting(false);
            self.advertising = false;
        }
        let m = self.lobby.begin_barrier(kind);
        self.broadcast(&m);
    }

    fn start_records(&self) -> Vec<PlayerData> {
        self.topology
            .joined()
            .map(|p| {
                let mut r = p.data.clone();
                r.ready = 1;
                r
            })
            .collect()
    }

    fn start_midgame(&self) -> Midgame {
        if matches!(self.lobby.kind(), GameKind::Tfl | GameKind::Myth3) {
            return Midgame::default();
        }
        let Some(local) = self.local.local_id() else {
            return Midgame::default();
        };
        let Ok(start) = crate::game_description::new_game_data(
            self.lobby.description(),
            &self.start_records(),
            i32::from(local),
        ) else {
            return Midgame::default();
        };
        let gameplay = midgame::game_gameplay(
            &self.lobby.description().parameters,
            &midgame::start_records(&start),
        );
        Midgame {
            start: Some(start),
            gameplay,
            ..Midgame::default()
        }
    }

    fn in_play(&self) -> bool {
        self.server.is_running() && self.midgame.start.is_some()
    }

    fn enable_midgame_joining(&mut self) {
        if self.midgame.start.is_none() || self.closed {
            return;
        }
        if midgame::reopens(&self.lobby.description().parameters, self.midgame.gameplay) {
            self.topology.set_accepting(true);
            self.advertising = true;
        }
    }

    fn begin_midgame(&mut self, id: u8) {
        if let Some(vets) = self.lobby.kept_vets() {
            let m = Message::new(id, HOST_NET_ID, Body::Vets(vets.to_vec()));
            self.queue(id, &m);
        }
        let mut d = self.lobby.description_message();
        d.to = id;
        self.queue(id, &d);
        if let Some(save) = &self.saved {
            let mut m = save.message(HOST_NET_ID);
            m.to = id;
            self.queue(id, &m);
        }
        if let Some(start) = &self.midgame.start {
            let m = midgame::begin_midgame(id, HOST_NET_ID, start);
            self.queue(id, &m);
        }
        self.queue(id, &Message::new(id, HOST_NET_ID, Body::BeginSyncData));
        self.midgame.joining.insert(id, None);
    }

    fn midgame_sync_data(&mut self, from: u8) {
        if self.lobby.arrived().contains(&from) {
            self.remove(from);
            return;
        }
        for id in self.table_order() {
            let m = Message::new(
                from,
                HOST_NET_ID,
                Body::PlayerSyncData {
                    id: u16::from(id),
                    value: 0,
                },
            );
            self.queue(from, &m);
        }
        let cursor = (!self.server.history().is_empty()).then_some(0);
        self.midgame.joining.insert(
            from,
            Some(Catchup {
                cursor,
                wants_more: true,
            }),
        );
    }

    fn more_commands(&mut self, from: u8) {
        if let Some(Some(c)) = self.midgame.joining.get_mut(&from)
            && c.cursor.is_some()
        {
            c.wants_more = true;
        }
    }

    fn stream_history(&mut self, now_ms: u64) {
        if !self.in_play() {
            return;
        }
        let order = self.table_order();
        for id in order {
            let Some(Some(c)) = self.midgame.joining.get(&id).copied() else {
                continue;
            };
            let (Some(cursor), true) = (c.cursor, c.wants_more) else {
                continue;
            };
            let (out, cursor) = midgame::batch(self.server.history(), cursor, id, HOST_NET_ID);
            for m in &out {
                self.queue(id, m);
            }
            self.midgame.joining.insert(
                id,
                Some(Catchup {
                    cursor,
                    wants_more: false,
                }),
            );
            if cursor.is_some() {
                continue;
            }
            self.midgame.joining.remove(&id);
            self.lobby.mark_arrived(id);
            let Some(record) = self.topology.player(id).map(|p| p.data.clone()) else {
                continue;
            };
            let options = self.lobby.description().parameters.options;
            if options & game_options::COOPERATIVE == 0 {
                self.game_observers.insert(id);
            }
            let c = self
                .server
                .send_own(midgame::add_player_command(id, &record, options), now_ms);
            let tick = c.tick;
            self.send_command(c);
            self.midgame.added += 1;
            self.events.push(HostEvent::CaughtUp { id, tick });
        }
    }

    pub fn catching_up(&self) -> Vec<u8> {
        self.midgame.joining.keys().copied().collect()
    }

    fn preview_lobby(&self, machine_ticks: u32) -> Option<(HostLobby, i32)> {
        let local = self.local.local_id()?;
        let mut lobby = self.lobby.clone();
        let _ = lobby.start_vets();
        let _ = lobby.start(machine_ticks);
        Some((lobby, i32::from(local)))
    }

    pub fn start_preview(&self, machine_ticks: u32) -> Option<Result<NewGameData, NewGameError>> {
        let (lobby, local) = self.preview_lobby(machine_ticks)?;
        Some(crate::game_description::new_game_data(
            lobby.description(),
            &self.start_records(),
            local,
        ))
    }

    pub fn tfl_start_preview(
        &self,
        machine_ticks: u32,
    ) -> Option<Result<mandrake_rec::tfl::TflNewGame, NewGameError>> {
        let (lobby, local) = self.preview_lobby(machine_ticks)?;
        Some(crate::tfl::new_game(
            lobby.description(),
            &self.start_records(),
            local,
        ))
    }

    pub fn m3_start_preview(
        &self,
        machine_ticks: u32,
    ) -> Option<Result<mandrake_rec::m3::M3RecordingHeader, NewGameError>> {
        let (lobby, local) = self.preview_lobby(machine_ticks)?;
        let records: Vec<PlayerData> = self
            .topology
            .joined()
            .map(|p| {
                let mut r = crate::lobby::record(p);
                r.ready = 1;
                r
            })
            .collect();
        Some(crate::m3::new_game(lobby.description(), &records, local))
    }

    pub fn set_vets(&mut self, initializers: Option<Vec<u8>>) {
        self.lobby.set_vets(initializers);
    }

    pub fn set_after_game(&mut self, after_game: bool) {
        let changed = self
            .after_game_ids
            .as_ref()
            .is_some_and(|ids| *ids != self.topology.joined_ids());
        let after_game = after_game && !(self.kind() == GameKind::Tfl && changed);
        let mut d = self.lobby.description().clone();
        if after_game {
            d.parameters.options |= game_options::CARRY_VETERANS;
        } else {
            d.parameters.options &= !game_options::CARRY_VETERANS;
        }
        self.lobby.set_description(d);
    }

    pub fn chat(&mut self, to: ChatTo, text: &[u8]) -> bool {
        self.local.chat(to, text)
    }

    pub fn chat_as(&mut self, name: &[u8], text: &[u8]) {
        self.chat_as_to(name, ChatTo::All, text);
    }

    pub fn chat_as_to(&mut self, name: &[u8], to: ChatTo, text: &[u8]) {
        let mut n = [0u8; 32];
        let len = name.len().min(31);
        n[..len].copy_from_slice(&name[..len]);
        self.local
            .send(&chat_message(HOST_NET_ID, &n, [0; 4], to, text));
    }

    pub fn kick(&mut self, id: u8) {
        if id != HOST_NET_ID {
            self.remove(id);
        }
    }

    pub fn boot(&mut self, id: u8) {
        let players = self.local.players();
        let lowered = boot_unready(&players, u16::from(HOST_NET_ID), i32::from(id));
        self.local.topology.lower_ready(&lowered);
        self.kick(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory_payload(projectile_def: i16, slot: i16, count: i16, units: &[u16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(6 + units.len() * 2);
        out.extend_from_slice(&projectile_def.to_be_bytes());
        out.extend_from_slice(&slot.to_be_bytes());
        out.extend_from_slice(&count.to_be_bytes());
        for &u in units {
            out.extend_from_slice(&u.to_be_bytes());
        }
        out
    }

    fn cmd(kind: u8, payload: Vec<u8>) -> Command {
        Command {
            tick: 0,
            kind,
            player: 1,
            payload,
        }
    }

    #[test]
    fn myth2_dedicated_allows_valid_inventory_commands() {
        for kind in [17u8, 18u8, 19u8, 20u8] {
            let empty = cmd(kind, inventory_payload(3, 0, 0, &[]));
            assert!(
                valid_dedicated_command(GameKind::Myth2, &empty, false, false, 2),
                "kind {kind} with 0 units should be valid"
            );
            let with_units = cmd(kind, inventory_payload(3, 1, 2, &[10, 20]));
            assert!(
                valid_dedicated_command(GameKind::Myth2, &with_units, false, false, 2),
                "kind {kind} with 2 units should be valid"
            );
        }
    }

    #[test]
    fn myth2_dedicated_rejects_truncated_or_negative_inventory_commands() {
        for kind in [17u8, 18u8, 19u8, 20u8] {
            for short in [vec![], vec![0, 1, 0, 2], vec![0, 1, 0, 2, 0]] {
                let c = cmd(kind, short);
                assert!(
                    !valid_dedicated_command(GameKind::Myth2, &c, false, false, 2),
                    "truncated header for kind {kind} must fail"
                );
            }
            let truncated_units = cmd(kind, inventory_payload(3, 1, 2, &[10]));
            assert!(
                !valid_dedicated_command(GameKind::Myth2, &truncated_units, false, false, 2),
                "truncated unit list for kind {kind} must fail"
            );
            let mut one_byte_short = inventory_payload(3, 1, 2, &[10, 20]);
            one_byte_short.pop();
            assert!(
                !valid_dedicated_command(
                    GameKind::Myth2,
                    &cmd(kind, one_byte_short),
                    false,
                    false,
                    2
                ),
                "odd-byte truncated unit list for kind {kind} must fail"
            );
            let negative_count = cmd(kind, inventory_payload(3, 1, -1, &[]));
            assert!(
                !valid_dedicated_command(GameKind::Myth2, &negative_count, false, false, 2),
                "negative unit count for kind {kind} must fail"
            );
        }
    }

    #[test]
    fn tfl_dedicated_validates_unit_adjustment_command() {
        let mut valid_payload = vec![0u8, 0];
        valid_payload.extend_from_slice(&2i16.to_be_bytes());
        valid_payload.extend_from_slice(&4i16.to_be_bytes());
        valid_payload.extend_from_slice(&2i16.to_be_bytes());
        let valid = cmd(11, valid_payload);
        assert!(valid_dedicated_command(
            GameKind::Tfl,
            &valid,
            false,
            true,
            2
        ));
        assert!(!valid_dedicated_command(
            GameKind::Tfl,
            &valid,
            true,
            true,
            2
        ));
        let truncated = cmd(11, vec![0, 0, 0, 2, 0, 4]);
        assert!(!valid_dedicated_command(
            GameKind::Tfl,
            &truncated,
            false,
            true,
            2
        ));
        let negative = cmd(11, vec![0, 0, 0xff, 0xff]);
        assert!(!valid_dedicated_command(
            GameKind::Tfl,
            &negative,
            false,
            true,
            2
        ));
    }

    #[test]
    fn non_myth2_dedicated_does_not_accept_myth2_inventory_payloads() {
        let valid_m2 = inventory_payload(3, 1, 1, &[42]);
        for kind in [17u8, 18u8, 19u8, 20u8] {
            assert!(!valid_dedicated_command(
                GameKind::Tfl,
                &cmd(kind, valid_m2.clone()),
                false,
                false,
                2
            ));
        }
        for kind in [18u8, 19u8, 20u8] {
            assert!(!valid_dedicated_command(
                GameKind::Myth3,
                &cmd(kind, valid_m2.clone()),
                false,
                false,
                2
            ));
        }
    }

    #[test]
    fn bot_team_mode_teams_bots_promotes_captain_disbands_on_teams_off_and_blocks_humans() {
        let mut parameters = crate::game_description::GameParameters::read(
            &[0; crate::game_description::PARAMETERS_SIZE],
        );
        parameters.max_players = 8;
        parameters.options = game_options::HOST_OBSERVER | game_options::TEAMS;
        parameters.mesh = *b"wabe";
        let desc = GameDescription {
            parameters,
            plugins: crate::game_description::PluginList::default(),
            foundation_checksum: 0,
            field_230: 0,
            flags: 0,
            player_count: 0,
            game_name: b"Server".to_vec(),
            map_name: Vec::new(),
        };
        let mut host_player = PlayerData::new(b"Server", b"Server", [0; 8]);
        host_player.field_22 = SERVER_MARK;
        let mut host = Host::new(
            HostOptions {
                player: JoinRequest {
                    name: b"Server".to_vec(),
                    password: Vec::new(),
                    player: host_player,
                },
                password: Vec::new(),
                description: desc.clone(),
            },
            3453,
            0,
        );
        let _ = host.poll(0);

        let human_id = host.accept().unwrap();
        let mut human_pd = PlayerData::new(b"Human", b"Human", [0; 8]);
        human_pd.net_id = i32::from(human_id);
        let join = Message::new(
            TO_HOST,
            human_id,
            JoinRequest {
                name: b"Human".to_vec(),
                password: Vec::new(),
                player: human_pd.clone(),
            }
            .to_body(),
        );
        host.receive(human_id, &encode_greeting(3454));
        host.receive(human_id, &join.encode().unwrap());
        let _ = host.poll(10);

        host.set_bot_team_mode(true);
        assert!(host.bot_team_mode());

        let b1 = host.add_bot(b"[Bot] A", [0; 8], 20).unwrap();
        assert_eq!(
            host.topology().player(b1).unwrap().data.team,
            crate::player_data::NONE,
            "a single bot stays solo until a second bot joins"
        );

        let b2 = host.add_bot(b"[Bot] B", [0; 8], 30).unwrap();
        let b3 = host.add_bot(b"[Bot] C", [0; 8], 40).unwrap();
        for id in [b1, b2, b3] {
            let d = &host.topology().player(id).unwrap().data;
            assert_eq!(d.team, i32::from(b1));
            assert_eq!(d.team_locked, 1);
            assert_eq!(d.ready, 1);
        }

        // Human attempting to join bot team via PlayerDataChanged is refused.
        let mut spoof = host.topology().player(human_id).unwrap().data.clone();
        spoof.team = i32::from(b1);
        let spoof_msg = Message::new(
            TO_HOST,
            human_id,
            Body::PlayerDataChanged {
                id: u16::from(human_id),
                player_data: spoof.to_bytes().to_vec(),
            },
        );
        host.receive(human_id, &spoof_msg.encode().unwrap());
        let _ = host.poll(50);
        assert_eq!(
            host.topology().player(human_id).unwrap().data.team,
            crate::player_data::NONE
        );

        // Human attempting to join bot team via SEAT is ignored.
        let _ = host.take_events();
        let seat_msg = Message::new(
            HOST_NET_ID,
            human_id,
            Body::Configuration {
                flags: 1,
                code: crate::lobby::code::SEAT,
                value: u32::from(b1),
            },
        );
        host.receive(human_id, &seat_msg.encode().unwrap());
        let _ = host.poll(60);
        assert!(host.take_events().iter().all(|e| !matches!(
            e,
            HostEvent::ConfigurationRequest {
                code: crate::lobby::code::SEAT,
                ..
            }
        )));

        // Removing bot captain promotes b2 as captain for [b2, b3].
        assert!(host.remove_bot(b1));
        for id in [b2, b3] {
            let d = &host.topology().player(id).unwrap().data;
            assert_eq!(d.team, i32::from(b2));
            assert_eq!(d.team_locked, 1);
            assert_eq!(d.ready, 1);
        }

        // Postgame lobby reopen preserves bot team.
        host.restart_game();
        for id in [b2, b3] {
            let d = &host.topology().player(id).unwrap().data;
            assert_eq!(d.team, i32::from(b2));
            assert_eq!(d.team_locked, 1);
            assert_eq!(d.ready, 1);
        }

        // Turning off TEAMS disbands bot team and clears bot_team_mode.
        let mut no_teams = desc;
        no_teams.parameters.options &= !game_options::TEAMS;
        host.set_options(no_teams);
        assert!(!host.bot_team_mode());
        for id in [b2, b3] {
            let d = &host.topology().player(id).unwrap().data;
            assert_eq!(d.team, crate::player_data::NONE);
            assert_eq!(d.team_locked, 1);
            assert_eq!(d.ready, 1);
        }
    }
}

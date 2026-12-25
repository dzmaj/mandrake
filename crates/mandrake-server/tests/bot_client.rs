use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use mandrake_common::game_options::{COOPERATIVE, HOST_OBSERVER, TEAMS};
use mandrake_net::endpoint::{Endpoint, HostEvent, HostMode, HostOptions};
use mandrake_net::game_description::{FLAG_PASSWORD, GameDescription, PluginList};
use mandrake_net::game_kind::GameKind;
use mandrake_net::metaserver::client::{LoginConfig, MetaserverClient, MetaserverEvent};
use mandrake_net::metaserver::wire::{MetaserverGameBlob, MetaserverPlayerData};
use mandrake_net::ours::{Ours, REMOTE_BOT_MARK, SERVER_MARK, is_bot_record, is_remote_bot_record};
use mandrake_net::player_data::{
    JoinRequest, M3_BUILD_NUMBER, M3_PLAYER_VERSION, NONE, PlayerData, TFL_PLAYER_VERSION,
};
use mandrake_net::tfl::TflWireMode;
use mandrake_server::bot::BotDifficulty;
use mandrake_server::bot_client::{
    BotClientConfig, BotExitCode, CliParseResult, MetaserverLookup, parse_cli_args_with_env,
    resolve_metaserver_target, run,
};
use mandrake_server::config::DEFAULT_TFL_DATA_WORDS;
use mandrake_server::metaserver::{AccountConfig, MetaserverConfig, MetaserverHandle, RoomConfig};
use mandrake_server::owner::Owner;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_empty_dir(tag: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "mandrake-bot-test-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_owned()).collect()
}

fn host_player_data(kind: GameKind, dedicated: bool) -> PlayerData {
    let mut player = PlayerData::new(b"Host", b"Host", [0; 8]);
    if dedicated {
        player.field_22 = SERVER_MARK;
    }
    match kind {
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
    player
}

fn host_description(
    kind: GameKind,
    password: &str,
    options: u32,
    dedicated: bool,
) -> GameDescription {
    let mut d = match kind {
        GameKind::Myth2 => mandrake_session::net::host_description(
            &mandrake_session::Text(b"Test Lobby".to_vec()),
            &mandrake_session::Text(password.as_bytes().to_vec()),
            0,
        ),
        GameKind::Tfl => mandrake_session::net::tfl_host_description(
            &mandrake_session::Text(b"Test TFL".to_vec()),
            &mandrake_session::Text(password.as_bytes().to_vec()),
            DEFAULT_TFL_DATA_WORDS,
        ),
        GameKind::Myth3 => mandrake_session::net::m3_host_description(
            &mandrake_session::Text(b"Test M3".to_vec()),
            &mandrake_session::Text(password.as_bytes().to_vec()),
            0x1234_5678,
            None,
            PluginList::default(),
        ),
    };
    d.parameters.mesh = *b"85gi";
    d.parameters.max_players = 16;
    d.parameters.options = options;
    if dedicated && kind == GameKind::Myth2 {
        d.parameters.options |= HOST_OBSERVER;
    }
    if password.is_empty() {
        d.flags &= !FLAG_PASSWORD;
    } else {
        d.flags |= FLAG_PASSWORD;
    }
    d
}

fn spawn_host(
    kind: GameKind,
    mode: HostMode,
    password: &str,
    options: u32,
    dedicated: bool,
) -> (Endpoint, SocketAddr) {
    let desc = host_description(kind, password, options, dedicated);
    let opts = HostOptions {
        player: JoinRequest {
            name: b"Host".to_vec(),
            password: Vec::new(),
            player: host_player_data(kind, dedicated),
        },
        password: password.as_bytes().to_vec(),
        description: desc,
    };
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let ep = Endpoint::host_at_with_mode(addr, opts, mode, 0).expect("bind host");
    let listen = ep.listen_addr().expect("listen addr");
    (ep, listen)
}

fn poll_until(
    host: &mut Endpoint,
    clock: Instant,
    timeout: Duration,
    mut pred: impl FnMut(&Endpoint) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let now_ms = clock.elapsed().as_millis() as u64;
        let _ = host.poll(now_ms);
        if pred(host) {
            return true;
        }
        host.wait(Duration::from_millis(5));
    }
    false
}

#[test]
fn cli_parsing_defaults_flags_env_and_validation() {
    let parsed = parse_cli_args_with_env(&s(&["127.0.0.1:3453"]), None, None).unwrap();
    let CliParseResult::Run(cfg) = parsed else {
        panic!("expected Run");
    };
    let cfg = *cfg;
    assert_eq!(cfg.target.as_deref(), Some("127.0.0.1:3453"));
    assert_eq!(cfg.game_kind, GameKind::Myth2);
    assert_eq!(cfg.tfl_wire, TflWireMode::Stock15);
    assert_eq!(cfg.count, 1);
    assert_eq!(cfg.difficulty, BotDifficulty::Normal);
    assert!(!cfg.team_mode);
    assert_eq!(cfg.team_name, "Bots");
    assert_eq!(cfg.max_games, 0);
    assert_eq!(cfg.lobby_timeout, Duration::from_secs(180));
    assert_eq!(cfg.idle_leave, Duration::from_secs(10));
    assert!(!cfg.metaserver_join);

    let full = parse_cli_args_with_env(
        &s(&[
            "--game",
            "tfl",
            "--tfl-wire",
            "mandrake",
            "--user-id",
            "42",
            "--count",
            "3",
            "--difficulty",
            "hard",
            "--team",
            "--name",
            "Sentinel",
            "--team-name",
            "Iron",
            "--bot-params",
            "p.toml",
            "--bot-policy",
            "pol.toml",
            "--data-dir",
            "data",
            "--plugins-dir",
            "plugs",
            "--games",
            "2",
            "--lobby-timeout",
            "60",
            "--idle-leave-secs",
            "5",
            "--films-dir",
            "films",
            "--metaserver",
            "meta.example:6321",
            "--meta-login",
            "botacct",
            "--meta-room",
            "1",
            "--meta-game-name",
            "Open Match",
        ]),
        Some("env_lobby_pw"),
        Some("env_meta_pw"),
    )
    .unwrap();
    let CliParseResult::Run(cfg) = full else {
        panic!("expected Run");
    };
    let cfg = *cfg;
    assert_eq!(cfg.game_kind, GameKind::Tfl);
    assert_eq!(cfg.tfl_wire, TflWireMode::Mandrake);
    assert_eq!(cfg.password, "env_lobby_pw");
    assert_eq!(cfg.user_id, 42);
    assert_eq!(cfg.count, 3);
    assert_eq!(cfg.difficulty, BotDifficulty::Hard);
    assert!(cfg.team_mode);
    assert_eq!(cfg.name.as_deref(), Some("Sentinel"));
    assert_eq!(cfg.team_name, "Iron");
    assert_eq!(cfg.max_games, 2);
    assert_eq!(cfg.lobby_timeout, Duration::from_secs(60));
    assert_eq!(cfg.idle_leave, Duration::from_secs(5));
    assert!(cfg.metaserver_join);
    let meta = cfg.metaserver.expect("metaserver lookup");
    assert_eq!(meta.host, "meta.example");
    assert_eq!(meta.port, 6321);
    assert_eq!(meta.logins, vec!["botacct".to_owned()]);
    assert_eq!(meta.password, "env_meta_pw");
    assert_eq!(meta.room_id, Some(1));
    assert_eq!(meta.game_name.as_deref(), Some("Open Match"));

    assert!(matches!(
        parse_cli_args_with_env(&s(&["--help"]), None, None),
        Ok(CliParseResult::Help(_))
    ));
    assert!(parse_cli_args_with_env(&s(&[]), None, None).is_err());
    assert!(parse_cli_args_with_env(&s(&["--metaserver", "127.0.0.1:6321"]), None, None).is_err());
    assert!(parse_cli_args_with_env(&s(&["127.0.0.1:3453", "--count", "0"]), None, None).is_err());
    assert!(parse_cli_args_with_env(&s(&["127.0.0.1:3453", "--count", "16"]), None, None).is_err());
    assert!(
        parse_cli_args_with_env(&s(&["127.0.0.1:3453", "--game", "doom"]), None, None).is_err()
    );
    assert!(
        parse_cli_args_with_env(
            &s(&["127.0.0.1:3453", "--difficulty", "insane"]),
            None,
            None
        )
        .is_err()
    );
}

#[test]
fn single_and_multi_seat_team_ready_boot_promotion_and_clean_exit() {
    let clock = Instant::now();
    let (mut host, addr) = spawn_host(GameKind::Myth2, HostMode::LAN, "", TEAMS, false);

    let cfg = BotClientConfig {
        target: Some(addr.to_string()),
        count: 3,
        team_mode: true,
        name: Some("AutoBot".to_owned()),
        team_name: "Bots".to_owned(),
        validate_assets: false,
        lobby_timeout: Duration::from_secs(10),
        idle_leave: Duration::from_secs(10),
        ..BotClientConfig::default()
    };

    let bot_thread = thread::spawn(move || run(cfg));

    let joined_teamed_ready = poll_until(&mut host, clock, Duration::from_secs(5), |ep| {
        let h = ep.as_host().unwrap();
        let bots: Vec<_> = h.topology().joined().filter(|p| p.id != 0).collect();
        if bots.len() != 3 {
            return false;
        }
        let captain_id = i32::from(bots[0].id);
        bots.iter()
            .all(|p| !is_bot_record(&p.data) && p.data.ready == 1 && p.data.team == captain_id)
    });
    assert!(
        joined_teamed_ready,
        "all 3 bots should join without BOT_MARK, team with seat 0, and set ready"
    );

    let bot_ids: Vec<u8> = host
        .as_host()
        .unwrap()
        .topology()
        .joined()
        .filter(|p| p.id != 0)
        .map(|p| p.id as u8)
        .collect();
    assert_eq!(bot_ids.len(), 3);

    // Boot primary seat (seat 0); seats 1 & 2 should promote seat 1 to primary and stay ready.
    host.as_host_mut().unwrap().boot(bot_ids[0]);
    let remaining_ready = poll_until(&mut host, clock, Duration::from_secs(5), |ep| {
        let h = ep.as_host().unwrap();
        let bots: Vec<_> = h.topology().joined().filter(|p| p.id != 0).collect();
        bots.len() == 2 && bots.iter().all(|p| p.data.ready == 1)
    });
    assert!(
        remaining_ready,
        "remaining 2 bots should survive primary boot and stay ready"
    );

    // Boot remaining bots; bot process should exit cleanly with code 0.
    host.as_host_mut().unwrap().boot(bot_ids[1]);
    host.as_host_mut().unwrap().boot(bot_ids[2]);
    let all_gone = poll_until(&mut host, clock, Duration::from_secs(5), |ep| {
        ep.as_host()
            .unwrap()
            .topology()
            .joined()
            .filter(|p| p.id != 0)
            .count()
            == 0
    });
    assert!(all_gone);

    let outcome = bot_thread.join().expect("bot thread");
    assert_eq!(outcome.exit_code, BotExitCode::Ok, "outcome: {outcome:?}");
    host.leave();
}

#[test]
fn password_rejection_returns_network_error() {
    let clock = Instant::now();
    let (mut host, addr) = spawn_host(GameKind::Myth2, HostMode::LAN, "secret", 0, false);

    let cfg = BotClientConfig {
        target: Some(addr.to_string()),
        password: "wrong".to_owned(),
        validate_assets: false,
        lobby_timeout: Duration::from_secs(5),
        ..BotClientConfig::default()
    };
    let bot_thread = thread::spawn(move || run(cfg));

    let deadline = Instant::now() + Duration::from_secs(5);
    while !bot_thread.is_finished() && Instant::now() < deadline {
        let _ = host.poll(clock.elapsed().as_millis() as u64);
        host.wait(Duration::from_millis(5));
    }

    let outcome = bot_thread.join().expect("bot thread");
    assert_eq!(
        outcome.exit_code,
        BotExitCode::NetworkError,
        "expected exit code 2 on bad password, got {outcome:?}"
    );
    host.leave();
}

#[test]
fn lobby_timeout_exits_cleanly() {
    let clock = Instant::now();
    let (mut host, addr) = spawn_host(GameKind::Myth2, HostMode::LAN, "", 0, false);

    let cfg = BotClientConfig {
        target: Some(addr.to_string()),
        validate_assets: false,
        lobby_timeout: Duration::from_millis(250),
        idle_leave: Duration::from_secs(10),
        ..BotClientConfig::default()
    };
    let bot_thread = thread::spawn(move || run(cfg));

    let deadline = Instant::now() + Duration::from_secs(5);
    while !bot_thread.is_finished() && Instant::now() < deadline {
        let _ = host.poll(clock.elapsed().as_millis() as u64);
        host.wait(Duration::from_millis(5));
    }

    let outcome = bot_thread.join().expect("bot thread");
    assert_eq!(outcome.exit_code, BotExitCode::Ok, "outcome: {outcome:?}");
    host.leave();
}

#[test]
fn empty_dedicated_lobby_triggers_idle_leave() {
    let clock = Instant::now();
    let (mut host, addr) = spawn_host(GameKind::Myth2, HostMode::LAN, "", 0, true);

    let cfg = BotClientConfig {
        target: Some(addr.to_string()),
        validate_assets: false,
        lobby_timeout: Duration::from_secs(10),
        idle_leave: Duration::from_millis(200),
        ..BotClientConfig::default()
    };
    let bot_thread = thread::spawn(move || run(cfg));

    let deadline = Instant::now() + Duration::from_secs(5);
    while !bot_thread.is_finished() && Instant::now() < deadline {
        let _ = host.poll(clock.elapsed().as_millis() as u64);
        host.wait(Duration::from_millis(5));
    }

    let outcome = bot_thread.join().expect("bot thread");
    assert_eq!(outcome.exit_code, BotExitCode::Ok, "outcome: {outcome:?}");
    host.leave();
}

#[test]
fn coop_and_missing_assets_return_exit_code_3() {
    let clock = Instant::now();
    let (mut coop_host, coop_addr) =
        spawn_host(GameKind::Myth2, HostMode::LAN, "", COOPERATIVE, false);

    let coop_cfg = BotClientConfig {
        target: Some(coop_addr.to_string()),
        validate_assets: false,
        lobby_timeout: Duration::from_secs(5),
        ..BotClientConfig::default()
    };
    let bot_thread = thread::spawn(move || run(coop_cfg));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !bot_thread.is_finished() && Instant::now() < deadline {
        let _ = coop_host.poll(clock.elapsed().as_millis() as u64);
        coop_host.wait(Duration::from_millis(5));
    }
    let coop_outcome = bot_thread.join().expect("coop thread");
    assert_eq!(
        coop_outcome.exit_code,
        BotExitCode::AssetOrModeError,
        "expected exit 3 for co-op, got {coop_outcome:?}"
    );
    coop_host.leave();

    let empty_dir = temp_empty_dir("missing-assets");
    let (mut asset_host, asset_addr) = spawn_host(GameKind::Myth2, HostMode::LAN, "", 0, false);
    let asset_cfg = BotClientConfig {
        target: Some(asset_addr.to_string()),
        data_dir: Some(empty_dir.clone()),
        validate_assets: true,
        lobby_timeout: Duration::from_secs(5),
        ..BotClientConfig::default()
    };
    let bot_thread = thread::spawn(move || run(asset_cfg));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !bot_thread.is_finished() && Instant::now() < deadline {
        let _ = asset_host.poll(clock.elapsed().as_millis() as u64);
        asset_host.wait(Duration::from_millis(5));
    }
    let asset_outcome = bot_thread.join().expect("asset thread");
    assert_eq!(
        asset_outcome.exit_code,
        BotExitCode::AssetOrModeError,
        "expected exit 3 for missing assets, got {asset_outcome:?}"
    );
    asset_host.leave();
    let _ = std::fs::remove_dir_all(&empty_dir);
}

#[test]
fn metaserver_join_no_greeting_connects_and_readies() {
    let clock = Instant::now();
    let (mut host, addr) = spawn_host(GameKind::Myth2, HostMode::METASERVER, "", 0, false);

    let cfg = BotClientConfig {
        target: Some(addr.to_string()),
        metaserver_join: true,
        user_id: 9001,
        validate_assets: false,
        lobby_timeout: Duration::from_secs(5),
        ..BotClientConfig::default()
    };
    let bot_thread = thread::spawn(move || run(cfg));

    let ready = poll_until(&mut host, clock, Duration::from_secs(5), |ep| {
        ep.as_host().unwrap().topology().joined().any(|p| {
            p.id != 0
                && !is_bot_record(&p.data)
                && p.data.ready == 1
                && p.data.metaserver == 1
                && p.data.metaserver_id == 9001
        })
    });
    assert!(ready, "bot should join no-greeting host with user_id 9001");

    // It marks itself a network bot: a host counts it as a bot, not a person, and says so to a
    // controller (bagrada's game manager), while it stays an ordinary joined player.
    {
        let h = host.as_host().unwrap();
        let bot = h.topology().joined().find(|p| p.id != 0).unwrap();
        assert_eq!(bot.data.field_22, REMOTE_BOT_MARK);
        assert!(is_remote_bot_record(&bot.data) && !is_bot_record(&bot.data));
        assert!(!h.is_bot(bot.id as u8), "not one of the host's own bots");
        let state = mandrake_server::control::state(h, "lobby", 0, false);
        let seat = state["players"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == bot.id)
            .expect("the bot in the controller's state");
        assert_eq!(seat["bot"], true);
        assert_eq!(seat["remote_bot"], true);
        assert_eq!(seat["user_id"], 9001);
    }

    let bot_id = host
        .as_host()
        .unwrap()
        .topology()
        .joined()
        .find(|p| p.id != 0)
        .unwrap()
        .id as u8;
    host.as_host_mut().unwrap().boot(bot_id);
    let _ = poll_until(&mut host, clock, Duration::from_secs(3), |ep| {
        ep.as_host()
            .unwrap()
            .topology()
            .joined()
            .filter(|p| p.id != 0)
            .count()
            == 0
    });

    let outcome = bot_thread.join().expect("bot thread");
    assert_eq!(outcome.exit_code, BotExitCode::Ok, "outcome: {outcome:?}");
    host.leave();
}

struct TestMetaConn {
    client: MetaserverClient,
    stream: TcpStream,
    started: Instant,
}

impl TestMetaConn {
    fn connect(addr: SocketAddr, cfg: LoginConfig) -> Self {
        let stream = TcpStream::connect(addr).expect("connect metaserver");
        stream.set_nodelay(true).unwrap();
        stream.set_nonblocking(true).unwrap();
        let client = MetaserverClient::new(cfg, 0);
        let mut this = Self {
            client,
            stream,
            started: Instant::now(),
        };
        this.flush();
        this
    }

    fn flush(&mut self) {
        let out = self.client.take_outgoing();
        if out.is_empty() {
            return;
        }
        let mut off = 0;
        let deadline = Instant::now() + Duration::from_secs(3);
        while off < out.len() && Instant::now() < deadline {
            match self.stream.write(&out[off..]) {
                Ok(0) => break,
                Ok(n) => off += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
    }

    fn poll(&mut self) -> Vec<MetaserverEvent> {
        let mut buf = [0u8; 8192];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.client.receive(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        let now_ms = self.started.elapsed().as_millis() as u64;
        let events = self.client.poll(now_ms);
        self.flush();
        events
    }

    fn enter_first_room(&mut self) -> i16 {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut room_id = None;
        while Instant::now() < deadline {
            for ev in self.poll() {
                if let MetaserverEvent::RoomList(rooms) = ev {
                    let id = rooms[0].room_id;
                    let now_ms = self.started.elapsed().as_millis() as u64;
                    let target = self.client.connect_room(id, now_ms).expect("connect room");
                    let addr: SocketAddr = format!("{}:{}", target.host, target.port)
                        .parse()
                        .expect("room addr");
                    let stream = TcpStream::connect(addr).expect("connect room tcp");
                    stream.set_nodelay(true).unwrap();
                    stream.set_nonblocking(true).unwrap();
                    self.stream = stream;
                    self.flush();
                    room_id = Some(id);
                } else if let MetaserverEvent::RoomEntered { room_id: r, .. } = ev {
                    return r;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out entering room (chosen={room_id:?})");
    }
}

#[test]
fn metaserver_discovery_resolves_listed_game_and_joins() {
    let meta_cfg = MetaserverConfig {
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        login_port: 0,
        advertised_host: u32::from(Ipv4Addr::LOCALHOST),
        allow_guests: true,
        rooms: vec![RoomConfig {
            room_id: 0,
            port: 0,
            room_type: 0,
            flags: 0,
            max_players: 16,
            motd: "Bot Test Room".to_owned(),
        }],
        accounts: vec![
            AccountConfig {
                username: "HostUser".to_owned(),
                password: "pw".to_owned(),
                user_id: 101,
                order_id: 0,
                order_name: String::new(),
                caste: 0,
                flags: 0,
                city: String::new(),
                state: String::new(),
                country: String::new(),
                quote: String::new(),
            },
            AccountConfig {
                username: "BotUser".to_owned(),
                password: "botpw".to_owned(),
                user_id: 202,
                order_id: 0,
                order_name: String::new(),
                caste: 0,
                flags: 0,
                city: String::new(),
                state: String::new(),
                country: String::new(),
                quote: String::new(),
            },
        ],
        recordings_dir: None,
        ..MetaserverConfig::default()
    };
    let meta_handle = MetaserverHandle::start(meta_cfg).expect("start metaserver");
    let login_addr = meta_handle.login_addr();

    let clock = Instant::now();
    let (mut host, host_addr) = spawn_host(GameKind::Myth2, HostMode::METASERVER, "", 0, false);

    let mut host_meta = TestMetaConn::connect(
        login_addr,
        LoginConfig {
            declaration: None,
            login_host: login_addr.ip().to_string(),
            login_port: login_addr.port(),
            login: b"HostUser".to_vec(),
            password: b"pw".to_vec(),
            guest: false,
            update_appearance: false,
            player_data: MetaserverPlayerData::default(),
            language: 0,
            game_kind: GameKind::Myth2,
        },
    );
    let room_id = host_meta.enter_first_room();
    let desc = host.as_host().unwrap().lobby().description().clone();
    let blob = MetaserverGameBlob::from_game_description(&desc, room_id);
    let now_ms = host_meta.started.elapsed().as_millis() as u64;
    assert!(
        host_meta
            .client
            .add_game(host_addr.port(), 0, &blob, now_ms)
    );
    host_meta.flush();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut advertised_game_id = None;
    while Instant::now() < deadline {
        host_meta.poll();
        if let Some((&gid, _)) = host_meta.client.games().iter().next() {
            advertised_game_id = Some(gid);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let advertised_game_id = advertised_game_id.expect("metaserver listed game");

    // Verify direct resolve_metaserver_target by game_id.
    let lookup_by_id = MetaserverLookup {
        host: login_addr.ip().to_string(),
        port: login_addr.port(),
        logins: vec!["BotUser".to_owned()],
        password: "botpw".to_owned(),
        passwords: Vec::new(),
        room_id: Some(room_id),
        game_id: Some(advertised_game_id),
        game_name: None,
        timeout: Duration::from_secs(5),
    };
    let (resolved_addr, resolved_uid) =
        resolve_metaserver_target(GameKind::Myth2, &lookup_by_id).expect("resolve by id");
    assert_eq!(resolved_addr, host_addr);
    assert_eq!(resolved_uid, Some(202));

    // Verify full bot_client::run resolving by game name and joining the no-greeting host.
    let cfg = BotClientConfig {
        metaserver_join: true,
        metaserver: Some(MetaserverLookup {
            host: login_addr.ip().to_string(),
            port: login_addr.port(),
            logins: vec!["BotUser".to_owned()],
            password: "botpw".to_owned(),
            passwords: Vec::new(),
            room_id: Some(room_id),
            game_id: None,
            game_name: Some("Test Lobby".to_owned()),
            timeout: Duration::from_secs(5),
        }),
        validate_assets: false,
        lobby_timeout: Duration::from_secs(5),
        ..BotClientConfig::default()
    };
    let bot_thread = thread::spawn(move || run(cfg));

    let joined = poll_until(&mut host, clock, Duration::from_secs(5), |ep| {
        host_meta.poll();
        ep.as_host()
            .unwrap()
            .topology()
            .joined()
            .any(|p| p.id != 0 && p.data.ready == 1 && p.data.metaserver_id == 202)
    });
    assert!(
        joined,
        "bot should resolve game via metaserver and ready up"
    );

    // The bot's account stays in the room while it plays: a room server records a game's
    // players from the accounts in its room.
    let in_room = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            host_meta.poll();
            if host_meta.client.players().contains_key(&202) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    };
    assert!(
        in_room,
        "the bot's account should stay in the metaserver room"
    );

    let bot_id = host
        .as_host()
        .unwrap()
        .topology()
        .joined()
        .find(|p| p.id != 0)
        .unwrap()
        .id as u8;
    host.as_host_mut().unwrap().boot(bot_id);
    let _ = poll_until(&mut host, clock, Duration::from_secs(3), |ep| {
        ep.as_host()
            .unwrap()
            .topology()
            .joined()
            .filter(|p| p.id != 0)
            .count()
            == 0
    });

    let outcome = bot_thread.join().expect("bot thread");
    assert_eq!(outcome.exit_code, BotExitCode::Ok, "outcome: {outcome:?}");
    host.leave();
    drop(host_meta);
    meta_handle.shutdown();
}

#[test]
fn tfl_and_myth3_lobby_join_ready_and_team_flows() {
    for (kind, mode) in [
        (GameKind::Tfl, HostMode::tfl(TflWireMode::Stock15)),
        (GameKind::Myth3, HostMode::LAN.with_kind(GameKind::Myth3)),
    ] {
        let clock = Instant::now();
        let (mut host, addr) = spawn_host(kind, mode, "", TEAMS, false);

        let cfg = BotClientConfig {
            target: Some(addr.to_string()),
            game_kind: kind,
            count: 2,
            team_mode: true,
            validate_assets: false,
            lobby_timeout: Duration::from_secs(5),
            ..BotClientConfig::default()
        };
        let bot_thread = thread::spawn(move || run(cfg));

        let ready = poll_until(&mut host, clock, Duration::from_secs(5), |ep| {
            let h = ep.as_host().unwrap();
            let bots: Vec<_> = h.topology().joined().filter(|p| p.id != 0).collect();
            if bots.len() != 2 {
                return false;
            }
            let cap = i32::from(bots[0].id);
            bots.iter().all(|p| {
                !is_bot_record(&p.data)
                    && p.data.ready == 1
                    && p.data.team == cap
                    && p.data.team != NONE
            })
        });
        assert!(ready, "{kind:?}: 2 bots should join, team up, and ready");

        let ids: Vec<u8> = host
            .as_host()
            .unwrap()
            .topology()
            .joined()
            .filter(|p| p.id != 0)
            .map(|p| p.id as u8)
            .collect();
        for id in ids {
            host.as_host_mut().unwrap().boot(id);
        }
        let _ = poll_until(&mut host, clock, Duration::from_secs(3), |ep| {
            ep.as_host()
                .unwrap()
                .topology()
                .joined()
                .filter(|p| p.id != 0)
                .count()
                == 0
        });

        let outcome = bot_thread.join().expect("bot thread");
        assert_eq!(
            outcome.exit_code,
            BotExitCode::Ok,
            "{kind:?} outcome: {outcome:?}"
        );
        host.leave();
    }
}

#[test]
fn bot_does_not_claim_owner_on_dedicated_server() {
    let clock = Instant::now();
    let (mut host, addr) = spawn_host(GameKind::Myth2, HostMode::LAN, "", 0, true);

    let cfg = BotClientConfig {
        target: Some(addr.to_string()),
        count: 2,
        validate_assets: false,
        lobby_timeout: Duration::from_secs(5),
        idle_leave: Duration::ZERO,
        ..BotClientConfig::default()
    };
    let bot_thread = thread::spawn(move || run(cfg));

    let mut owner = Owner::default();
    let mut saw_hello = false;
    let mut drain_host_events = |ep: &mut Endpoint| {
        let h = ep.as_host_mut().unwrap();
        let kind = h.kind();
        for ev in h.take_events() {
            match ev {
                HostEvent::Ours {
                    from,
                    ours: Ours::Game { kind: peer_kind },
                } => owner.game(from, peer_kind),
                HostEvent::Ours {
                    from,
                    ours: Ours::Hello { version },
                } => {
                    saw_hello = true;
                    owner.hello(h, from, version, true, kind);
                }
                _ => {}
            }
        }
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut both_ready = false;
    while Instant::now() < deadline {
        let _ = host.poll(clock.elapsed().as_millis() as u64);
        drain_host_events(&mut host);
        let h = host.as_host().unwrap();
        let bots: Vec<_> = h.topology().joined().filter(|p| p.id != 0).collect();
        if bots.len() == 2 && bots.iter().all(|p| p.data.ready == 1) {
            both_ready = true;
            break;
        }
        host.wait(Duration::from_millis(5));
    }
    assert!(both_ready, "both bot seats should join and ready up");

    let settle = Instant::now() + Duration::from_millis(100);
    while Instant::now() < settle {
        let _ = host.poll(clock.elapsed().as_millis() as u64);
        drain_host_events(&mut host);
        host.wait(Duration::from_millis(5));
    }

    assert!(
        !saw_hello,
        "dedicated host must never receive Ours::Hello from mandrake-bot"
    );
    assert_eq!(
        owner.id(),
        None,
        "mandrake-bot must never claim Owner on a SERVER_MARK host"
    );

    let bot_ids: Vec<u8> = host
        .as_host()
        .unwrap()
        .topology()
        .joined()
        .filter(|p| p.id != 0)
        .map(|p| p.id as u8)
        .collect();
    for id in bot_ids {
        host.as_host_mut().unwrap().boot(id);
    }
    let _ = poll_until(&mut host, clock, Duration::from_secs(3), |ep| {
        ep.as_host()
            .unwrap()
            .topology()
            .joined()
            .filter(|p| p.id != 0)
            .count()
            == 0
    });

    let outcome = bot_thread.join().expect("bot thread");
    assert_eq!(outcome.exit_code, BotExitCode::Ok, "outcome: {outcome:?}");
    host.leave();
}

#[test]
fn bot_declares_itself_in_room_player_data() {
    // The 12 bytes at 0x1a of the room player data, as bagrada's room server reads them
    // (myth-metaserver-go/room/client.go): "mdrk", layout 1, kind 2 (bot), no features, version.
    let mut raw = MetaserverPlayerData::default().to_bytes();
    mandrake_server::bot_client::bot_declaration().stamp(&mut raw);
    let bytes = raw[0x1a..0x26].to_vec();
    let mut v = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|p| p.parse::<u16>().unwrap());
    let (major, minor, patch) = (v.next().unwrap(), v.next().unwrap(), v.next().unwrap());
    let mut want = b"mdrk".to_vec();
    want.extend_from_slice(&[1, 2, 0, 0, major as u8, minor as u8]);
    want.extend_from_slice(&patch.to_be_bytes());
    assert_eq!(bytes, want);
    // Golden vector for 0.8.1, shared with the room server's parser test.
    if env!("CARGO_PKG_VERSION") == "0.8.1" {
        assert_eq!(
            bytes,
            [
                0x6d, 0x64, 0x72, 0x6b, 0x01, 0x02, 0x00, 0x00, 0x00, 0x08, 0x00, 0x01
            ]
        );
    }
}

#[test]
fn one_metaserver_account_per_seat() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let base = [
        "--metaserver",
        "meta.example",
        "--meta-game-name",
        "Open Match",
    ];

    let mut args = s(&base);
    args.extend(s(&["--meta-login", "bot-a, bot-b,bot-c"]));
    let CliParseResult::Run(cfg) = parse_cli_args_with_env(&args, None, Some("pw")).unwrap() else {
        panic!("expected run");
    };
    assert_eq!(cfg.count, 3, "count defaults to one seat per account");
    let meta = cfg.metaserver.as_ref().unwrap();
    assert_eq!(meta.logins, s(&["bot-a", "bot-b", "bot-c"]));
    assert_eq!(meta.login_for(1), "bot-b");
    assert_eq!(meta.presences_for(cfg.count), 3);

    let mut args = s(&base);
    args.extend(s(&["--meta-login", "bot-a,bot-b", "--count", "1"]));
    let CliParseResult::Run(cfg) = parse_cli_args_with_env(&args, None, Some("pw")).unwrap() else {
        panic!("expected run");
    };
    assert_eq!(cfg.metaserver.as_ref().unwrap().presences_for(cfg.count), 1);

    let mut args = s(&base);
    args.extend(s(&["--meta-login", "bot-a,bot-b", "--count", "3"]));
    let err = parse_cli_args_with_env(&args, None, Some("pw")).unwrap_err();
    assert!(err.contains("--count 3"), "{err}");

    // One shared account keeps the old behaviour: every seat joins as it, logged in once.
    let mut args = s(&base);
    args.extend(s(&["--meta-login", "bot-a", "--count", "2"]));
    let CliParseResult::Run(cfg) = parse_cli_args_with_env(&args, None, Some("pw")).unwrap() else {
        panic!("expected run");
    };
    let meta = cfg.metaserver.as_ref().unwrap();
    assert_eq!(meta.login_for(1), "bot-a");
    assert_eq!(meta.presences_for(cfg.count), 1);

    // A guest.
    let CliParseResult::Run(cfg) = parse_cli_args_with_env(&s(&base), None, None).unwrap() else {
        panic!("expected run");
    };
    assert_eq!(cfg.metaserver.as_ref().unwrap().login_for(0), "");
}

#[test]
fn accounts_file_gives_each_seat_its_own_password() {
    use mandrake_server::bot_client::parse_meta_accounts;
    let (logins, passwords) =
        parse_meta_accounts("# house bots\nbot-a  pw-a\n\nbot-b\tpw b\nbot-c\n").unwrap();
    assert_eq!(logins, ["bot-a", "bot-b", "bot-c"]);
    assert_eq!(passwords, ["pw-a", "pw b", ""]);
    assert!(parse_meta_accounts("bot-a x\nbot-a y\n").is_err());

    let dir = temp_empty_dir("accounts");
    let file = dir.join("accounts.txt");
    std::fs::write(&file, "bot-a pw-a\nbot-b pw-b\nbot-c\n").unwrap();
    let args: Vec<String> = [
        "--metaserver",
        "meta.example",
        "--meta-game-name",
        "Open Match",
        "--meta-accounts",
        file.to_str().unwrap(),
    ]
    .iter()
    .map(|x| x.to_string())
    .collect();
    let CliParseResult::Run(cfg) = parse_cli_args_with_env(&args, None, Some("shared")).unwrap()
    else {
        panic!("expected run");
    };
    assert_eq!(cfg.count, 3);
    let meta = cfg.metaserver.as_ref().unwrap();
    assert_eq!(meta.password_for("bot-a"), "pw-a");
    assert_eq!(meta.password_for("bot-b"), "pw-b");
    assert_eq!(meta.password_for("bot-c"), "shared");

    let mut both = args.clone();
    both.extend(["--meta-login".to_owned(), "bot-a".to_owned()]);
    assert!(parse_cli_args_with_env(&both, None, None).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

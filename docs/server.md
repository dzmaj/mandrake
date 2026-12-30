# Dedicated server, tactical bots, metaserver & WebSocket proxy (mandrake-server, mandrake-bot, docker/)

The `mandrake-server` and `mandrake-bot` crates provide the headless dedicated server for Myth II
1.8.5, TFL 1.5, and Myth III 1.3.1 network games (with optional Myth II, TFL, and Myth III
metaserver auto-registration), server-side and standalone tactical AI bots across all 13
non-cooperative multiplayer modes (`mandrake-bot`, `mandrake-bot-arena`), a standalone Myth II /
TFL / Myth III metaserver (`mandrake-metaserver`), a WebSocket proxy and web site
(`mandrake-ws-proxy`, including an allowlist-only WebSocket metaserver bridge), and the `docker/`
folder that packages the server and web client as one container. This file covers the server's game
loop, its config file, who starts a game (the owner, a controlling program, or the autohost rule),
dedicated-server bots and lobby chat commands, match stats sidecars, dedicated-host metaserver
auto-registration, the standalone bot client, the standalone metaserver, the proxy and the site,
and how to build and run the container. The network and metaserver protocols are in
[networking.md](networking.md); the web client the site serves is in [web.md](web.md); the client's
own settings files are in [configuration.md](configuration.md).

## What the server is

One process hosts one network game at a time, lobby to postgame, then the next, on TCP port 3453
by default. To every copy of the original game that joins, it looks like an ordinary original
host with **"Server is Observer"** on:

- the server is net id 0, a player of its own game whose record has flag 0x40
  (`mandrake_net::lobby::FLAG_NO_TEAM_CHANGE`) and whose game options always have 0x10000
  (`mandrake_net::lobby::OPTION_HOST_NO_TEAM`); the sim gives that player no units;
- it runs the game server: it stamps and relays every order, sends the heartbeat and the pings,
  runs both barriers, and builds the DROP_PLAYERs and the forced end as the original host does;
- it runs **its own sim** of every game (network mode, role host,
  `mandrake_sim::net_game::NetRole::Host`) from the stamped commands, so the game ends when the sim says
  so (time limit, victory), the SYNC checksums come from it, and it writes **a film per game**;
- it logs everything to stdout (`tracing`, filtered by `RUST_LOG`, `info` by default).

The binaries live across two crates — `mandrake-server` (`mandrake-server`, `mandrake-metaserver`,
`mandrake-ws-proxy`, and the test aid `mandrake-ws-tunnel`) and `mandrake-bot` (`mandrake-bot` for
the standalone headless network bot client, and `mandrake-bot-arena` for the headless Myth II / TFL
/ Myth III bot benchmark, `.m2rec` behavioral-cloning trainer, self-play policy refiner, NES
parameter trainer, and film diagnostic tracer).

### `mandrake-server` module map (`crates/mandrake-server/src/`)

| Module | What |
|-|-|
| `mandrake_server::config` (`config/{mod,discovery,parse,plugins}.rs`) | the server's TOML file (`Config`, `GameConfig`, `RotationEntry`, `MetaserverHostConfig`, `RoomsConfig`, `ServerPluginsConfig`) and zero-config Myth II discovery |
| `mandrake_server::server` + `mandrake_server::game` | `Server` (`Server::new`, `Server::host_one`, `resolve_plugins_for_target_map`), room invite and lobby welcome/help whispers (`RoomInviteInfo`, `format_room_invite_chat`, `BOT_WELCOME_CHAT`, `LOBBY_HELP_CHAT`) |
| `mandrake_server::lobby` (`lobby/{mod,commands,control_dispatch}.rs`) | the pregame lobby loop, lobby chat commands (`.bot`/`.bots`, `.help`, `.mode`/`.modes`, `.map`/`.maps`, `.next`, and `!` aliases), and loopback controller command dispatch |
| `mandrake_server::match_loop` (private) | shared headless lockstep match runner (`DedicatedGameDriver`, `run_match_loop`, including `step_bots` and `control` state notifications) reused across Myth II, TFL, and Myth III |
| `mandrake_server::drivers` (`drivers/{mod,myth2,tfl,m3}.rs`), `tfl_game`, `m3_game` | per-title match setup, map/plugin validation, army-slot parsing, `Myth2WorldView` / `TflWorldView` / `M3WorldView` bot driving, veteran carry-over, film writing, and campaign progression |
| `mandrake_server::stats` | `.stats.json` match summary sidecars (`MatchSummary`, `TeamSummary`, `PlayerSummary`, `build_match_summary`, `write_match_summary`) written atomically beside finished Myth II films, plus offline film replay extraction (`replay_film_stats`, `mandrake-server --film-stats`) |
| `mandrake_server::metaserver_host` (`metaserver_host/{mod,connection,proxy_dial,scoring}.rs`) | dedicated-host Myth II, TFL, and Myth III metaserver auto-registration (`DedicatedMetaserver`), `RoomMove` tracking, reverse-connect proxy dialing, scoring, and Myth II film uploads |
| `mandrake_server::metaserver` (`metaserver/{mod,config,state,handlers,commands,scoring,transport}.rs`) | standalone metaserver (`MetaserverHandle`, `MetaserverConfig`) |
| `mandrake_server::owner` | the game's owner (our first client) and its requests (`Owner`, `Policy`, `max_bots_for_lobby`, `map_army_slots`) |
| `mandrake_server::control` | loopback TCP JSON control connection (`[control] bind`) with periodic heartbeat eviction, new-connection preemption, and anonymous alias games |
| `mandrake_server::autohost` | the original autohost start rule, for a lobby with no owner |
| `mandrake_server::bot` | re-export of `mandrake_bot` |
| `mandrake_server::http` | shared bounded HTTP request head reader/parser (`Request`, `parse_request`, `read_head_within`), reply writer (`plain_bytes`, `write_reply`), `percent_decode`, and `SemaphoreSlot` |
| `mandrake_server::rooms` (`rooms/{mod,backend,control}.rs`) | bounded on-demand multi-room manager (`RoomManager`, `RoomBackend`, `validate_room_code`), port pool, atomic per-IP rate limiting, reaper, and loopback HTTP control API |
| `mandrake_server::proxy` (`proxy/{mod,config,rooms_bridge,session}.rs`) | the WebSocket proxy, allowlist-only metaserver bridge, trusted reverse-proxy header resolution, and local multi-room `/join/<room>` / `/api/rooms/<room>` / `/myth2-ws?room=` router (`ProxyConfig`, `TrustedProxy`, `MetaserverProxyConfig`, `RouteMode`, `proxy::run`, `proxy::tunnel`) |
| `mandrake_server::ws` | RFC 6455 framing and handshake, std only |
| `mandrake_server::site` (`site/{mod,files,routes}.rs`) | the web site on the proxy's port (`SiteConfig`, `site::answer_range`, including extensionless `.html` page fallback; `site::answer` is a test-only helper) |

### `mandrake-bot` module map (`crates/mandrake-bot/src/`)

| Module | What |
|-|-|
| `world`, `commands`, `myth2`, `tfl`, `m3` | read-only world-view and command-encoder traits (`BotWorldView`, `BotCommandEncoder`) and per-game adapters (`Myth2WorldView`, `TflWorldView`, `M3WorldView`) |
| `roles`, `params`, `rng`, `data_dir` | tag-driven unit classification, `BotDifficulty` / `BotParams` + `.bot.toml` sidecar resolution (`resolve_bot_overrides`), private `BotRng`, and game-folder discovery |
| `terrain`, `trading`, `plan` | 1-cell heightfield ballistic LOS (`has_clear_ballistic_los`), `4x4`-cell terrain/media influence grids, pre-game unit trading (`trading`), and match-level doctrine/phase planning (`GamePlan`) |
| `micro` (`micro/{mod,ballistics,evasion,artillery,kiting,focus_fire,specials,scavenge,detonators}.rs`) | per-unit combat micro (`MicroTickCtx`): wet-dud and friendly-fire splash gating, projectile/satchel evasion & juking, shoot-step ranged kiting, focus fire, special abilities, `PickUp` scavenging, and detonator micro |
| `strategy` (`strategy/{mod,snapshot,tasks/{mod,mode_emitters,combat_emitters},lookahead,allocator,posture_bridge,squad_orders,formation_spacing}.rs`) | declarative 13-mode `SquadTask` candidate generation, 4-second (`120`-tick) analytical combat-trade & ballistic LOS micro-lookahead, marginal multi-squad candidate-task utility allocation with universal per-squad task continuity inertia (`StrategyEvalCtx`, `AllocationCtx`, `SquadOrderCtx`), learned 4-class and anti-AoE formations, and squad spacing |
| `policy`, `imitation`, `trace` | quantized `Q8` integer `TacticalPolicyNet` (`20 -> 24` macro/formation trunk, `14 -> 12 -> 1` pairwise `(squad, task)` utility head with backward-compatible `.policy.toml` loading, and `8`-feature focus-fire target ranking), pure-Rust `.m2rec` behavioral cloning (`imitation`), and match/film decision tracing (`trace`) |
| `arena` (`arena/{mod,env,runner,bench,train}.rs`) | socket-free multi-threaded lockstep self-play runner, mirrored Elo benchmark, L2-anchored policy refinement, and diagonal NES parameter trainer (`mandrake-bot-arena`) |
| `bot_client` | standalone headless network/metaserver bot client (`BotClientConfig`, `BotExitCode`, `BotOutcome`, `MetaserverLookup`, `run`) driving 1–15 seats (`mandrake-bot`) |

`mandrake-server` shares its lobby command engine, bot capacity and reconciliation, `Autohost` /
`PostgameAutohost` timers, `M2PT` peer plugin sync, metaserver open-seat snapshots, and single-sim
`HostBotDriver` with native client hosts (`mandrake-client`) through **`mandrake-host`**. It also
uses `mandrake-bot` for tactical AI seats, `mandrake-common` for shared types,
VFS, and plugin/invite validation, `mandrake-conf` for reading `mandrake.toml` game paths during
zero-config startup, `mandrake-net` for the protocol, `mandrake-session` for the shared network-game
loop, lobby validation, default descriptions, and shared metaserver scoring builders,
`mandrake-sim`, `mandrake-tfl-sim`, and `mandrake-m3-sim` for the three authoritative sims,
`mandrake-m3-in-m2` for optional experimental Myth III mapsets in Myth II, `mandrake-rec` for
films, and `mandrake-tag` for game data.

## `mandrake-server` command line

```
mandrake-server [CONFIG.toml] [--games N] [--lobby-timeout SECONDS] [--bot-params PATH] [--bot-policy PATH]
mandrake-server --film-stats FILM.m2rec --data-dir DIR [--plugins-dir DIR] [--out JSON]
```

In server mode it hosts lobbies one after another (`Server::host_one` in a loop) until `--games N`
games have been played (default: forever). `--lobby-timeout` ends a lobby that hasn't started in
that time (and the process, after that lobby). Each finished game is logged with its end tick, its
out-of-sync count and its film (plus an atomic `<stem>.stats.json` match summary sidecar for Myth
II games). The exit code is non-zero if any game went out of sync, stopped (the server's sim hit
something it can't run) or had its start refused (the map didn't load). `--film-stats` replays a
saved `.m2rec` film headlessly (`stats::replay_film_stats`, resolving plugins including `m3_in_m2`
virtual plugins) and prints or writes (`--out`) its `MatchSummary` JSON, then exits.

When `CONFIG.toml` is omitted, `mandrake-server` (`Config::resolve_default`):

1. Looks for `server.toml` in the current working directory first, then beside the executable
   (`mandrake_common::data_dirs::portable_exe_dir()`), and loads it via `Config::load` if found.
2. Otherwise auto-discovers a complete Myth II 1.8.5 installation (`Config::is_complete_myth2_data_dir`:
   a foundation tag archive in `tags/` plus all required 1.8.5 patches from `engine_tag_files`),
   checking `MYTH2_DATA_DIR`, `[game] myth2_data` in `mandrake.toml` (CWD, beside the executable,
   or the OS user config directory via `mandrake_conf::toml_patch::read_game_paths`),
   `portable_exe_dir()`, CWD, `<portable_exe_dir>/data`, and `./data`.
3. Starts a default Myth II lobby (`Config::default_myth2`) on port `3453` named `"Myth II Server"`
   (`map = "85gi"`, `game_type = 0` Body Count, `time_limit_minutes = 10`, `max_players = 16`,
   plugin downloads disabled, and `films_dir`/`work_dir` beside the executable or falling back to
   the OS config/temp folder when the install folder is read-only).

Release archives include `mandrake-server` (`mandrake-server.exe` on Windows) and
`crates/mandrake-server/server.example.toml` so players can run local or LAN bot matches out of the
box or copy `server.example.toml` to `server.toml` to customize settings.

## Config file (`mandrake_server::config`)

`Config::load` reads a TOML file; unknown keys are errors. Relative paths are relative to the
config file's folder.

| Key | Default | Meaning |
|-|-|-|
| `game_kind` | `"myth2"` | `"myth2"`, `"tfl"`, or `"myth3"`: one game per server instance |
| `data_dir` | required | the game folder (`tags/`, and `plugins/` unless `plugins_dir`; for TFL, `tags/*.gor` and `tags/Local`; for Myth III, `tags/small.tag` and `plugins/ffPatch.tag`) |
| `tfl_wire` | `"mandrake"` | TFL only: `"mandrake"` or `"1.5"` (`TflWireMode::Stock15` for stock TFL 1.5 peers) |
| `tfl_plugin` | none | TFL only: optional external `.gor` plugin name, filename/stem, or hex checksum in `tags/plugins/` |
| `tfl_data_words` | auto / stock 1.5 | TFL only: optional explicit two-word data checksum override |
| `plugins_dir` | `data_dir/plugins` | the plugins folder, if elsewhere |
| `port` | 3453 (`config::DEFAULT_PORT`) | the TCP port (and its UDP twin, see networking.md) |
| `name` | `"Myth II Server"` | the server's player name and the game's name |
| `films_dir` | `films` | where each game's film goes |
| `work_dir` | `work` | where a game folder is put together when `plugins_dir` is apart from `data_dir` |
| `download_url` | `config::DEFAULT_DOWNLOAD_URL` (`http://{host}:8080/plugins/`) | base URL for our clients' plugin downloads; `""` offers none |
| `experimental_m3_maps` | `false` | Myth II only: enable experimental Myth III multiplayer mapsets in Myth II |
| `myth3_data` | none | Myth II only: optional Myth III install folder for experimental Myth III mapsets |
| `m3_maps_dir` | `m3_maps` | Myth II only: folder of Myth III MP `.tag` mapsets and balance overlays (relative to config dir) |
| `m3_assets_dir` | `m3_assets` | Myth II only: folder of imported Myth III base assets (relative to config dir) |
| `bot_params` | none | optional path to a `BotParams` TOML file overriding all bots' parameters (relative to config dir; `--bot-params` wins) |
| `bot_policy` | none | optional path to a quantized `Q8` `TacticalPolicyNet` TOML file overriding all bots' policy network (relative to config dir; `--bot-policy` wins) |
| `lobby_message` | none | optional trimmed non-empty string whispered privately by `Server` to each human player joining the lobby |
| `[plugins]` | `allow_downloads = false`, `allow_peer_uploads = false`, `max_download_mb = 512`, optional `offered_plugins` | server-wide HTTP and peer `M2PT` plugin transfer policy: HTTP `/plugins/<checksum>` & `/api/plugins/<checksum>` remain off unless enabled; single-room and multi-room proxies strictly serve active third-party lobby plugins and never stock or patch archives |
| `[game] description_file` | none | a type-6 message as it travels, as the base description |
| `[game] map` | | the map's mesh tag, four characters (required unless the base has one) |
| `[game] plugins` | `[]` | optional list of plugin names (filename, header name, or stem in `plugins/`) resolved with wire checksums for the initial lobby and as the default for `[[game.rotation]]` entries |
| `[game] game_type` | | the game type (0 Body Count, 2 Last Man on the Hill, ...) |
| `[game] time_limit_minutes` | | the time limit (`1..=240`, 1800 ticks a minute) |
| `[game] planning_time_seconds` | `0` | pre-game planning / unit-trading timer in seconds (`0..=600`, converted to 30 Hz ticks) |
| `[game] difficulty` | | |
| `[game] max_players` | | at most this many players; also the cap on the owner's choice |
| `[game] cooperative` | | true/false: game option `0x80` (`COOPERATIVE`) |
| `[game] unit_trading` | | true/false: game option `0x1000` (`UNIT_TRADING`) |
| `[game] veterans` | | true/false: game option `0x20` (`VETERANS`; when false, also clears `0x40` `CARRY_VETERANS`) |
| `[game] password` | `""` | the game's password |
| `[[game.rotation]]` | `[]` | ordered list of map rotation entries (`map`, optional `game_type`, optional `time_limit_minutes`, and optional `plugins` override across Myth II, TFL, and Myth III: omit to inherit `[game] plugins` / `tfl_plugin`, or set `plugins = []` to switch back to stock maps; Myth II also auto-attaches `Patch 1.8.5 Maps` or `m3_in_m2` virtual plugins when required by the target map) |
| `[metaserver]` | none | Myth II, TFL, and Myth III (`MetaserverHostConfig`): `host`, `port` (default `6321`), `login`, `password`, `room_id`, `advertised_port`, `allow_private_proxy_connect` (default `false`) |
| `[control]` | none | one server (not with `[rooms]`): `bind`, a loopback address and port where a controlling program connects (see *A controlling program*) |
| `[rooms]` | `enabled = false` | on-demand multi-room mode (`RoomsConfig`): `enabled`, `max_rooms` (`8`, clamped `1..=64`), `port_start`..=`port_end` (`3453`..=`3460`), `bind_addr` (`0.0.0.0`), `control_bind` (`127.0.0.1:3452`), `allow_non_loopback_control` (`false`), `idle_timeout_secs` (`120`), `empty_reap_secs` (`30`), `create_rate_limit_per_ip` (`5` per 60 s), `public_host` |

`Config::description` builds the first lobby's description: the base (the description file's,
or a new host's from `mandrake_session::net::host_description`), then the `[game]` keys over it, the
server's name as the game name, option 0x10000 always set, and the password flag from the
password. A description with no map is an error.

`Config::game_dir` is the folder the engine's tag search reads (`<dir>/tags`, `<dir>/plugins`):
`data_dir` itself, or, when `plugins_dir` is elsewhere, `work_dir/game` rebuilt at each start with
symbolic links to `data_dir`'s entries and to `plugins_dir` as `plugins` (Unix only).

`download_url` must start with `http://` or `https://`, end in `/`, and be at most
`mandrake_net::ours::DOWNLOADS_URL_MAX` bytes. `{host}` in it is replaced by the client with the host
name it joined by, so one config works for any address.

`docker/server.toml` is the image's default: `data_dir = "/data/myth2"`,
`plugins_dir = "/data/plugins"`, `port = 3453`, `films_dir = "/films"`,
`work_dir = "/tmp/mandrake-server"`, `download_url = "http://{host}:8080/plugins/"`, and a first game on
`map = "85gi"` (Gimble in the Wabe), `game_type = 0`, `time_limit_minutes = 10`,
`max_players = 16`.

## Who starts the game

### The owner (`mandrake_server::owner`)

The **first of our clients to join a lobby** owns it. Our clients recognise the server by the mark
in player 0's record (`mandrake_net::ours::SERVER_MARK`) and say `Ours::Hello`; `Owner::hello` makes the
first one in a lobby that hasn't started the owner and tells it with `Ours::Owner`. When
`[plugins] allow_downloads = true` (or when `download_url` is explicitly set to a custom external
URL rather than the server's default self-hosted `/plugins/` endpoint), each Hello sender also gets
`Ours::Downloads` (`Config::effective_download_url`).

The owner has the host's controls through extension messages (`Owner::request`):

- `Ours::Description` (the owner's Game Options): checked by `owner::check_description` (a 1.8.5
  game, every plugin present in the game folder by name with the description's checksum, the map
  among the tags), forced to keep option 0x10000, held to the config's `max_players` (the owner is
  told in chat, as `owner::SERVER_NAME`), its password flag set from the password in force, then
  applied as the host's Game Options OK (`mandrake_net::endpoint::Host::set_options`: new description
  to everyone, every Ready cleared). A refused one sends the current description back to the
  owner.
- `Ours::Boot`: the host's Boot Player (`Host::boot`).
- `Ours::Lock`: Close Game / Open Game (`Host::set_accepting`).
- `Ours::Password`: the password from now on; an empty one keeps the config's (the owner never
  sees the config's password).
- Configuration code 100 to 0xfe: **Start** in the lobby (refused while any other player isn't
  Ready; the owner need not be) and **Restart Game** in the postgame.
- `Ours::ForceEnd` in a game: the pause dialog's Rehost Game (2) or Restart Game (3). The server,
  being the host, runs the forced end itself, so every peer gets command 0x15 stamped from
  player 0.

`Policy` holds what the server keeps from the config over the owner's requests (the password and
the maximum of players). **When the owner leaves, the game ends for everyone**: in the lobby the
server closes it; in a game it sends the forced end (Rehost), writes the film once that has come
back stamped, runs the end barrier and leaves.

### A controlling program (`mandrake_server::control`)

With `[control] bind = "127.0.0.1:PORT"` a program on the same machine owns the game, for a server
run from a web site or a bot. No player becomes the owner, whatever client they use, and the
autohost rule is off: the game starts when the program says so.

One program at a time connects over TCP. Both sides send JSON objects, one to a line. A command is
`{"cmd": NAME, ...}`, with an optional `id` that its reply repeats:
`{"reply": ID, "ok": true, "result": ...}` or `{"reply": ID, "ok": false, "error": WHY}`.

| Command | When | |
|-|-|-|
| `state` | always | sends the state again |
| `maps` | always | the reply has every network map in the game folder: `map` (tag), `name`, `mapset`, `game_types`, `max_teams`, `plugins` |
| `game` | lobby | changes the game: `name`, `map`, `plugins` (`[{"name", "checksum"?}]`; a new `map` without them has none), `game_type`, `time_limit` and `planning_time` in seconds (0: none), `difficulty`, `max_players`, and true or false for `teams`, `alliances`, `unit_trading`, `veterans`, `show_enemy`, `cooperative`, `deathmatch`, `tfl`, `anti_clump`. What isn't given stays. Checked as an owner's Game Options are; clears every Ready |
| `start` | lobby | refused while a player isn't ready, unless `drop_unready` is true, which removes them |
| `lock`, `password` | lobby | `locked`: true or false; `password`: `""` for none |
| `boot` | always | `player`: their id |
| `say` | always | `text`; out of the game also `player` (to one) and `name` (whose line it is, "Server" by default) |
| `end` | game | ends the game with its scores, as the host's Rehost |
| `lobby` | postgame | takes everyone back to the lobby |
| `close` | always | ends the server |
| `anonymous` | lobby | `aliases` (1 to 64: `{"name", "team", "primary", "secondary", "caste", "coat_of_arms"}`, colours as 0xRRGGBB) shows the players as these, dealt in join order; without `aliases` they are themselves again. See below |
| `bots` | lobby | `arg`, and `player`: runs that player's `.bot <arg>` as if they owned the game. Without `player` it is the program's own, answered to everyone: `max` fills the map's empty starts. Players' own `.bot` commands only reach the program, which decides who may |
| `trades` | lobby, game | `auto`, true or false: when a game starts, the server makes the unit trade for every team a person captains (bots trade for themselves), planned as the server's bots plan theirs and sent as the captain. Captains can also ask with `/autotrade` (or `.autotrade`) in any chat: in the lobby it is remembered for the next game, in planning time it trades at once. Trades need unit trading and a planning time. `templates` (optional, each command replaces the last): trades to make in place of the bots' plan, `[{"army": "dwar:2:0:4:1,wam1:8:0:16:1", "counts": [3, 5], "min_size": 3}]`. `army` names the team's trade rows in order as `tag:count:minimum:maximum:tradable` (the website's trade templates use the same names); the first template whose army matches, whose `min_size` the team's player count reaches, and that keeps to the rows' limits and the budget is traded. `splits` (optional): how teams with an army (before the trade) share units out, `[{"army": "…", "size": 2, "roles": [{"Maul": 5.0}, {"Maul": 3.8}]}]`, `roles` being the captain then teammates, unit name (the monster's singular name) to average count. Once a trade the server made has gone through, the captain's units are handed out in those proportions with the captain's own detaches, teammates taking the roles after the captain's in player order |

The server sends `{"event": "state"}` on connecting and at each change: `phase` (`lobby`,
`starting`, `game`, `postgame`), `game` (the settings above, with `map_name`), `players` (`id`,
`name`, `team_name`, `team`, `ready`, `user_id`, their metaserver account or 0, `bot`, whether it
is one of the server's bots, and `real_name`), `locked`, `password`, `anonymous` and `games`, the
number played. `{"event": "chat", "player", "text"}` is a line said to
everyone, in the lobby, the game or the postgame; whispers and team chat aren't passed on, except
`.bot` commands, which clients whisper to the server.
`{"event": "game_end"}` has the `film`, `ticks`, `out_of_sync` and `stopped`.

In an anonymous game the server keeps the players' records itself and sends everyone, the player
included, the same alias: name, team name, colours, coat of arms and a distinct caste (clients order
players by caste, which would otherwise tell who is who). Lobby chat is shown under the alias, and
`real_name` keeps who each player is for the program. Metaserver user IDs stay on player records for
metaserver scoring, so `.userid` and saved films still carry them. Bots keep their names. A player
who leaves keeps their alias until the next `anonymous`, so units of someone who dropped keep it too.

The game goes on when the program disconnects, and a new connection starts with the state. A
postgame with no program connected goes back to the lobby after 30 seconds.

### The autohost rule (`mandrake_server::autohost`)

A lobby with no owner (only original-game players) starts by the original autohost rule
(`Autohost::poll`, `Autohost::holds`, over `Seat`s, giving `Action`s). Each lobby poll, from 5 s
after the lobby opened, the server's own player left out:

- `n` players, `r` of them ready, `k` ready "sides" (a ready player with no team is one; a team is
  one if any of its players is ready);
- when `r >= max(2, (n + 1) / 2)` and `k >= 2` (1 in a co-operative game) a 20 s countdown runs,
  announced in chat in the name `autohost::NAME` ("Autohost"): "Game will begin in 20
  seconds...", then at 10 s and 15 s, and at 20 s "Starting game...": players not ready are
  kicked and the game starts;
- if the rule stops holding during the countdown: "Game start aborted.".

After a game with no owner the postgame waits `game::AUTOHOST_RESTART` (30 s, saying "Game will
restart in 30 seconds.") and restarts with the same players.

## Dedicated-server bots & lobby chat commands (`mandrake-bot`, `mandrake_server::lobby`)

Myth II, The Fallen Lords (TFL), and Myth III lobbies on `mandrake-server` support server-side
tactical bot seats and lobby management chat commands without changing the original wire protocols
or `.m2rec` / `.tflrec` / `.m3rec` film formats:

- **Lobby commands, difficulty tiers, and bot teams**:
  - **`.bot` / `.bots` (and `!bot` / `!bots`)**: `.bot <num> (easy/normal/hard) (team/ffa)`
    (tokens accepted in any order) sets the bot count (clamped to the map's open army/seat
    capacity, also accepting `max`/`fill`, `clear`/`off`, and relative `+N`/`-N`), optional lobby
    bot difficulty (`normal` by default; aliases `medium`/`norm` and `vet`/`veteran` are also
    accepted), and optional team mode (`ffa`/`solo` by default, or `team`/`teams` when the **Teams**
    game option is enabled). `.bot max` / `.bot fill` enters sticky fill-to-max mode across map/mode
    switches, map rotations, and player departures (preserved by difficulty/team-only `.bot`
    commands and cleared on an explicit count, `clear`/`off`, `+N`/`-N`, bot boot, unsupported/co-op
    mode, or an empty lobby). `.bot (easy/normal/hard)` switches difficulty and `.bot team` / `.bot
    ffa` toggles bot teaming without changing the count, `.bot 0` clears all bots, and bare `.bot`
    / `.bots` (or `.bot help` / `.bot ?`) reports the active count, cap, difficulty, and team mode.
    When bots are added or configured while human players still need to ready up, the server
    broadcasts `"Ready Up! Click Ready to start the 20s Autohost countdown."` in ownerless autohost
    lobbies (or `"Ready Up!"` in owner lobbies with unready guests).
  - **`.help` (and `!help`)**: whispers `LOBBY_HELP_CHAT` listing the server's lobby chat commands.
  - **`.mode [mode]` / `.modes` (and `!mode` / `!modes`)**: `.modes` (or `.mode` with no argument /
    `help` / `?`) whispers the active game type and supported mode tokens (`bc`, `stb`, `lmoth`,
    `scav`, `rally`, `ctf`, `bop`, `ter`, `cap`, `koth`, `stampede`, `ass`, `hunt`, or `0..=12`);
    with a mode token, `.mode <mode>` validates and switches the lobby's game type (owner-only when
    a game owner is present), clears Ready states, and reconciles bot capacity.
  - **`.map [4cc|name]` / `.maps [query]` (and `!map` / `!maps`)**: `.maps [query]` lists the
    current map and installed multiplayer maps (optionally filtered by substring); `.map <4cc|name>`
    switches the lobby to a 4-character mesh tag or a unique map-name match (resolving plugins via
    `mandrake_host::resolve_plugins_for_target_map`, including auto-attaching Myth II `Patch 1.8.5
    Maps` or `m3_in_m2` virtual plugins when needed).
  - **`.next` (and `!next`)**: advances immediately to the next entry in `[[game.rotation]]` (owner-only
    when an owner is present; ownerless autohost lobbies also advance automatically after each
    finished match).

  Mandrake desktop and web clients recognize `.bot`, `.bots`, `.help`, `.mode`, `.modes`, `.map`,
  `.maps`, and `.next` in `is_our_server` lobbies and whisper them privately to player 0
  (`ChatTo::Player(0)`); original Myth II 1.8.5, TFL 1.5, and Myth III 1.3.1 clients can whisper
  `.<cmd> ...` to row 0 or send `!<cmd> ...` in public lobby chat. Each human player joining a
  Myth II, TFL, or Myth III lobby receives a private `Server` welcome line (`game::BOT_WELCOME_CHAT`,
  plus optional configured `lobby_message`) with `.bot` / `!bot` instructions.
- **Permissions and human presence**: when a lobby has an owner (`Owner`), only the owner may
  change the bot count (the owner can also click **Boot** on a bot row); in an ownerless autohost
  lobby, any human player may run `.bot <num>` / `!bot <num>`. Autohost still requires at least
  one ready human player to start, a lobby with zero humans clears all bots (and reports `0` active
  players to `RoomManager`), and a running match deserted by all humans ends normally.
- **Supported modes**: all 13 non-cooperative multiplayer game types (`0..=12`) across Myth II,
  TFL, and Myth III — **Body Count** (`0`), **Steal the Bacon** (`1`), **Last Man on the Hill**
  (`2`), **Scavenger Hunt** (`3`), **Flag Rally** (`4`), **Capture the Flag** (`5`), **Balls on
  Parade** (`6`), **Territories** (`7`), **Captures** (`8`), **King of the Hill** (`9`),
  **Stampede** (`10`), **Assassin** (`11`), and **Hunting** (`12`). Enabling Co-op removes existing
  bots with a lobby chat notice.
- **Map capacity and post-auth eviction**: `owner::max_bots_for_lobby` resolves open army slots per
  game — `owner::map_army_slots` for Myth II (`MeshTag` palettes and `MeshMapActions` reserved
  teams), `tfl_game::map_army_slots` for TFL (`TflMesh` unit palettes), and
  `m3_game::map_army_slots` for Myth III (`M3MeshTag` starting locations / unit palettes and `prta`
  reserved teams). When **Teams** is enabled, each teamed human group counts as 1 occupied army
  slot (each solo human counts as 1); in `ffa` mode bots are capped by
  `min(army_slots - human_teams, max_players - 1 - humans)`, while in `team` mode all bots share 1
  army slot and scale up to `max_players - 1 - humans` whenever at least 1 army slot is open. While
  replaceable bot seats exist, the host stays open and unlocked on the metaserver
  (`metaserver_game_snapshot`, excluding both bots and a dedicated server's observer seat from
  advertised `player_count` so an empty lobby reports `0`, and excluding bots from
  `metaserver_player_ids`); a bot is evicted only after a joining human's `JoinRequest` passes
  password, gameplay-version, and metaserver checks.
- **Bot-only team isolation and automatic `Detach` delegation**: every bot `PlayerData` record
  carries `mandrake_net::ours::BOT_MARK` with `team_locked = 1`, `ready = 1`, and the game's
  matching player version/build (surviving bots return to the reopened lobby after postgame with
  `ready = 1` and their bot team preserved). Humans and bots are strictly separated: `team_locked = 1`
  disables **Join Team** on bot rows, the host rejects `SEAT` and `PlayerDataChanged` attempts for
  humans to join a bot team or bots to join a human team, and toggling **Teams** off automatically
  disbands the bot team. In `team` mode with 2 or more bots, the first bot is the locked team
  captain (promoting the next bot if removed) and at match start automatically splits and detaches
  units to its bot teammates using the native wire `Detach` command (Myth II cmd 11, TFL cmd 10,
  Myth III cmd 12); teamed bots strictly command only their own `player_index` units while treating
  teammates' units as friendly for healing, focus fire, and friendly-fire avoidance.
- **Game-agnostic world adapter and parameterized tactical brain**: each bot is an in-memory
  `mandrake_net::Joiner` on `Host` (no extra sockets or threads; compatible with both Mandrake and
  Stock 1.5 TFL wire modes), answering barriers and `0 ms` pings automatically. During active play
  (`Server::play` for Myth II, and `DedicatedGameDriver::step_bots` in `match_loop.rs` for TFL and
  Myth III), `BotMatchRoster` steps one integer-only `BotBrain` per bot (`BotParams::EASY`,
  `NORMAL`, or `HARD`) against a read-only `BotWorldView` + `BotCommandEncoder` adapter
  (`Myth2WorldView`, `TflWorldView`, or `M3WorldView`) with a private `BotRng` (never mutating sim
  state or drawing from the sim RNG). Myth II and Myth III emit a tick-0 `SyncFormation` (TFL uses
  built-in formations without `SyncFormation`), followed by staggered (`bot_slot * 5` ticks),
  rate-limited (`1/s` Easy, `3/s` Normal and Hard) wire commands stamped by `Host` and recorded
  into `.m2rec`, `.tflrec`, or `.m3rec`:
  tag-driven unit classification (`MeleeVanguard`, `RangedDirect`, `ExplosiveArtillery`,
  `Detonator`, `HealerSupport`, including `duds_in_water` for media-extinguished explosives and
  Myth III `M3SpecialAbilityKind::Instant` vs `Targeted` special handling), fair perception
  (ignoring invisible/submerged enemies, staying idle during `planning_time` while preserving
  post-planning opening windows, and maintaining strictly fair last-seen fog-of-war `EnemyMemory`
  with reflected-spawn and high-ground quadrant scouting on `Normal` and `Hard`), 1-cell
  heightfield ballistic LOS (`has_clear_ballistic_los`) and `4x4`-cell terrain/media (including
  shallow-water) influence grids, humanized reaction latency (`reaction_delay_ticks`), a single
  virtual-camera attention window (`attention_radius_wu`), bounded perpendicular trajectory juking
  (`juke_chance_pct`), quantized `Q8` integer tactical policy priors (`TacticalPolicyNet`: `20 -> 24`
  macro/formation trunk, `14 -> 12 -> 1` pairwise `(squad, task)` utility head, and `8`-feature
  target ranking, active on `Normal` and `Hard` with Body Count objective masking and a hard LMOTH
  endgame hill override), declarative 13-mode `SquadTask` candidate generation (`HoldZone`,
  `StageHighGround`, `AttackCluster`, `PerchOverwatch`, `ScreenBetween`, `EscortTarget`,
  `FetchObject`, `RetreatSafe`, `RoamExplore`), 4-second (`120`-tick) analytical combat-trade and
  ballistic LOS micro-lookahead (travel ETA, outgoing/incoming damage with wet-dud discounting,
  unreturned ranged poke exposure, AoE/choke hazard, and FFA crossfire vs. third-party/human-leader
  opportunity), marginal multi-squad utility allocation with universal per-squad task continuity
  inertia, vanguard-screened ranged/artillery tethering, minor-decoy objective discipline, 1v1
  owned-hill retention, anti-rush frontline bracing, underdog last-stand `DecisiveCommit` charges,
  and live `team_damage_score` 1v1 Body Count lead/deficit awareness (yielding multi-axis flanks,
  `PokeAndScreen` perches, KOTH/LMOTH hill staging & commits,
  Territories/Flag Rally/Scavenger Hunt multi-flag splits, Stampede escort, Hunting prey pursuit,
  Steal the Bacon/Captures ball control, Assassin VIP guard/hunt splits, Capture the Flag
  defense/attack splits, and Balls on Parade defense/recovery & raiding), learned 4-class and
  anti-AoE loose formations with close-clash line snapping, anti-ball vanguard cohesion and
  front-rank melee gang-focus, squad spacing, wet-dud and friendly-fire splash gating, artillery
  throw-windup lock protection, dry-ground shoot-step ranged and unscreened artillery kiting
  (`Normal` and `Hard`), `Normal`/`Hard` pre-game slow-fodder upgrades and opening Wight-pop roster
  synergy, `PickUp` scavenging (pus packets, explosives, and artifacts),
  undead-safe non-duplicate healing, satchel/bottle avoidance, and distance-weighted detonator
  flank-strikes, last-stand specials, and 1v1 lone-Wight concede etiquette.
- **Runtime bot overrides and sidecar discovery (`resolve_bot_overrides`)**: mapmakers and server
  operators can supply custom trained `BotParams` (`.bot.toml`) and `TacticalPolicyNet`
  (`.policy.toml`, backward-compatible with legacy version 3 files omitting `task_*` tables) files
  for any Myth II, TFL, or Myth III match. Params and policy are resolved
  independently at match start in priority order:
  1. explicit `--bot-params` / `--bot-policy` CLI flag or `bot_params` / `bot_policy` key in
     `server.toml`,
  2. plugin sidecars beside active plugin files in reverse load order (top plugin wins):
     `<plugin_path>.bot.toml`, then `<plugin_dir>/<plugin_stem>.bot.toml` (and `.policy.toml`),
  3. per-map sidecars under `<game_dir>/bots/<mesh>.bot.toml` and `<mesh>.policy.toml`
     (`<mesh>` sanitized to ASCII alphanumeric).
  Missing or malformed TOML files log a warning and fall back to the next tier or the game's
  built-in `BotDifficulty::params_for` / `TacticalPolicyNet::default_for` defaults without
  blocking match start.
- **Headless benchmark, behavioral cloning, and trainer (`mandrake-bot-arena`)**: runs
  multi-threaded socket-free lockstep `Simulation` (Myth II), `TflSim` (TFL), and `M3Sim`
  (Myth III) matches plus Myth II `.m2rec` film replays. `bench`, `train`, and `refine-policy`
  accept `--game <myth2|tfl|myth3>` (default `myth2`, resolving `MYTH2_DATA_DIR`, `TFL_DATA_DIR`,
  or `MYTH3_DATA_DIR` / `--data-dir` and default maps `85gi,10ph,50gu`, `58cm`, or `20ca`),
  `--plugins <name1,name2,...>` to layer mod/map plugin archives on top of base tags, and
  `--game-types <0,1,4,...>` (aliases `--game-type`, `--modes`; validated `0..=12`, rotating across
  all supported `(map, mode)` pairs):
  `mandrake-bot-arena bench` computes mirrored-seed W/L/D, Elo + 95% CI, damage trade,
  friendly-fire, wet-dud, and projectile dodge rates (with optional `--films-dir` to write
  `.m2rec`/`.tflrec`/`.m3rec` films); `mandrake-bot-arena imitate` performs pure-Rust `.m2rec`
  behavioral cloning of macro postures, formations, pairwise `(squad, task)` utility ranking, and
  pairwise focus-fire target priority into a quantized `Q8` `TacticalPolicyNet`;
  `mandrake-bot-arena refine-policy` runs L2-anchored mirrored self-play output- and task-head
  refinement (defaulting `--init baked` to `TacticalPolicyNet::default_for`);
  `mandrake-bot-arena train` runs antithetic rank-weighted diagonal NES `BotParams` tuning within
  humanization clamps using per-game presets (`BotDifficulty::params_for`); and
  `mandrake-bot-arena trace-film <FILM.m2rec>` (`--data-dir`, `--extra-plugins-dir`, `--difficulty`,
  `--bots`, `--bot`, `--every`, `--max-ticks`) replays a recorded Myth II film and prints
  chronological tactical bot/human decision traces. Modders can train
  plugin-specific bot profiles with
  `mandrake-bot-arena train --plugins MyMod --maps <4CC> --game-types 0,5 --out plugins/MyMod.bot.toml`
  and `mandrake-bot-arena refine-policy --plugins MyMod --maps <4CC> --game-types 0,5 --out plugins/MyMod.policy.toml`,
  then drop the resulting sidecars beside the plugin for automatic runtime loading in
  `mandrake-server`.

## One lobby and its games (`mandrake_server::server`, `lobby/`, `match_loop`)

`Server::new(config)` prepares the game folder, the description and `films_dir`.
`Server::host_one(addr, lobby_timeout)` runs one lobby to its end and returns `Hosted` (its
`GameResult`s, whether it timed out, the refused starts):

1. **Lobby.** `mandrake_net::endpoint::Endpoint::host_at` with the server's own player (its record
   carrying `SERVER_MARK`, which also turns on the host's hardening, see networking.md). The loop
   polls the endpoint, handles `HostEvent`s (Hello, the owner's requests, its Start, its leaving),
   runs the autohost rule when there is no owner, logs latencies every 10 s, and waits for
   arrivals (`Endpoint::wait`, 5 ms at most). When a human player joins the lobby (never player 0
   or a virtual bot seat), the server whispers the room's `https://<public_host>/join/<room>`
   invite link or room code fallback (`format_room_invite_chat`) if `Server::room_invite` is
   configured, followed in Myth II, TFL, and Myth III lobbies by `BOT_WELCOME_CHAT` explaining
   `.bot <num>` / `!bot <num>` across native, web, and original clients.
2. **Start with the map loaded first.** Before the Start goes out, the server takes the new-game
   data the Start will give (`Host::start_preview`), loads the map and the sim from it
   (`game::start_sim_with`), and only then sends the Start (`Host::start`) with the same seeds. A
   map that doesn't load is a refused start: nothing is sent, the players stay in the lobby, the
   owner (or everyone, in the autohost's name) is told "Cannot start: the map doesn't load on the
   server." When the server's own code 100 comes back, the new-game data is compared with the one
   loaded; if it differs the map is loaded again.
3. **Play** (`Server::play`). The tick loop, the same as the client's headless network game:
   - poll (`mandrake_session::net_game::NetLoop` inside `Net`): stamped commands into the sim in arrival
     order, the horizon, barrier ends;
   - once the pre-game barrier is through, the 30 Hz poll clock
     (`mandrake_session::net_game::PollClock`), the head of the tick (`Simulation::net_head`, which also
     takes a pending game-speed change), the tick gate
     (`mandrake_sim::game_speed::GameSpeed::advance_network`), and the tick bodies;
   - after the batch, the SYNC timer and the sim's outgoing commands (the SYNCs, DROP_PLAYERs,
     the forced end) up the host's own loopback, unstamped, like any player's;
   - a frame is about 4.17 ms (`FRAME`); the loop waits for arrivals for the rest of it, so a
     command is stamped and relayed as it arrives, not at the next frame.
4. **End.** At the sim's game over (or when everyone has left) the film is written and the end
   barrier begins. Then the postgame: with an owner it waits up to 30 minutes for its Restart
   Game; with none, the autohost's 30 s restart; a Restart (forced end kind 3) has no postgame and
   the next game starts at once. A restart reopens the lobby on the same endpoint with the players
   kept and the last game's veterans (the sim's `Simulation::monster_initializers`, sent as the
   start's VETS in a co-operative game). After `--games N` games, or with no one left, the server
   waits 5 s (so every peer sees the end barrier through) and leaves.
5. **A stop.** If the server's sim stops (it reached something it can't run), the server logs it
   once and ends the game for everyone as the host's Rehost Game would: the forced end (kind 2)
   from player 0, the film written once it has come back stamped (or after 5 s), the end barrier,
   and the postgame. Before the game began, the players are dropped instead.

The server never takes part in the game as a player: it gives no orders, and its observer record
is placed after the players in the sim's player order.

### Films & match stats sidecars (`mandrake_server::stats`)

`<films_dir>/<NNN>-<unix seconds>.m2rec` (or `.tflrec` for TFL, `.m3rec` for Myth III) in
single-room mode (tag name `Server Game <n>`), or `<films_dir>/<room>-<NNN>-<unix seconds>.m2rec`
in multi-room mode (tag name `Server Game <room> <n>`), where `NNN` (three digits) is the game's
number since that server or room instance started, as each peer records it: the new-game data with
the server's player local, the last game's veteran table, every stamped command received in order
(NULLs excluded), and the end tick (the forced end's tick when the game was ended by one). Any copy
of the original game can replay it; it should hold the same commands at the same ticks as every
player's own film ([films.md](films.md)).

For finished Myth II matches, the server also writes an atomic `<stem>.stats.json` sidecar beside
the `.m2rec` film (`stats::MatchSummary`, `MATCH_SUMMARY_SCHEMA_VERSION = 1`: map tag/name, game
type, duration ticks, end code, out-of-sync count, bot difficulty, and per-team / per-player
placements, bot/human flags, metaserver IDs, drop flags, kills, losses, damage dealt, and damage
taken). Existing `.m2rec` films can also be summarized offline with
`mandrake-server --film-stats FILM.m2rec --data-dir DIR [--plugins-dir DIR] [--out JSON]`.

### Logging

Every line goes to stdout. Lines are prefixed by phase (`lobby:`, `game:`, `mandrake-server:`); they
cover joins and leaves, the owner's requests, the autohost's lines, refused records and messages
of the hardening, every DROP_PLAYER and CHAT as its tick runs, the lead, the lobby's round trips,
every out-of-sync report of the server's sim, and each game's summary.

## Dedicated-host metaserver auto-registration (`mandrake_server::metaserver_host`)

When `[metaserver]` is configured on a Myth II, TFL, or Myth III `mandrake-server` instance,
`DedicatedMetaserver` automatically logs into the configured metaserver using the matching game
identity (`MYTH2`, `MYTH1`, or `MYTH3`), joins `room_id` (tracking server-initiated `MoveRoom`
transitions via `active_room_id`), opens the host listener in metaserver mode (no-greeting
handshake with `on_metaserver = true`), advertises the live lobby (`build_hosted_game_blob_for_kind`),
updates player counts and in-progress flags as matches start and end, reports team rosters and
post-game scores across Myth II, TFL, and Myth III (`mandrake_session::metaserver_scoring`), streams
recorded `.m2rec` films for Myth II rooms (queuing pending score/film flushes across mid-game
`MoveRoom` or reconnects), and reconnects with exponential backoff (`INITIAL_RECONNECT_BACKOFF` 2 s
up to `MAX_RECONNECT_BACKOFF` 60 s, `next_backoff`).

Reverse-connect proxy requests from the metaserver (`HostProxyConnect`) are bounded to
`MAX_PENDING_PROXY_DIALS` (8) concurrent outbound dials and checked against
`proxy_target_allowed` (wrapping `mandrake_net::metaserver::is_private_or_special_ip`), rejecting
private/special IPs unless `allow_private_proxy_connect = true`. Accepted outbound streams attach
to the host via `Endpoint::accept_outbound_stream`.

## Standalone network bot client (`mandrake-bot`, `mandrake_bot::bot_client`)

`mandrake-bot` (`crates/mandrake-bot`) connects to any Myth II 1.8.5, The Fallen Lords 1.5, or
Myth III 1.3.1 game host (original or Mandrake) as one or more ordinary external joining players,
runs a single local deterministic lockstep simulation (`Simulation` with `NetRole::Joiner`,
`TflSim`, or `M3Sim`, preserving surviving veteran initializers across rematches and buffering
secondary-seat commands for seamless primary promotion), and drives all bot seats through the shared
`mandrake_bot::BotMatchRoster`.

```sh
mandrake-bot [<HOST:PORT>] [OPTIONS]
```

- **Direct and metaserver joins**: pass `<HOST:PORT>` for direct LAN/IP joins, add
  `--metaserver-join` for no-greeting metaserver / reverse-connect proxy endpoints, or pass
  `--metaserver <HOST:PORT>` with `--meta-login` / `--meta-password` (or `MANDRAKE_META_PASSWORD`),
  optional `--meta-room <I16>`, and `--meta-game-id <U32>` or `--meta-game-name <STR>` to look up a
  listed game's host or proxy `ip:port` via `MetaserverClient` and join automatically with
  no-greeting framing.
- **Game & bot options**: `--game <myth2|tfl|myth3>` (default `myth2`), `--tfl-wire <mandrake|1.5>`
  (default `1.5`), `--password <STRING>` (fallback `MANDRAKE_BOT_PASSWORD`), `--user-id <U32>`,
  `--count <1..=15>` (clamped to lobby capacity; seat 0 runs the shared lockstep sim and secondary
  seats promote to primary if seat 0 is booted), `--difficulty <easy|normal|hard>` (default
  `normal`), `--team` / `--ffa` (default `--ffa`), `--name <NAME>`, `--team-name <NAME>` (default
  `"Bots"`), `--bot-params <PATH>`, `--bot-policy <PATH>`, `--data-dir <PATH>` (auto-discovered if
  omitted), `--plugins-dir <PATH>`, `--games <N>` (default `0` = stay across restarts),
  `--lobby-timeout <SECS>` (default `180`), `--idle-leave-secs <SECS>` (default `10`), and
  `--films-dir <PATH>`.
- **External peer identity**: `mandrake-bot` joins without `BOT_MARK`, so `mandrake-server` hosts
  keep their in-process virtual bot management completely separate and honor external bot `SEAT`
  team requests.
- **Exit codes**: `0` clean exit (reached `--games`, kicked, host closed, lobby timeout, or no
  humans left), `1` CLI/config error, `2` network/join/metaserver error, `3` missing assets or
  unsupported mode (co-op, mid-game join, network savegame, missing map/plugin), `4` runtime sim
  stop or out-of-sync.

## Standalone metaserver (`mandrake-metaserver`, `mandrake_server::metaserver`)

`mandrake-metaserver` runs a self-hosted Myth II / TFL / Myth III metaserver (login listener on
port `6321` by default plus one TCP listener per configured room). Myth II (`MYTH2`), TFL
(`MYTH1`), and Myth III (`MYTH3`) clients share the same wire framing and login/room lifecycle
while keeping their advertised game blobs separated by gameplay version:

```
mandrake-metaserver [CONFIG.toml] [--bind ADDR] [--login-port PORT] [--advertised-host IP] [--recordings-dir DIR] [--no-guests]
```

- **`MetaserverConfig` (`metaserver/config.rs`)**: `bind_addr`, `login_port`, `advertised_host`,
  `allow_guests` (`FIRST_GUEST_USER_ID = 0x8000_0000`), `recordings_dir`, room definitions
  (`RoomConfig`), static accounts (`AccountConfig`), and DoS bounds (`DEFAULT_MAX_CONNECTIONS = 256`,
  `DEFAULT_MAX_SEND_QUEUE_BYTES = 4 MiB`, `DEFAULT_MAX_RECORDING_BYTES = 32 MiB`,
  `DEFAULT_KEEPALIVE_IDLE_SECS = 15`, `DEFAULT_KEEPALIVE_MISSED_LIMIT = 3`,
  `DEFAULT_DEAF_TIMEOUT_SECS = 420`, `DEFAULT_LOGIN_IDLE_TIMEOUT_SECS = 60`).
- **`MetaserverHandle` (`metaserver/mod.rs`)**: coordinates `transport.rs` (non-blocking login &
  room TCP listeners), `state.rs` (accounts, rooms, games, buddies, orders), `handlers.rs` (wire
  dispatch, reverse-connect coordination, chunked film storage), `commands.rs` (room dot commands),
  and `scoring.rs` (rankings and score persistence).

## The WebSocket proxy (`mandrake_server::proxy`, `mandrake_server::ws`)

Browsers can't open raw TCP, so `mandrake-ws-proxy` carries a game's TCP stream over a WebSocket:

```
mandrake-ws-proxy CONFIG.toml [--listen ADDR] [--rooms-control-url URL] [--public-host HOST] [--trusted-proxies LIST]
```

- **Plain HTTP and WebSocket only**; TLS ends in front of it (a reverse proxy or tunnel). One
  port serves the WebSocket, the web site and `GET /healthz` (JSON:
  `{"status":"ok","sessions":N,"max_sessions":M,"rooms":B}`, where `rooms` is `true` when
  multi-room routing is active and `false` otherwise). Methods other than GET and HEAD (plus POST on
  `/api/rooms/<room>` when multi-room routing is active) get a 405
  (and are logged with their path). A request head must arrive whole within
  `proxy::HANDSHAKE_TIMEOUT` (10 s).
- **Targets come from the config only**: the WebSocket path `path` (default `/myth2-ws`) goes to
  `target`; `<path>/<name>` or `?game=<name>` goes to `[targets].<name>`; anything else is a 404.
  The proxy is never an open relay. `max_sessions` sessions at once, then a 503.
- **On-demand multi-room routing (`rooms_control_url` / `--rooms-control-url` / `M2_ROOMS_CONTROL_URL`)**:
  when configured (strictly validated to a loopback HTTP address such as `http://127.0.0.1:3452`):
  - `GET`/`POST /api/rooms/<room>` validates `<room>` (`^[a-zA-Z0-9_-]{3,24}$`, normalized lowercase),
    queries the local `RoomManager` control API with the caller IP, and returns `{ room, port,
    created, players, max_players, ws_path, deep_link, invite_url, tcp_address }` (or `400`/`429`/`503`).
    `HEAD /api/rooms/<room>` is read-only (checks an existing room without spawning one or charging
    rate limits). Public `/api/rooms` listing returns `404` so active room codes are not enumerable.
  - `GET /join/<room>` resolves the room and renders a `noindex, nofollow` HTML invite landing page
    with **"Play in Browser (WebGPU)"** (`/?room=<room>`), **"Open in Mandrake Desktop"**
    (`mandrake://join/<host>/<room>`), and a copyable direct `<host>:<port>` TCP fallback for desktop
    and original 1.8.5 clients. `HEAD /join/<room>` performs a read-only check without spawning a room.
  - `/plugins/<checksum>` and `/api/plugins/<checksum>` route strictly through `RoomManager`'s
    active third-party plugin check when `[plugins] allow_downloads = true` (never falling through
    static `downloads_dir` scanning first).
  - WebSocket upgrades on `<path>?room=<room>`, `/myth2-ws?room=<room>`, or `/?room=<room>` (and
    bare `<path>` or `/`, which default to room `"lobby"` unless `?game=<name>` selects a named
    `[targets]` entry) resolve `<room>` via the local control API and connect the upstream TCP
    stream strictly to the room listener's loopback family (`127.0.0.1:<assigned_port>` or
    `[::1]:<assigned_port>`, never to any user-supplied or non-loopback host). Named target subpaths
    such as `<path>/tfl` still route straight to `[targets]`.
- **Trusted reverse-proxy headers (`trusted_proxies` / `--trusted-proxies` / `M2_TRUSTED_PROXIES`)**:
  defaults to `["loopback"]` and accepts `"loopback"`, IP addresses, or IPv4/IPv6 CIDR blocks (such
  as a Docker bridge subnet). Only connections whose socket peer matches `trusted_proxies` have
  `X-Forwarded-For` (taking the **rightmost** non-trusted client IP), `X-Forwarded-Host`, and
  `X-Forwarded-Proto` honored for rate limiting and public invite link generation.
- **Allowlist-only metaserver bridge (`[metaserver]`, `MetaserverProxyConfig`)**: when configured,
  WebSocket upgrades under `metaserver.path` (default `DEFAULT_METASERVER_PATH = "/metaserver-ws"`)
  bridge browser clients to allowlisted metaserver endpoints only:
  - `/metaserver-ws/login` → `metaserver.login` (`RouteMode::RawTcp`, idle timeout
    `RAW_TCP_IDLE_TIMEOUT = 600 s`),
  - `/metaserver-ws/room/<id>` → `metaserver.rooms.<id>` (`RouteMode::RawTcp`),
  - `/metaserver-ws/game?target=<id>` (and `/metaserver-ws/game/<id>`) → `metaserver.games.<id>`
    (`RouteMode::GameNoGreeting`: relays the metaserver game stream without a 2-byte UDP greeting
    while keeping ping answering).
  Any path or ID not present in the static allowlist returns 404.
- **Each session** is one TCP connection (`TCP_NODELAY`, connect timeout
  `proxy::CONNECT_TIMEOUT`, 10 s, write timeout `SESSION_WRITE_TIMEOUT`, 30 s) to its target. Bytes
  pass unchanged both ways: each TCP read is one binary message to the browser; each binary frame's
  payload goes into the TCP stream. Text frames are dropped.
- **The greeting is rewritten** (for `RouteMode::GameGreeting` LAN/dedicated targets): the
  browser's 2-byte greeting (port 0) is replaced by the port of a UDP socket the proxy binds for
  the session, because the host connects its UDP socket to the joiner's port (nothing is sent on
  it). `RouteMode::GameNoGreeting` and `RouteMode::RawTcp` pass bytes with no greeting rewrite.
- **The host's pings are answered by the proxy** once the page has sent one pong of its own (which
  gives its player id): each ping is answered at once with the same bytes the page would send, and
  the page's own pong for it is dropped, so the host still sees one pong per ping and a background
  tab doesn't show huge latency. From then on the browser's stream is cut at message boundaries;
  anything that isn't a Myth message stream stops the answering and passes as it is.
- **Buffers**: each way at most `proxy::BUFFER_CAP` (1 MiB); the TCP side is always read, so a slow
  browser never stalls the host; a browser that falls that far behind is closed.
- **Closing**: the upstream's EOF sends a close frame (1000) after what's buffered; the browser's
  close frame or EOF closes the upstream after what's buffered; a protocol error closes with 1002,
  a frame over `ws::MAX_PAYLOAD` (65536) with 1009.

Threads, not an event loop: per session a reader and a writer each way (`proxy::run_session`).

`mandrake_server::ws` is RFC 6455 with no extensions: `ws::accept_key` (SHA-1 and base64 of the key
and the GUID), `ws::encode`, and `ws::Decoder` (client frames must be masked, server frames must
not; fragmented messages are passed on frame by frame; a reserved bit is an error).

`mandrake-ws-tunnel LISTEN ws://HOST:PORT/PATH [--once]` is the same session the other way round
(`proxy::tunnel`, `proxy::connect_ws`): each TCP connection accepted on `LISTEN` is carried
through a WebSocket to the proxy, so a native client (`mandrake --net-join LISTEN`) plays as a
browser would. With `--once` it exits when the first connection ends.

### Proxy config (`ProxyConfig`)

| Key | Default | Meaning |
|-|-|-|
| `listen` | `0.0.0.0:8080` | the HTTP port (`--listen` overrides) |
| `path` | `/myth2-ws` | the WebSocket path (starts with `/`, no trailing `/`, or `/`) |
| `target` | `127.0.0.1:3453` | the default target: the local `mandrake-server` |
| `max_sessions` | 64 | |
| `[targets]` | none | `name = "host:port"`, reached at `<path>/<name>` or `?game=<name>` |
| `[metaserver]` | none | allowlist-only metaserver bridge (`MetaserverProxyConfig`): `path` (default `/metaserver-ws`), `login`, `[metaserver.rooms]`, `[metaserver.games]` |
| `max_connections` | `max(256, 4 * max_sessions)` | total concurrent HTTP/WS connections (`DEFAULT_MAX_CONNECTIONS`) |
| `web_root` | none | the web client's files |
| `game_dir` | none | its `tags/` served under `/game/tags/` |
| `plugins_dir` | none | served under `/game/plugins/` |
| `tfl_dir` | none | TFL game folder whose `tags/` (plus valid `tags/plugins/*.gor` and non-private `tags/Local/`) are served under `/game/tfl/` |
| `experimental_m3_maps` | `false` | enable experimental Myth III mapset discovery and plugin checksum serving |
| `serve_m3_maps` | `false` | when `experimental_m3_maps = true`, also list and serve `m3_maps_dir` `.tag`/balance files under `/game/m3_maps/` |
| `m3_maps_dir` | none | Myth III MP `.tag` mapsets and balance overlays folder for `/game/m3_maps/` and `/plugins/<checksum>` |
| `m3_assets_dir` | none | optional Myth III base assets folder used when resolving experimental Myth III mapset checksums |
| `myth3_data` | none | optional Myth III install folder used when resolving experimental Myth III mapset checksums |
| `downloads_dir` | none | our clients' plugin downloads, `/plugins/<checksum>` and `/api/plugins/<checksum>` |
| `offered_plugins` | all | only these file names of `downloads_dir` |
| `allow_downloads` | `false` (`[plugins]` in `proxy.toml`) | opt-in HTTP plugin serving (`[plugins] allow_downloads = true` or `SiteConfig::allow_downloads`) |
| `max_download_mb` | `512` (`[plugins]` in `proxy.toml`) | per-plugin HTTP cap (`1..=4096` MiB) |
| `max_downloads` | 4 (`proxy::DEFAULT_MAX_DOWNLOADS`) | plugin downloads at once, then a 503 |
| `max_file_transfers` | 16 (`proxy::DEFAULT_MAX_FILE_TRANSFERS`) | concurrent static/game file transfers |
| `rooms_control_url` | none | loopback HTTP URL of local `RoomManager` control API (`http://127.0.0.1:3452`); non-loopback URLs are rejected |
| `public_host` | none | optional `host[:port]` used when rendering `mandrake://join/...` and `https://.../join/...` links (`Host` header fallback otherwise) |
| `trusted_proxies` | `["loopback"]` | trusted reverse-proxy peers (`"loopback"`, IP, or CIDR; `--trusted-proxies` / `M2_TRUSTED_PROXIES` override) allowed to supply `X-Forwarded-For`, `X-Forwarded-Host`, and `X-Forwarded-Proto` |

## The web site (`mandrake_server::site`)

With `web_root`, `game_dir` or `plugins_dir` set, a GET or HEAD that isn't a WebSocket upgrade is
answered by the site (`site::answer_range`) on the same port:

| Path | Serves | `Cache-Control` |
|-|-|-|
| `/`, `/index.html` | `web_root/index.html` (with an ETag; a revisit is a 304) | `no-cache` |
| `/<file>`, `/pkg/<file>`, `/js/<file>` | `web_root`'s files (plus extensionless `/<name>` fallback to `web_root/<name>.html` when `<name>` has no `.` and no exact `web_root/<name>` file exists) | `no-cache` |
| `/game/list` | JSON list of every served game file: `path`, `size`, `version` (`site::game_list`) | `no-store` |
| `/game/tags/<name>` | `game_dir/tags/<name>` | `no-store` |
| `/game/plugins/<name>` | `plugins_dir/<name>` | `no-store` |
| `/game/tfl/list` | JSON list of served TFL files (`site::tfl_list`) | `no-store` |
| `/game/tfl/tags/<name>`, `/game/tfl/tags/plugins/<name>`, `/game/tfl/tags/Local/<group>/<name>` | `tfl_dir/tags/...` (valid `.gor` plugins; excludes private `RECO` group) | `no-store` |
| `/game/m3_maps/<name>` | `m3_maps_dir/<name>` (`.tag` and balance overlays when `experimental_m3_maps` and `serve_m3_maps` are enabled) | `no-store` |
| `/plugins/<checksum>` & `/api/plugins/<checksum>` | the active custom plugin matching that 8-hex header checksum (with `X-Plugin-Sha256` and `X-Plugin-Name`) | `no-store` |

The web client downloads the game data through `/game/` once and keeps it in the browser's
storage ([web.md](web.md)). A file's version and ETag are its modification time and size. A file
with a newer pre-compressed copy beside it (`<name>.br`, `<name>.gz`) is sent as that copy with
its `Content-Encoding` to a browser that accepts it (brotli first). `/plugins/<checksum>` and
`/api/plugins/<checksum>` (including multi-room forwarding via `RoomManager`'s loopback
`/internal/plugins/<checksum>` route) serve only verified non-stock third-party Myth II plugins
active in the room (`site::plugin_checksum`, `site::offered_plugin`,
`RoomManager::active_third_party_plugin`), emit `X-Plugin-Sha256` and `X-Plugin-Name`, enforce
`max_download_mb`, and accept `Range: bytes=from-[to]` (206, or 416 past the end) so a cut
download resumes. Stock foundations (`small/medium/large install`, international files) and patch
archives are always excluded. Names are one path segment each, percent-decoded, with no `..`, no
hidden files and no folders: nothing outside the configured folders is reachable. **Everything
under the served folders is public**; only ever serve data you are allowed to share (for example
the freely distributed Myth II demo).

## The container (`docker/`)

One image, `myth2-server`, runs `mandrake-server` and `mandrake-ws-proxy` together and carries the web client.
No game data and no plugins are ever in the image: they are mounted read-only at run time.

| File | What |
|-|-|
| `docker/Dockerfile` | two stages: build (Rust, the wasm target, `wasm-bindgen-cli`, `binaryen`, `brotli`) and run (Debian slim) |
| `docker/Dockerfile.dockerignore` | the build context: only the files the build copies |
| `docker/build.sh` | builds `myth2-server:latest` (or `$IMAGE`) from a small tar of the tracked files |
| `docker/compose.yaml` | the service, its ports, mounts and hardening |
| `docker/entrypoint.sh` | the supervisor (installed as `/usr/local/bin/myth2-entrypoint`) |
| `docker/server.toml` | the image's default server config (`/etc/myth2/server.toml`) |
| `docker/tfl-server.toml` | the image's default TFL server config (`/etc/myth2/tfl-server.toml`, port 3454) |
| `docker/proxy.toml` | the image's default proxy config: WebSocket, web client, plugin downloads |
| `docker/proxy-site.toml` | `proxy.toml` plus the mounted game data served under `/game/` |
| `docker/third-party-licenses.sh` | writes `THIRD-PARTY-LICENSES` for the image from `Cargo.lock` |

**Build stage**: `cargo build --release --locked -p mandrake-server --bin mandrake-server --bin mandrake-ws-proxy`;
then the web client: `cargo build --release --locked --target wasm32-unknown-unknown -p mandrake-web
--lib`, `wasm-bindgen --target web` (its version must equal the `wasm-bindgen` crate in
`Cargo.lock`, the `WASM_BINDGEN` build argument), `wasm-opt -O2`, and a gzip and a brotli copy of
the wasm and its glue; the page and loader script go in as `index.html` and `client.js`, the
crate's `js/` files under `js/`. Build arguments `REVISION` and `REVISION_DATE` give the landing
page its version (the context has no git).

**Run stage**: user and group 1000 (`myth2`); binaries in `/usr/local/bin`; the web client in
`/usr/share/myth2/web`; default configs in `/etc/myth2`; licences in
`/usr/share/doc/myth2-server`. Exposes `3453/tcp`, `3454/tcp`, `3460-3467/tcp`, and `8080/tcp`.

**Entrypoint** (`entrypoint.sh`): uses `/config/server.toml` and `/config/proxy.toml` if present,
else the defaults in `/etc/myth2`; with `M2_SITE_DATA=1` and no `/config/proxy.toml` it takes
`proxy-site.toml` (the site serves the data mounts) and enables `[plugins] allow_downloads = true`
(also enabled independently via `M2_ALLOW_PLUGIN_DOWNLOADS=1`). When `M2_PUBLIC_HOST` is a
non-loopback hostname, generated server configs rewrite `download_url` to
`https://<M2_PUBLIC_HOST>/plugins/`. When `/config/server.toml` is mounted, `M2_ROOMS_ENABLED=1`
fails fast with exit code 2 unless `[rooms] enabled = true` is present, and `[rooms] enabled = true`
in `/config/server.toml` automatically wires `M2_ROOMS_CONTROL_URL` for `mandrake-ws-proxy`. It also
exits with code 2 if `/data/myth2/tags` is missing or `/films` isn't writable. Extra server flags in
`M2_SERVER_ARGS` and `M2_TFL_SERVER_ARGS` are split into arrays without pathname globbing. It copies
each process's output to stdout and, when `/logs` is writable, to `/logs/server.log` and
`/logs/proxy.log` (plus `/logs/tfl-server.log`); when any supervised process exits it stops the rest
and exits with its code. SIGTERM/SIGINT stop all supervised processes.

**Compose** (`compose.yaml`; settings from the environment or `docker/.env`):

| Setting | Default | Meaning |
|-|-|-|
| `MYTH2_DATA` | `./data` | the Myth II folder, mounted at `/data/myth2:ro` (needs `tags/`) |
| `MYTH2_PLUGINS` | `./plugins` | mounted at `/data/plugins:ro` (may be empty) |
| `TFL_DATA` | `./tfl` | optional TFL 1.5 folder mounted at `/data/tfl:ro` (starts a TFL server on `M2_TFL_PORT` when `tags/` is present) |
| `M3_MAPS_DATA` | `./m3_maps` | optional Myth III MP `.tag` folder mounted at `/data/m3_maps:ro` |
| `M2_CONFIG` | `./config` | mounted at `/config:ro` (optional `server.toml`, `proxy.toml`, `tfl-server.toml`) |
| `M2_FILMS` | `./films` | mounted at `/films` (writable by `M2_UID`) |
| `M2_LOGS` | `./logs` | mounted at `/logs` |
| `M2_BIND`, `M2_PORT`, `M2_TFL_PORT` | `0.0.0.0`, `3453`, `3454` | the single-room Myth II and TFL game ports for native clients |
| `M2_WEB_BIND`, `M2_WEB_PORT` | `127.0.0.1`, `8080` | the HTTP/WebSocket port, for a TLS front on the same machine |
| `M2_UID`, `M2_GID` | `1000` | the container's user |
| `M2_SITE_DATA` | `0` | `1`: serve the Myth II data and plugins mounts to browsers and enable `/plugins/<checksum>` |
| `M2_ALLOW_PLUGIN_DOWNLOADS` | `0` | `1`: enable `/plugins/<checksum>` for active lobby plugins without `M2_SITE_DATA=1` |
| `M2_SITE_TFL`, `M2_SITE_M3_MAPS` | `0`, `0` | `1`: serve `/data/tfl/tags` under `/game/tfl/` or `/data/m3_maps` under `/game/m3_maps/` |
| `M2_ROOMS_ENABLED` | `0` | `1`: enable `[rooms]` multi-room hosting + loopback proxy room routing |
| `M2_ROOMS_MAX`, `M2_ROOMS_PORT_START`..`END` | `8`, `3460`..`3467` | room cap and published TCP pool range (`3460-3467/tcp`) when `M2_ROOMS_ENABLED=1` (avoids TFL on `3454`) |
| `M2_PUBLIC_HOST` | empty | optional public hostname for invite links and `https://<host>/plugins/` `download_url` rewrite |
| `M2_TRUSTED_PROXIES` | empty (`loopback`) | comma-separated trusted reverse-proxy IPs/CIDRs (`loopback,172.16.0.0/12`, etc.) |
| `M2_SERVER_ARGS`, `M2_TFL_SERVER_ARGS` | empty | extra `mandrake-server` arguments (split without globbing), e.g. `--games 1 --lobby-timeout 600` |
| `RUST_LOG` | `info` | log filter |
| `M2_REVISION`, `M2_REVISION_DATE` | `unknown`, empty | the build arguments for the landing page's version |

The service runs with a read-only root, a tmpfs `/tmp` (where `work_dir` lives), all capabilities
dropped, `no-new-privileges`, and `restart: unless-stopped`.

### Build and run

```sh
# Build (from the repository root)
docker/build.sh                                   # small context; or:
docker compose -f docker/compose.yaml build

# Volumes, owned by uid 1000
cd docker && mkdir -p config films logs

# Run with your own Myth II 1.8.5 folder
MYTH2_DATA="/path/to/Myth II" MYTH2_PLUGINS="/path/to/Myth II/plugins" \
  docker compose -f docker/compose.yaml up -d

# Check
curl -s http://127.0.0.1:8080/healthz             # {"status":"ok",...}
docker compose -f docker/compose.yaml logs --tail 20
```

Native clients (ours and the original game) join on `3453/tcp` in single-room mode (or on the
assigned room port in `3460-3467/tcp` when `M2_ROOMS_ENABLED=1`, and `3454/tcp` when hosting TFL).
Browsers
need a secure context (https, or localhost on the same machine), so put a TLS front (a reverse
proxy or tunnel) before port 8080 that passes `/`, `/game/` and the WebSocket path
(`/myth2-ws`) through; the web client's Multiplayer then joins over `wss://<host>/myth2-ws`. With
`M2_SITE_DATA=1` everything under the two data mounts is public.

### Local run without Docker

```sh
cargo build --release -p mandrake-server -p mandrake-client
mkdir -p /tmp/m2s
cat > /tmp/m2s/server.toml <<'EOF'
data_dir = "/path/to/Myth II"
films_dir = "films"
[game]
map = "85gi"
time_limit_minutes = 2
EOF
target/release/mandrake-server /tmp/m2s/server.toml --games 1      # hosts on 0.0.0.0:3453
target/release/mandrake --net-join 127.0.0.1:3453            # our client joins and owns it
```

As the first of our clients the joiner owns the game; in its lobby it can press Start, and a
`--net-join` run from the command line sends the Start itself once its `--net-players` are in and
ready (see [client.md](client.md) for the exact flags).

For the browser path, also run `target/release/mandrake-ws-proxy proxy.toml` with `target` pointing at
the server, or `target/release/mandrake-ws-tunnel 127.0.0.1:4000 ws://127.0.0.1:8080/myth2-ws` and join
the tunnel with `mandrake --net-join 127.0.0.1:4000` to exercise the proxy without a browser.
At the end the server logs `game 1 ended at tick ..., 0 out of sync, film ...`; a non-zero count
or exit code means the server's sim disagreed with the host's SYNCs.

## Verifying changes

Self-contained tests (no game data, loopback sockets and temporary folders only; integration tests
in both `mandrake-bot` and `mandrake-server` are consolidated into single `tests/all/main.rs`
binaries):

```sh
cargo test -p mandrake-bot               # unit + tests/all/{bot_brain,bot_specials,bot_trading,bot_arena}
cargo test -p mandrake-server --lib      # config parsing and errors, autohost rule and countdown,
                                         # owner (first Hello owns, empty password, max players,
                                         # plugin check by checksum, Boot), lobby dot-commands,
                                         # stats sidecars, ws framing and handshake, site (served
                                         # paths, extensionless .html fallback, pre-compressed
                                         # copies, plugin ranges), proxy (head timeout, config-only
                                         # targets, greeting rewrite, ping answering, buffer cap)
cargo test -p mandrake-server --test all ws_join::
                                         # a mandrake_net Joiner through the proxy over a WebSocket
                                         # to a loopback host: join, Ready, start barrier, a command
                                         # stamped back, and the host's leaving closes it
cargo test -p mandrake-server --test all # lobby_bots, bot_matches (M2, tfl_bots, m3_bots),
                                         # bot_client, metaserver, metaserver_host, ws_metaserver,
                                         # coop_names, m3_in_m2
cargo clippy -p mandrake-bot -p mandrake-server --all-targets -- -D warnings
```

A whole game through the server needs a map, so it is checked by hand with your own game data:
the local run above, with one or more of our clients (and, if you have it, a copy of the original
game) joined; the game must end with `0 out of sync` and the server's film must replay to the same
end as each player's. For the container, `docker compose up` and the `healthz` and `/game/list`
checks above. Protocol changes are verified in `mandrake-net` ([networking.md](networking.md)).

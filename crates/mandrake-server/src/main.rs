use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use mandrake_net::game_kind::GameKind;
use mandrake_server::config::{Config, ResolvedConfig};
use mandrake_server::control::Control;
use mandrake_server::game::Server;
use mandrake_server::rooms::{RoomManager, ServerRoomBackend, run_control_server};
use tracing::{info, warn};

const USAGE: &str = "usage:\n  mandrake-server [CONFIG.toml] [--games N] [--lobby-timeout SECONDS] [--bot-params PATH] [--bot-policy PATH]\n  mandrake-server --film-stats FILM.m2rec --data-dir DIR [--plugins-dir DIR] [--out JSON]\n  mandrake-server --map-details OUT_DIR --data-dir DIR";

fn main() -> anyhow::Result<()> {
    let mut config: Option<PathBuf> = None;
    let mut games: Option<u32> = None;
    let mut lobby_timeout: Option<Duration> = None;
    let mut bot_params: Option<PathBuf> = None;
    let mut bot_policy: Option<PathBuf> = None;
    let mut film_stats: Option<PathBuf> = None;
    let mut map_details: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut plugins_dir: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--games" => {
                games = Some(
                    args.next()
                        .and_then(|v| v.parse().ok())
                        .ok_or_else(|| anyhow!("--games N\n{USAGE}"))?,
                )
            }
            "--lobby-timeout" => {
                let raw = args
                    .next()
                    .ok_or_else(|| anyhow!("--lobby-timeout SECONDS\n{USAGE}"))?;
                lobby_timeout = Some(parse_lobby_timeout(&raw)?);
            }
            "--bot-params" => {
                let raw = args
                    .next()
                    .ok_or_else(|| anyhow!("--bot-params PATH\n{USAGE}"))?;
                bot_params = Some(PathBuf::from(raw));
            }
            "--bot-policy" => {
                let raw = args
                    .next()
                    .ok_or_else(|| anyhow!("--bot-policy PATH\n{USAGE}"))?;
                bot_policy = Some(PathBuf::from(raw));
            }
            "--film-stats" => {
                let raw = args
                    .next()
                    .ok_or_else(|| anyhow!("--film-stats FILM.m2rec\n{USAGE}"))?;
                film_stats = Some(PathBuf::from(raw));
            }
            "--map-details" => {
                let raw = args
                    .next()
                    .ok_or_else(|| anyhow!("--map-details OUT_DIR\n{USAGE}"))?;
                map_details = Some(PathBuf::from(raw));
            }
            "--data-dir" => {
                let raw = args
                    .next()
                    .ok_or_else(|| anyhow!("--data-dir DIR\n{USAGE}"))?;
                data_dir = Some(PathBuf::from(raw));
            }
            "--plugins-dir" => {
                let raw = args
                    .next()
                    .ok_or_else(|| anyhow!("--plugins-dir DIR\n{USAGE}"))?;
                plugins_dir = Some(PathBuf::from(raw));
            }
            "--out" => {
                let raw = args.next().ok_or_else(|| anyhow!("--out JSON\n{USAGE}"))?;
                out_path = Some(PathBuf::from(raw));
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ if config.is_none() && !a.starts_with('-') => config = Some(PathBuf::from(a)),
            _ => bail!("{a}?\n{USAGE}"),
        }
    }

    if let Some(out) = map_details {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
            )
            .init();
        let data_dir =
            data_dir.ok_or_else(|| anyhow!("--map-details requires --data-dir DIR\n{USAGE}"))?;
        let n = mandrake_server::map_details::write_all(&data_dir, &out)?;
        eprintln!("map details: {n} maps in {}", out.display());
        return Ok(());
    }

    if let Some(film_path) = film_stats {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
            )
            .init();
        let data_dir =
            data_dir.ok_or_else(|| anyhow!("--film-stats requires --data-dir DIR\n{USAGE}"))?;
        let summary = mandrake_server::stats::replay_film_stats(
            &film_path,
            &data_dir,
            plugins_dir.as_deref(),
        )?;
        let mut json = serde_json::to_string_pretty(&summary)?;
        json.push('\n');
        if let Some(out) = out_path {
            mandrake_common::desktop::write_replacing(&out, json.as_bytes())
                .with_context(|| format!("writing {}", out.display()))?;
        } else {
            print!("{json}");
        }
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_writer(std::io::stdout)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let mut config = match config {
        Some(path) => Config::load(&path)?,
        None => match Config::resolve_default()? {
            ResolvedConfig::LoadedFile { config, path } => {
                info!("mandrake-server: loaded config {}", path.display());
                config
            }
            ResolvedConfig::AutoDiscovered(config) => {
                info!(
                    "mandrake-server: auto-discovered Myth II data at {}",
                    config.data_dir.display()
                );
                config
            }
        },
    };
    if let Some(path) = bot_params {
        config.bot_params = Some(path);
    }
    if let Some(path) = bot_policy {
        config.bot_policy = Some(path);
    }
    let stop_at_tick = std::env::var("M2_TEST_STOP_AT_TICK")
        .ok()
        .and_then(|v| v.parse().ok());
    if let Some(tick) = stop_at_tick {
        warn!("mandrake-server: M2_TEST_STOP_AT_TICK: every game stops at tick {tick}");
    }
    if config.rooms.enabled {
        let rooms_cfg = config.rooms.clone();
        info!(
            "mandrake-server: multi-room mode enabled (max_rooms={}, ports={}..={}, control={}, films={})",
            rooms_cfg.max_rooms,
            rooms_cfg.port_start,
            rooms_cfg.port_end,
            rooms_cfg.control_bind,
            config.films_dir.display()
        );
        let backend = Arc::new(ServerRoomBackend::new(config, stop_at_tick)?);
        let plugins_cfg = backend.room_plugins_config();
        let manager = RoomManager::new_with_plugins(rooms_cfg.clone(), backend, plugins_cfg)?;
        let listener = TcpListener::bind(&rooms_cfg.control_bind)
            .with_context(|| format!("control_bind {}", rooms_cfg.control_bind))?;
        info!(
            "mandrake-server: rooms control listening on http://{}",
            listener.local_addr()?
        );
        return run_control_server(manager, listener);
    }
    let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, config.port));
    let mut server = Server::new(config)?;
    server.max_games = games;
    server.stop_at_tick = stop_at_tick;
    info!(
        "mandrake-server: game folder {}, films in {}",
        server.game_dir.display(),
        server.config.films_dir.display()
    );
    if server.config.kind == GameKind::Myth2 {
        info!(
            "mandrake-server: listening on port {} ({addr}) — in Myth II, open Multiplayer -> Join Game, join {:?}, and type .bot 3 in lobby chat",
            server.config.port, server.config.name
        );
    } else {
        info!(
            "mandrake-server: listening on port {} ({addr}) — open Multiplayer -> Join Game and join {:?}",
            server.config.port, server.config.name
        );
    }
    if let Some(bind) = server.config.control {
        let listener = TcpListener::bind(bind).with_context(|| format!("[control] bind {bind}"))?;
        info!("mandrake-server: control on {}", listener.local_addr()?);
        server.control = Some(Control::listen(listener, server.game_dir.clone())?);
    }
    if let Some(meta) = &server.config.metaserver {
        info!(
            "mandrake-server: metaserver {}:{} room {} (login: {})",
            meta.host,
            meta.port,
            meta.room_id,
            if meta.login.is_empty() {
                "<guest>"
            } else {
                &meta.login
            }
        );
    }
    let mut hosted = 0;
    let mut out_of_sync = 0;
    let mut stopped = 0;
    while games.is_none_or(|n| hosted < n) {
        let lobby = server.host_one(addr, lobby_timeout)?;
        for r in &lobby.games {
            hosted += 1;
            out_of_sync += r.out_of_sync;
            stopped += usize::from(r.stopped.is_some());
            info!(
                "mandrake-server: game {hosted} ended at tick {}{}{}, {} out of sync, film {:?}",
                r.end_tick,
                if r.owner_left {
                    " (the owner left)"
                } else {
                    ""
                },
                r.stopped
                    .as_ref()
                    .map_or(String::new(), |why| format!(" (stopped: {why})")),
                r.out_of_sync,
                r.film
            );
        }
        for why in &lobby.refused {
            stopped += 1;
            info!("mandrake-server: a start refused, the players kept in the lobby: {why}");
        }
        if lobby.timed_out || server.control.as_ref().is_some_and(|c| c.closed) {
            break;
        }
    }
    if out_of_sync > 0 {
        warn!("mandrake-server: {out_of_sync} out of sync in {hosted} games");
        bail!("{out_of_sync} out of sync");
    }
    if stopped > 0 {
        warn!("mandrake-server: {stopped} of {hosted} games stopped or were refused");
        bail!("{stopped} stopped");
    }
    Ok(())
}

fn parse_lobby_timeout(raw: &str) -> anyhow::Result<Duration> {
    let secs: f64 = raw
        .parse()
        .map_err(|_| anyhow!("--lobby-timeout SECONDS\n{USAGE}"))?;
    Duration::try_from_secs_f64(secs).map_err(|_| anyhow!("--lobby-timeout SECONDS\n{USAGE}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lobby_timeout_rejects_negative_nan_and_infinity() {
        assert_eq!(
            parse_lobby_timeout("1.5").unwrap(),
            Duration::from_millis(1500)
        );
        assert_eq!(parse_lobby_timeout("0").unwrap(), Duration::ZERO);
        for bad in ["-1", "nan", "NaN", "inf", "-inf", "1e400", "abc"] {
            assert!(parse_lobby_timeout(bad).is_err(), "{bad}");
        }
    }
}

//! Myth II 3D Client - the game as a library, run by the native binary (`main.rs`) and the
//! browser.
//!
//! Features:
//! - 3D terrain rendering with .256 landscape textures and the engine's animated media surface
//! - Full 3D polygonal model rendering (`mode`/`geom`) for buildings like the 00tm stone windmill
//! - Instanced sprite billboard pipeline (`coll`/`.256`) for scenery and 8-direction animated units
//! - Deterministic 30 Hz simulation loop (`mandrake-sim`) with A* pathfinding and projectile physics
//! - Interactive click-to-select units (sprite-quad ray picking, authentic selection frame and
//!   vitality bar from the `stin` interface color table) and ground-click move orders
//! - Headless frame rendering with `--ticks` support and `.m2rec` replay playback
//!
//! [`run`] only chooses the run: [`startup`] loads the game, then [`headless_run`] or [`app`] runs it.

// On wasm32 std's stdout and stderr go nowhere: the page's console takes these lines instead.
// Defined before the modules, so they shadow std's macros in all of them.
#[cfg(target_arch = "wasm32")]
macro_rules! eprintln {
    ($($t:tt)*) => { $crate::web::console(&format!($($t)*)) };
}
#[cfg(target_arch = "wasm32")]
macro_rules! println {
    ($($t:tt)*) => { $crate::web::console(&format!($($t)*)) };
}

mod app;
pub mod args;
mod asset_stream;
mod attack_click;
mod audio_out;
mod camera_control;
mod carnage_report;
mod clock;
mod command_bar;
mod conf;
mod config_store;
mod config_watch;
mod console;
mod controls;
pub mod crash_report;
pub mod dev_console;
mod effects;
mod fire_fx;
mod fog;
mod fog_config;
#[cfg(not(target_arch = "wasm32"))]
mod folder_picker;
mod game_files;
mod headless;
mod headless_render;
mod headless_run;
mod headless_video;
mod interface_config;
mod interface_setup;
mod invite;
mod landscape_edit;
mod lighting;
mod lightning_draw;
pub mod m3;
mod m3_audio;
pub mod m3_hud;
mod m3_in_m2_adapter;
pub mod m3_menu;
pub mod m3_menu_net;
mod map_load;
pub mod metaserver;
mod model_effects;
mod model_instances;
mod myth2_rig;
mod net_game;
mod net_menu_common;
mod overlays;
mod picking;
pub(crate) mod plugin_fetch;
#[cfg(not(target_arch = "wasm32"))]
mod port_forward;
mod region_view;
mod render_passes;
pub mod replay_hud;
mod scenery_billboards;
mod sprite_interp;
#[cfg(not(target_arch = "wasm32"))]
mod sprite_interp_gen;
mod sprite_manager;
mod start_camera;
mod startup;
pub mod tfl;
mod tfl_frame_parts;
mod tfl_game;
mod tfl_hud;
mod tfl_hud_scores;
mod tfl_hud_selection;
mod tfl_input;
mod tfl_landscape;
mod tfl_lightning;
mod tfl_live;
mod tfl_local_projectiles;
mod tfl_map;
mod tfl_menu;
mod tfl_minimap;
mod tfl_models;
mod tfl_net;
mod tfl_objects;
mod tfl_sound;
mod tfl_water;
mod unit_billboards;
mod water_bed;
mod water_config;
mod water_ripples_input;
mod world_assembly;
mod world_view;
use controls::user_dirs;
mod corpse;
mod film_report;
mod game_speed;
mod hud;
mod interface_state;
mod key_bindings;
mod local_input;
mod map_sound;
mod media;
mod mesh_effect_sprites;
mod mesh_ripple;
mod minimap;
mod move_marker;
mod object_bounds;
mod object_history;
mod object_sprites;
mod particles;
mod projectile_local;
mod projfx_log;
mod scenery;
mod scores;
mod screenshot;
mod selection_input;
mod selection_rules;
pub mod settings;
mod shadowgen;
mod team_colours;
mod ui_scale;
mod unit_anim;
mod unit_info;
mod video_capture;
mod win_hdr;
mod window_surface;

/// The browser entry point.
#[cfg(target_arch = "wasm32")]
pub mod web;

use crate::app::shell_game::run_rebuilds;
use crate::app::shell_menu::run_menu;
use crate::app::window::run_window;
use crate::args::Args;
use crate::headless_run::run_headless;
use crate::startup::start_game;
use tracing::info;

/// The logger's filter (`main.rs`): `RUST_LOG`'s directives, defaulting to `ERROR` so fatal stop
/// lines show even when `RUST_LOG` is unset.
pub fn log_filter() -> tracing_subscriber::EnvFilter {
    log_filter_from("RUST_LOG")
}

/// [`log_filter`] from the variable `var`.
pub(crate) fn log_filter_from(var: &str) -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::builder()
        .with_default_directive(tracing_subscriber::filter::LevelFilter::ERROR.into())
        .with_env_var(var)
        .from_env_lossy()
}

/// The command line (`words`, the program's name first) with the settings file's `[display]` keys
/// for the flags it doesn't give ([`conf::parse_args`]).
pub fn parse_command_line(words: Vec<std::ffi::OsString>) -> Result<Args, clap::Error> {
    conf::parse_args(words)
}

pub fn try_run_check_preset(raw_args: &[std::ffi::OsString]) -> Option<i32> {
    let has_flag = raw_args
        .iter()
        .skip(1)
        .take_while(|a| a.as_os_str() != "--")
        .any(|a| {
            let s = a.to_string_lossy();
            s == "--check-preset" || s.starts_with("--check-preset=")
        });
    if !has_flag {
        return None;
    }
    let args = parse_command_line(raw_args.to_vec()).unwrap_or_else(|e| e.exit());
    let paths = args.check_preset_paths();
    Some(conf::presets::run_check_preset_cli(&paths, args.strict))
}

/// Configures host ALSA plugin lookup before any threads are spawned.
///
/// # Safety
///
/// Must be called while the process is single-threaded because it may mutate process environment
/// variables on Linux.
pub unsafe fn init_audio_env() {
    // SAFETY: caller upholds the single-threaded precondition.
    unsafe { audio_out::point_alsa_at_host_plugins() };
}

/// Runs the client for parsed command-line arguments ([`parse_command_line`]): everything `main`
/// does after the logger.
pub fn run(#[allow(unused_mut)] mut args: Args) -> anyhow::Result<()> {
    let parsed_open_url_target = if let Some(raw_url) = args.open_url.as_deref() {
        if args.check_preset_requested()
            || args.write_default_conf.is_some()
            || args.import_m3_mp_assets.is_some()
            || args.export_menu_music.is_some()
            || args.tfl_sprite_cache_cli_requested()
            || args.allow_insecure_invite_http
        {
            anyhow::bail!("--open-url cannot be combined with file-output or insecure HTTP flags");
        }
        Some(
            mandrake_conf::InviteTarget::parse(raw_url.trim())
                .map_err(|e| anyhow::anyhow!("invalid --open-url target: {e}"))?,
        )
    } else {
        None
    };

    if args.check_preset_requested() {
        let paths = args.check_preset_paths();
        if paths.is_empty() {
            anyhow::bail!("--check-preset requires at least one preset file path");
        }
        let code = conf::presets::run_check_preset_cli(&paths, args.strict);
        if code != 0 {
            anyhow::bail!("preset validation failed");
        }
        return Ok(());
    }

    if let Some(path) = &args.write_default_conf {
        conf::write_defaults(path)
            .map_err(|e| anyhow::anyhow!("Failed to write settings file {:?}: {}", path, e))?;
        println!("Wrote the shipped settings to {}", path.display());
        return Ok(());
    }

    conf::migrate(args.conf.as_deref());
    conf::set_in_use(args.conf.clone());
    #[cfg(not(target_arch = "wasm32"))]
    let _port_forwards = port_forward::FinishOnExit;
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(source) = args.import_m3_mp_assets.as_deref() {
        return m3_in_m2_adapter::run_import_m3_mp_assets_cli(source, args.conf.as_deref());
    }
    if let Some(output) = args.export_menu_music.as_deref() {
        return video_capture::export_menu_music(&args, output);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if args.tfl_sprite_cache_cli_requested() {
        return sprite_interp_gen::run_tfl_sprite_cache_cli(&args);
    }
    crash_report::init_session_from_args(&args);
    let _running_sentinel = if !args.is_headless() {
        crash_report::RunningSentinel::acquire()
    } else {
        None
    };
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(raw_url) = args.open_url.clone() {
        if matches!(
            parsed_open_url_target,
            Some(mandrake_conf::InviteTarget::Room { .. })
        ) {
            args.game = Some(mandrake_tag::tfl::Game::Myth2);
        }
        let Some(resolved) =
            invite::handle_open_url_startup(&raw_url, args.allow_insecure_invite_http)?
        else {
            return Ok(());
        };
        if args.is_headless() {
            args.net_join = Some(resolved);
        } else {
            args.resolved_invite_address = Some(resolved);
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = parsed_open_url_target;
    #[cfg(not(target_arch = "wasm32"))]
    if !folder_picker::ensure_game_data(&mut args)? {
        return Ok(());
    }
    if let Some(values) = &args.view_camera {
        screenshot::set_view_camera(values)?;
    }
    match tfl_game::chosen_game(&args) {
        (mandrake_tag::tfl::Game::Tfl, Some(dir)) => {
            if args.net_host.is_some() || args.net_join.is_some() {
                return tfl_net::run(&args, &dir);
            }
            return tfl::run_tfl(&args, &dir);
        }
        (mandrake_tag::tfl::Game::Myth3, Some(dir)) => {
            if args.net_host.is_some() || args.net_join.is_some() {
                return m3::net::run(&args, &dir);
            }
            return m3::run_m3(&args, &dir);
        }
        _ => {}
    }
    if let Some(path) = args
        .film_report
        .as_ref()
        .filter(|_| args.rebuild_first.is_empty())
    {
        film_report::start(path)?;
    }

    info!("Initializing Myth II 3D Client...");
    info!("Tag archive path: {:?}", args.archive);

    if !args.rebuild_first.is_empty() {
        return run_rebuilds(args);
    }
    if args::wants_menu(&args) {
        let result = run_menu(args);
        interface_config::save_at_exit(false);
        return result;
    }

    if args.net_host.is_some() || args.net_join.is_some() {
        let host = args.net_host.is_some();
        if args.headless {
            return if host {
                net_game::run_headless_host(args)
            } else {
                net_game::run_headless_join(args)
            };
        }
        // Run pregame before creating a window: connecting can block for up to 30 s, and a host
        // waits for its players to join and ready up.
        let net = if host {
            net_game::host_and_wait(&args)?
        } else {
            net_game::join_and_wait(&args)?
        };
        let interface = interface_config::load(args.conf.as_deref(), false)
            .with_menu_art(args.menu_art.clone());
        let film = net.film_header();
        let start = startup::start_network_level(&args, interface, film, net.role)?;
        let result = app::window::run_network_window(args, start, net);
        interface_config::save_at_exit(false);
        return result;
    }

    let start = start_game(&args)?;
    if args.is_headless() {
        return run_headless(args, start);
    }
    let result = run_window(args, start);
    // The original engine writes its Preferences at exit.
    interface_config::save_at_exit(false);
    result
}

#[cfg(test)]
mod tests;

/// Shared test data helpers: `game_dir()`, `tfl_dir()` and `require_data()`, which panics on
/// missing data unless `M2_GATE_NO_FILMS=1`.
#[cfg(test)]
#[path = "../../mandrake-common/tests/support/require_data.rs"]
pub(crate) mod test_data;

#[cfg(test)]
mod sprite_texel_tests;

#[cfg(test)]
mod interface_blend_tests;

#[cfg(all(test, feature = "slow-tests"))]
mod sprite_filter_tests;

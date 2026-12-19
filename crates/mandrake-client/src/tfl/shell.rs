use crate::{tfl_frame_parts, tfl_live, tfl_menu};

use crate::app::cursor::{CursorBitmap, SoftwareCursor};
use crate::app::cutscene::{Cutscene, HdLookup};
#[cfg(not(target_arch = "wasm32"))]
use crate::app::game_scene::SceneFrame;
use crate::app::game_scene::SceneSetup;
use crate::app::menu_sound::{MenuSound, NO_MENU_MUSIC};
use crate::app::shell_game::{LoadFlow, LoadWork};
use crate::app::view_settings::ViewSettings;
use crate::args::Args;
use crate::audio_out::AudioLink;
use crate::controls::{Controls, HeldKeys};
use crate::tfl_game::TflReplay;
use crate::tfl_map::TflMap;
use crate::tfl_map::load_tfl_map_with_plugin;
use crate::ui_scale::{UiFilter, UiScale};
use mandrake_common::FourCC;
#[cfg(not(target_arch = "wasm32"))]
use mandrake_dialogs::canvas::CanvasFit;
use mandrake_render::InterfaceFrame;
use mandrake_session::UiEvent;
use mandrake_view::interface_bitmap::InterfaceArt;
use mandrake_view::interface_picture::InterfaceFilter;

use crate::clock::Instant;
#[cfg(not(target_arch = "wasm32"))]
use tfl_menu::dialogs::CANVAS;
use tfl_menu::dialogs::{MenuInput, TflDialogs, TflQuitDialog};
use tfl_menu::{ProgressFile, TflLaunch, TflMovie};
use tracing::info;
#[cfg(not(target_arch = "wasm32"))]
use winit::event::{ElementState, WindowEvent};
use winit::keyboard::ModifiersState;

use super::game_scene::*;
use super::input::*;

pub(crate) fn opens_menus(args: &Args) -> bool {
    let mut a = args.clone();
    a.frame_budget = None;
    crate::args::wants_menu(&a) || a.play.is_some()
}

pub(super) const NETWORK_GAME_MODE: i16 = 1;

fn resolve_cli_tfl_plugin(
    game_dir: &std::path::Path,
    args: &Args,
) -> Option<mandrake_tag::tfl::TflExternalPlugin> {
    let name = args.tfl_plugin.as_deref()?;
    let found = mandrake_tag::tfl::find_tfl_external_plugin_by_name(game_dir, name);
    if found.is_none() {
        tracing::warn!(
            plugin = name,
            dir = %game_dir.display(),
            "TFL: --tfl-plugin not found in tags/plugins; continuing with stock tags"
        );
    }
    found
}

pub(crate) fn run_tfl(args: &Args, game_dir: &std::path::Path) -> anyhow::Result<()> {
    if args.capture_spec().is_none() && args.screenshot.is_none() && opens_menus(args) {
        return run_window(args, None, None, None);
    }
    let plugin = resolve_cli_tfl_plugin(game_dir, args);
    let plugin_path = plugin.as_ref().map(|p| p.path.as_path());
    let map = load_tfl_map_with_plugin(
        game_dir,
        args.replay.as_deref(),
        args.mesh.as_deref(),
        plugin_path,
    )?;
    if let Some(spec) = args.capture_spec() {
        return super::headless::capture_tfl_video(&map, game_dir, args, &spec, plugin_path);
    }
    let Some(out) = args.screenshot.as_deref() else {
        let replay = TflReplay::new_as_with_plugin(game_dir, &map, 0, plugin_path);
        return run_tfl_window(args, map, replay);
    };
    super::headless::run_tfl_headless(args, game_dir, &map, out, plugin_path)
}

pub(crate) fn run_tfl_window(
    args: &Args,
    map: TflMap,
    replay: Option<TflReplay>,
) -> anyhow::Result<()> {
    run_window(args, Some(map), replay, None)
}

pub(crate) fn run_tfl_net_window(
    args: &Args,
    game_dir: &std::path::Path,
    net: crate::tfl_net::TflNetWindow,
) -> anyhow::Result<()> {
    let mut net = net;
    let (map, replay) = net.load(game_dir)?;
    run_window(args, Some(map), replay, Some(Box::new(net)))
}

pub(super) fn run_window(
    args: &Args,
    map: Option<TflMap>,
    replay: Option<TflReplay>,
    net: Option<Box<crate::tfl_net::TflNetWindow>>,
) -> anyhow::Result<()> {
    let (controls, _) = crate::controls::tfl::load(args.conf.as_deref());
    let host = crate::app::shell::ShellHost::new(args.clone());
    let interp = host.view().sprite_interpolation;
    crate::sprite_interp::install(interp);
    println!(
        "TFL: sprite in-betweens {} (F9 toggles; cache {})",
        if interp { "on" } else { "off" },
        crate::sprite_interp::cache_dir("tfl").map_or("none".into(), |d| d.display().to_string())
    );
    host.run_scene(controls.clone(), |args, setup| {
        let mut app = TflApp::new(args, setup, map, replay, controls)?;
        if let Some(net) = net {
            app.start_network_game(net);
        }
        Ok(Box::new(app))
    })
}

pub(super) fn tfl_cursor_from_archive(archive: &mandrake_tag::TagArchive) -> Option<CursorBitmap> {
    const CURSOR_SEQUENCE: i32 = 3;
    let collection = interface_collection(archive);
    let art = InterfaceArt::from_bytes(crate::tfl_map::tag_data(archive, b".256", collection)?)?;
    CursorBitmap::of_art(&art, CURSOR_SEQUENCE)
}

pub(super) fn interface_collection(archive: &mandrake_tag::TagArchive) -> FourCC {
    let stin = FourCC::new(*b"stin");
    crate::tfl_map::tag_data(archive, b"inte", stin)
        .and_then(|d| mandrake_tag::interface::InterfaceDefinition::from_bytes(&d).ok())
        .and_then(|d| d.collection)
        .unwrap_or(stin)
}

use crate::metaserver::{
    MetaserverDrainState, ShellMetaserverRequest, dispatch_common_metaserver_request,
    normalize_cli_host_override, note_metaserver_action_for_cli_override,
    report_metaserver_score_once, resolve_metaserver_settings_for_disk_save,
    update_metaserver_user_id,
};

fn apply_tfl_quit_actions<C>(
    ctx: &mut C,
    actions: impl IntoIterator<Item = mandrake_session::Action>,
    mut on_quit_to_menu: impl FnMut(&mut C),
    mut on_action: impl FnMut(&mut C, mandrake_session::Action),
) {
    for action in actions {
        if action == mandrake_session::Action::QuitToMenu {
            on_quit_to_menu(ctx);
        }
        on_action(ctx, action);
    }
}

pub(super) struct Menus {
    pub(super) session: mandrake_session::Session,
    pub(super) progress: Option<ProgressFile>,
    pub(super) dialogs: TflDialogs,
    pub(super) sound: MenuSound,
    pub(super) events: Vec<UiEvent>,
    pub(super) clock: Instant,
    pub(super) modifiers: ModifiersState,
    pub(super) g_held: bool,
    pub(super) gpu: Option<MenuGpu>,
    pub(super) audio: Option<AudioLink>,
    pub(super) cutscene_hd: bool,
    pub(super) movie: Option<MoviePlaying>,
    pub(super) on_black: bool,
    pub(super) pending: Option<TflLaunch>,
    pub(super) net: crate::tfl_net::menu::TflMenuNet,
    pub(super) metaserver: crate::metaserver::MetaserverConnection,
    pub(super) metaserver_waker_set: bool,
    pub(super) active_metaserver_game_id: u32,
    pub(super) metaserver_user_id: u32,
    pub(super) score_reported_for_match: bool,
    pub(super) metaserver_settings: mandrake_session::MetaserverSettings,
    pub(super) disk_metaserver_host_override: Option<String>,
    pub(super) cli_metaserver_host: Option<String>,
    pub(super) pending_metaserver_startup: Option<Option<mandrake_session::MetaserverAction>>,
    pub(super) game_dir: std::path::PathBuf,
}

pub(super) struct MoviePlaying {
    pub(super) movie: TflMovie,
    pub(super) film: Option<Cutscene>,
}

pub(super) type MenuGpu = mandrake_render::MenuCanvasGpu;

impl Menus {
    pub(super) fn new(
        game_dir: &std::path::Path,
        args: &Args,
        audio: Option<AudioLink>,
        tfl_tags: Option<std::sync::Arc<mandrake_tag::TagArchive>>,
    ) -> anyhow::Result<Self> {
        Self::new_with_net_profile(
            game_dir,
            args,
            audio,
            tfl_tags,
            crate::settings::user_net_profile_path(),
        )
    }

    pub(super) fn new_with_net_profile(
        game_dir: &std::path::Path,
        args: &Args,
        audio: Option<AudioLink>,
        tfl_tags: Option<std::sync::Arc<mandrake_tag::TagArchive>>,
        net_profile_path: Option<std::path::PathBuf>,
    ) -> anyhow::Result<Self> {
        let base_archive = match tfl_tags {
            Some(tags) => tags,
            None => std::sync::Arc::new(
                mandrake_tag::tag_files::open_tfl_tags(game_dir)
                    .map_err(|e| anyhow::anyhow!("TFL tags in {}: {e}", game_dir.display()))?,
            ),
        };
        let (mut session, progress) = tfl_menu::open_session_with_archive(
            game_dir,
            std::sync::Arc::clone(&base_archive),
            tfl_live::our_films_dir(),
            crate::user_dirs::config_file(tfl_menu::TFL_PROGRESS_FILE),
        );
        if let Some(plugin) = resolve_cli_tfl_plugin(game_dir, args) {
            if !session
                .tfl_external_plugins()
                .iter()
                .any(|p| p.checksum == plugin.checksum)
            {
                let mut plugins = session.tfl_external_plugins().to_vec();
                plugins.push(plugin.clone());
                session.set_tfl_external_plugins(plugins);
            }
            if session.select_tfl_plugin(plugin.checksum) {
                info!(
                    "TFL: activated external plugin '{}' ({:08x})",
                    plugin.name, plugin.checksum
                );
            } else {
                tracing::warn!(
                    plugin = %plugin.name,
                    checksum = format_args!("{:08x}", plugin.checksum),
                    "TFL: failed to activate --tfl-plugin; continuing with stock tags"
                );
            }
        }
        let archive = session
            .tfl()
            .map(|t| std::sync::Arc::clone(&t.archive))
            .unwrap_or_else(|| std::sync::Arc::clone(&base_archive));
        println!(
            "TFL menus: the main menu (the splash and the intro aren't shown: TFL 1.5 goes \
             straight to the main menu on this install)"
        );
        let audio = audio.filter(|_| !args.mute);
        let audio_for_movies = audio.clone();
        let interface = crate::interface_config::load(args.conf.as_deref(), false)
            .with_cutscene_hd(args.cutscene_hd.map(|hd| hd == crate::args::CutsceneHd::On));
        let cutscene_hd = interface.cutscene_hd;
        let flags = crate::app::sound::sound_preference_flags(&args.archive);
        session.tfl_set_menu_music(flags & NO_MENU_MUSIC == 0);
        if let Some((level, code)) = std::env::var("M2_TFL_EPILOGUE")
            .ok()
            .and_then(|v| v.split_once(':').map(|(l, c)| (l.to_owned(), c.to_owned())))
            && let (Ok(level), Ok(code)) = (<[u8; 4]>::try_from(level.as_bytes()), code.parse())
        {
            println!(
                "TFL menus: M2_TFL_EPILOGUE: {} ended with code {code}",
                FourCC(level)
            );
            let difficulty = session.tfl().map_or(2, |t| t.prefs.difficulty);
            session.tfl_level_over(FourCC(level), difficulty, code, None);
        }
        if let Some(level) = &args.play {
            session
                .tfl_walk_to_level(level, args.difficulty)
                .map_err(anyhow::Error::msg)?;
        }
        tfl_menu::list_saves(&mut session, tfl_live::save::saves_dir().as_deref());
        let pending = tfl_menu::take_launch(&mut session, progress.as_ref());
        let saved_metaserver = match net_profile_path.as_deref() {
            Some(p) if crate::settings::user_net_profile_path().as_deref() == Some(p) => {
                crate::settings::load_user_tfl_metaserver_settings()
            }
            Some(p) => crate::settings::load_tfl_metaserver_settings(p),
            None => Ok(mandrake_session::MetaserverSettings::default()),
        }
        .unwrap_or_else(|err| {
            tracing::warn!("settings: TFL metaserver settings were not loaded: {err}");
            mandrake_session::MetaserverSettings::default()
        });
        let disk_metaserver_host_override = saved_metaserver.host_override.clone();
        let cli_metaserver_host = normalize_cli_host_override(args.metaserver_host.as_deref());
        let ms_config = super::metaserver::discover_tfl_metaserver_config_in_dir(
            game_dir,
            &archive,
            saved_metaserver,
            args.metaserver_plugin.as_deref(),
            cli_metaserver_host.as_deref(),
        );
        let room_art = super::metaserver::read_tfl_metaserver_room_art(
            game_dir,
            ms_config.active_plugin.as_deref(),
        );
        session.enable_metaserver(ms_config);
        let metaserver_settings = session.metaserver_settings().cloned().unwrap_or_default();
        let net_settings = match net_profile_path.as_deref() {
            Some(p) if crate::settings::user_net_profile_path().as_deref() == Some(p) => {
                crate::settings::load_user_tfl_net_settings().ok()
            }
            Some(p) => crate::settings::load_tfl_net_settings(p).ok(),
            None => None,
        }
        .unwrap_or_else(crate::settings::net_defaults);
        let initial_game_name = crate::metaserver::default_metaserver_game_name(&net_settings);
        let mut dialogs = TflDialogs::with_shared_archive(std::sync::Arc::clone(&archive));
        dialogs.set_metaserver_room_art(room_art);
        dialogs.set_metaserver_settings(Some(metaserver_settings.clone()));
        dialogs.set_metaserver_host_port(net_settings.port);
        dialogs.set_metaserver_game_name(initial_game_name.clone());
        let wire_mode = if args.tfl_15_wire {
            mandrake_net::tfl::TflWireMode::Stock15
        } else {
            mandrake_net::tfl::TflWireMode::Mandrake
        };
        let mut net = crate::tfl_net::menu::TflMenuNet::new_with_options(
            std::sync::Arc::clone(&archive),
            true,
            net_profile_path.clone(),
            Some(game_dir.to_path_buf()),
            wire_mode,
            cli_metaserver_host.clone(),
        );
        net.set_host_defaults(net_settings.port, initial_game_name.clone());
        net.set_metaserver_startup_requested(args.metaserver_startup_requested());
        #[cfg(not(target_arch = "wasm32"))]
        net.set_upnp(args.upnp_enabled());
        if !std::sync::Arc::ptr_eq(&archive, &base_archive) {
            net.set_base_archive(base_archive);
        }
        let shared_m2 = if args.metaserver_startup_requested()
            && metaserver_settings.login.0.is_empty()
            && !args.metaserver_guest
        {
            let m2_dir =
                Some(mandrake_common::data_dirs::myth2_dir()).filter(|d| d.join("tags").is_dir());
            let persist =
                crate::conf::persist_imported_profile(args.conf.as_deref(), args.is_headless());
            let loaded = match net_profile_path.as_deref() {
                Some(p) if crate::settings::user_net_profile_path().as_deref() == Some(p) => {
                    crate::settings::load_user_metaserver_settings_with_persist(
                        m2_dir.as_deref(),
                        persist,
                    )
                    .ok()
                }
                Some(p) => crate::settings::load_metaserver_settings(p).ok(),
                None => None,
            };
            loaded.map(|ms| {
                let host =
                    crate::metaserver::resolve_shared_m2_metaserver_host(&ms, m2_dir.as_deref());
                (ms, host)
            })
        } else {
            None
        };
        let pending_metaserver_startup = Self::prepare_metaserver_startup(
            args,
            &mut session,
            &metaserver_settings,
            initial_game_name,
            net_settings.port,
            shared_m2.as_ref().map(|(ms, h)| (ms, h.as_str())),
        );
        Ok(Self {
            session,
            progress,
            dialogs,
            sound: MenuSound::tfl(
                audio,
                archive,
                crate::clock::SystemTime::now()
                    .duration_since(crate::clock::UNIX_EPOCH)
                    .map_or(0, |d| d.subsec_nanos()),
            ),
            events: Vec::new(),
            clock: Instant::now(),
            modifiers: ModifiersState::empty(),
            g_held: false,
            gpu: None,
            audio: audio_for_movies,
            cutscene_hd,
            movie: None,
            on_black: false,
            pending,
            net,
            metaserver: crate::metaserver::MetaserverConnection::new(),
            metaserver_waker_set: false,
            active_metaserver_game_id: 0,
            metaserver_user_id: 0,
            score_reported_for_match: false,
            metaserver_settings,
            disk_metaserver_host_override,
            cli_metaserver_host,
            pending_metaserver_startup,
            game_dir: game_dir.to_path_buf(),
        })
    }

    pub(super) fn prepare_metaserver_startup(
        args: &Args,
        session: &mut mandrake_session::Session,
        metaserver_settings: &mandrake_session::MetaserverSettings,
        default_game_name: mandrake_session::Text,
        default_port: u16,
        shared_m2_ms: Option<(&mandrake_session::MetaserverSettings, &str)>,
    ) -> Option<Option<mandrake_session::MetaserverAction>> {
        if !args.metaserver_startup_requested() {
            return None;
        }
        let target = crate::metaserver::build_metaserver_startup_target(
            args,
            default_game_name,
            default_port,
        );
        session.set_metaserver_startup_target(target);
        let active_host = session
            .metaserver_config()
            .map(|c| c.active_endpoint().0)
            .unwrap_or_default();
        Some(crate::metaserver::resolve_startup_connect_action(
            args,
            metaserver_settings,
            &active_host,
            shared_m2_ms,
        ))
    }

    pub(super) fn ensure_waker(&mut self, waker: mandrake_net::transport::Waker) {
        if !self.metaserver_waker_set {
            self.metaserver.set_waker(Some(waker.clone()));
            self.net.set_waker(Some(waker));
            self.metaserver_waker_set = true;
        }
    }

    pub(super) fn metaserver_step(
        &mut self,
        mut game: Option<&mut crate::tfl_net::TflNetWindow>,
    ) -> Option<TflLaunch> {
        let mut launch = None;
        let incoming = self.metaserver.poll();
        for event in incoming {
            update_metaserver_user_id(&mut self.metaserver_user_id, &event);
            self.session.metaserver_event(event);
            launch = self.pump(game.as_deref_mut()).or(launch);
        }
        let now_ms = self.now_ms();
        self.session
            .metaserver_action(mandrake_session::MetaserverAction::Tick { now_ms });
        launch = self.pump(game).or(launch);
        self.drain_metaserver_requests();
        launch
    }

    pub(super) fn drain_metaserver_requests(&mut self) {
        for _ in 0..8 {
            let requests = self.session.drain_metaserver_requests();
            if requests.is_empty() {
                break;
            }
            for req in requests {
                let special = dispatch_common_metaserver_request(
                    MetaserverDrainState {
                        conn: &mut self.metaserver,
                        active_game_id: &mut self.active_metaserver_game_id,
                        user_id: &mut self.metaserver_user_id,
                        score_reported_for_match: &mut self.score_reported_for_match,
                        recording_stream: None,
                        log_prefix: "TFL metaserver",
                    },
                    req,
                );
                match special {
                    None | Some(ShellMetaserverRequest::SwitchPlugin(_)) => {}
                    Some(ShellMetaserverRequest::SaveSettings(ms)) => {
                        self.metaserver_settings = ms.clone();
                        self.dialogs.set_metaserver_settings(Some(ms.clone()));
                        let to_save = resolve_metaserver_settings_for_disk_save(
                            ms,
                            &mut self.disk_metaserver_host_override,
                            &mut self.cli_metaserver_host,
                        );
                        if let Err(err) = crate::settings::save_user_tfl_metaserver_settings(
                            &to_save,
                            Some(&self.game_dir),
                        ) {
                            tracing::warn!(
                                "settings: TFL metaserver settings were not saved: {err}"
                            );
                        }
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    Some(ShellMetaserverRequest::ProxyConnect {
                        host,
                        port,
                        allow_private,
                    }) => {
                        if !host.is_empty() && port != 0 {
                            self.net.start_proxy_peer(host, port, allow_private);
                        }
                    }
                }
            }
        }
    }

    pub(super) fn report_metaserver_game_started(
        &mut self,
        sim: Option<&mandrake_tfl_sim::TflSim>,
        net: &crate::tfl_net::TflNetWindow,
    ) {
        self.score_reported_for_match = false;
        if self.session.active_game_is_metaserver()
            && net.play.endpoint.as_host().is_some()
            && let Some(sim) = sim
        {
            let teams = super::metaserver::tfl_game_player_teams_from_sim(
                self.active_metaserver_game_id,
                sim,
                Some(&net.play.new_game),
            );
            self.session.metaserver_event(
                mandrake_session::MetaserverSessionEvent::GamePlayerTeamsReady(teams),
            );
            self.drain_metaserver_requests();
        }
    }

    pub(super) fn report_metaserver_game_score(
        &mut self,
        sim: &mandrake_tfl_sim::TflSim,
        net: &crate::tfl_net::TflNetWindow,
    ) {
        let game_id = self.active_metaserver_game_id;
        let user_id = self.metaserver_user_id;
        if report_metaserver_score_once(
            &mut self.session,
            &mut self.score_reported_for_match,
            net.play.endpoint.as_host().is_some(),
            || {
                super::metaserver::tfl_game_score_from_sim(
                    game_id,
                    sim,
                    Some(&net.play.new_game),
                    user_id,
                )
            },
        ) {
            self.drain_metaserver_requests();
        }
    }

    pub(super) fn pump(
        &mut self,
        game: Option<&mut crate::tfl_net::TflNetWindow>,
    ) -> Option<TflLaunch> {
        #[cfg(target_arch = "wasm32")]
        self.net
            .set_bridge_base(self.metaserver.bridge_base().map(str::to_owned));
        crate::tfl_net::menu::pump(
            &mut self.session,
            self.progress.as_ref(),
            &mut self.net,
            game,
        )
    }

    pub(super) fn clear_held_input(&mut self) {
        self.modifiers = ModifiersState::empty();
        self.g_held = false;
    }

    pub(super) fn movie_frame(&mut self, movie: TflMovie) -> Option<TflLaunch> {
        self.events.clear();
        let playing = match &mut self.movie {
            Some(p) if p.movie == movie => p,
            _ => {
                self.sound.stop();
                let film = self
                    .session
                    .tfl()
                    .and_then(|t| t.movie_data(movie.id))
                    .and_then(|data| {
                        Cutscene::from_data(
                            &format!("moov {}", movie.id),
                            data,
                            self.audio.clone(),
                            HdLookup::tfl_movie(movie.id, self.cutscene_hd),
                        )
                    });
                println!(
                    "TFL menus: movie {}{}{}",
                    movie.id,
                    if movie.skippable {
                        ""
                    } else {
                        " (can't be skipped)"
                    },
                    if film.is_none() { ": won't play" } else { "" }
                );
                self.movie.insert(MoviePlaying { movie, film })
            }
        };
        if let Some(film) = &mut playing.film {
            film.update(crate::clock::Instant::now());
            if !film.is_over() {
                return None;
            }
        }
        self.movie = None;
        println!("TFL menus: movie {} over", movie.id);
        self.session
            .game_event(mandrake_session::GameEvent::CutsceneOver);
        let launch = tfl_menu::take_launch(&mut self.session, self.progress.as_ref());
        self.on_black = launch.is_some();
        launch
    }

    pub(super) fn now_ms(&self) -> u64 {
        self.clock.elapsed().as_millis() as u64
    }

    pub(super) fn fade_sound(&mut self) {
        let now_ms = self.now_ms();
        self.sound.cue(
            mandrake_session::SoundCue::FadeOut {
                ticks: mandrake_dialogs::screens::campaign_end::SOUND_FADE_TICKS,
            },
            now_ms,
        );
    }

    pub(super) fn frame(&mut self) -> Option<TflLaunch> {
        if let Some(launch) = self.pending.take() {
            return Some(launch);
        }
        if let mandrake_session::Screen::Cutscene(mandrake_session::Cutscene {
            movie: Some(movie),
            ..
        }) = self.session.screen()
        {
            return self.movie_frame(*movie);
        }
        self.net.step(&mut self.session);
        if let Some(connect_action) = self.pending_metaserver_startup.take() {
            self.session.act(mandrake_session::Action::Multiplayer);
            if let Some(action) = connect_action {
                self.session.metaserver_action(action);
            }
            self.drain_metaserver_requests();
        }
        if let Some(launch) = self.pump(None) {
            self.drain_metaserver_requests();
            return Some(launch);
        }
        if let Some(launch) = self.metaserver_step(None) {
            return Some(launch);
        }
        self.dialogs.set_metaserver_host_port(self.net.host_port());
        self.dialogs
            .set_metaserver_game_name(self.net.host_game_name().clone());
        let now_ms = self.now_ms();
        self.sound.update(now_ms);
        let input = MenuInput {
            events: &self.events,
            now_ms,
            shift: self.modifiers.shift_key(),
            ctrl: self.modifiers.control_key(),
            g_held: self.g_held,
            music_busy: self.sound.busy(),
        };
        let out = self.dialogs.frame(&self.session, &input);
        self.events.clear();
        for cue in out.sounds {
            self.sound.cue(cue, now_ms);
        }
        for url in out.clicked_urls {
            if let Err(err) = crate::metaserver::open_url(&url) {
                tracing::warn!("TFL metaserver: {err}");
            }
        }
        for action in out.metaserver_actions {
            note_metaserver_action_for_cli_override(&action, &mut self.cli_metaserver_host);
            self.session.metaserver_action(action);
            if let Some(launch) = self.pump(None) {
                self.drain_metaserver_requests();
                return Some(launch);
            }
        }
        self.drain_metaserver_requests();
        for action in out.actions {
            self.session.act(action);
            if let Some(launch) = self.pump(None) {
                self.drain_metaserver_requests();
                return Some(launch);
            }
        }
        self.drain_metaserver_requests();
        None
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn sprite_cache_overlay_needed(
    archive: &mandrake_tag::TagArchive,
    cache_dir: &std::path::Path,
    installed: bool,
    sprite_interpolation: bool,
) -> bool {
    installed
        && sprite_interpolation
        && crate::sprite_interp_gen::TflSpriteCacheGen::missing_count(archive, cache_dir) > 0
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) enum SpriteCachePhase {
    Prompt {
        archive: std::sync::Arc<mandrake_tag::TagArchive>,
        cache_dir: std::path::PathBuf,
        prompt: Option<mandrake_dialogs::tfl::TflSpriteCachePrompt>,
    },
    Generating {
        generator: Box<crate::sprite_interp_gen::TflSpriteCacheGen>,
        screen: Option<mandrake_dialogs::tfl::TflProgressScreen>,
        next_step_at: Instant,
    },
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct SpriteCacheOverlay {
    pub(super) phase: SpriteCachePhase,
    pub(super) gpu: Option<MenuGpu>,
    pub(super) pending_game: Option<(TflMap, Option<TflReplay>)>,
    pub(super) events: Vec<UiEvent>,
    pub(super) modifiers: ModifiersState,
    pub(super) is_integrated_or_cpu: bool,
}

pub(super) struct QuitDialogCache {
    dialog: Option<TflQuitDialog>,
    tags: Option<std::sync::Arc<mandrake_tag::TagArchive>>,
}

impl QuitDialogCache {
    fn new(tags: Option<std::sync::Arc<mandrake_tag::TagArchive>>) -> Self {
        Self { dialog: None, tags }
    }

    pub(super) fn sync_tags(&mut self, tags: std::sync::Arc<mandrake_tag::TagArchive>) {
        if self
            .tags
            .as_ref()
            .is_some_and(|existing| std::sync::Arc::ptr_eq(existing, &tags))
        {
            return;
        }
        self.dialog = None;
        self.tags = Some(tags);
    }
}

pub(crate) struct TflApp {
    pub(super) args: Args,
    pub(super) view: ViewSettings,
    pub(super) audio: Option<AudioLink>,
    pub(super) depth: Option<((u32, u32), wgpu::TextureView)>,
    pub(super) scene_scale: Option<mandrake_render::SceneScaleTarget>,
    pub(super) size: (u32, u32),
    pub(super) exit: bool,
    pub(super) load: LoadFlow<TflLaunch>,
    pub(super) fade: Option<mandrake_render::ScreenFade>,
    pub(super) cursor: Option<SoftwareCursor>,
    pub(super) system_arrow: bool,
    pub(super) window: Option<std::sync::Arc<winit::window::Window>>,
    pub(super) focused: bool,
    pub(super) mouse: Option<(i32, i32)>,
    pub(super) ui: Option<UiScale>,
    pub(super) game: Option<GameView>,
    pub(super) report_backdrop: Option<GameView>,
    pub(super) menus: Option<Menus>,
    pub(super) controls: Controls,
    pub(super) keys: HeldKeys,
    pub(super) caps_lock_key: crate::interface_state::CapsLockKey,
    pub(super) menu_filter: InterfaceFilter,
    pub(super) cutscene_filter: InterfaceFilter,
    pub(super) ui_filter: Option<UiFilter>,
    pub(super) wheel: crate::controls::WheelState,
    pub(super) wheel_notches: crate::app::input::WheelNotches,
    pub(super) last_tick: Instant,
    pub(super) started: Instant,
    pub(super) parts: Option<tfl_frame_parts::FrameParts>,
    pub(super) tfl_tags: Option<std::sync::Arc<mandrake_tag::TagArchive>>,
    pub(super) quit_cache: QuitDialogCache,
    pub(super) held_actions: Vec<u16>,
    pub(super) dev_console: crate::dev_console::DevConsole,
    pub(super) frame_timing: crate::dev_console::FrameTimingTracker,
    pub(super) fps_cap_override: Option<crate::app::fps_cap::FpsCap>,
    pub(super) ui_zoom_override: Option<u16>,
    pub(super) saved_sun: Option<crate::lighting::DirectionalSun>,
    pub(super) winit_modifiers: ModifiersState,
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) sprite_gen: Option<SpriteCacheOverlay>,
}

impl TflApp {
    pub(super) fn open_quit_dialog(
        cache: &mut QuitDialogCache,
        dir: Option<std::path::PathBuf>,
    ) -> Option<TflQuitDialog> {
        if let Some(quit) = cache.dialog.take() {
            return Some(quit);
        }
        if let Some(tags) = cache.tags.as_ref() {
            return TflQuitDialog::open_shared(std::sync::Arc::clone(tags));
        }
        let tags = dir
            .and_then(|d| mandrake_tag::tag_files::open_tfl_tags(&d).ok())
            .map(std::sync::Arc::new)?;
        let quit = TflQuitDialog::open_shared(std::sync::Arc::clone(&tags));
        cache.tags = Some(tags);
        quit
    }

    pub(super) fn close_quit_dialog(cache: &mut QuitDialogCache, quit: &mut Option<TflQuitDialog>) {
        if let Some(mut dialog) = quit.take() {
            dialog.frame_screen(&mandrake_session::Screen::Playing { overlay: None }, &[], 0);
            cache.dialog = Some(dialog);
        }
    }

    pub(super) fn caps_lock(&self) -> Option<mandrake_view::selection::state::CapsLock> {
        self.caps_lock_key
            .is_down()
            .then(|| crate::interface_state::caps_lock_mode(self.controls.options.caps_lock))
    }

    pub(super) fn new(
        args: &Args,
        setup: SceneSetup,
        map: impl Into<Option<TflMap>>,
        replay: Option<TflReplay>,
        controls: Controls,
    ) -> anyhow::Result<Self> {
        let map: Option<TflMap> = map.into();
        let game_dir = crate::tfl_game::chosen_game(args).1;
        let base_tfl_tags = game_dir
            .as_deref()
            .and_then(|dir| mandrake_tag::tag_files::open_tfl_tags(dir).ok())
            .map(std::sync::Arc::new);
        let direct_tfl_tags = if opens_menus(args) {
            base_tfl_tags.clone()
        } else {
            game_dir
                .as_deref()
                .and_then(|dir| {
                    let plugin = resolve_cli_tfl_plugin(dir, args);
                    mandrake_tag::tag_files::open_tfl_tags_with_plugin(
                        dir,
                        plugin.as_ref().map(|p| p.path.as_path()),
                    )
                    .ok()
                })
                .map(std::sync::Arc::new)
                .or_else(|| base_tfl_tags.clone())
        };
        #[cfg(not(target_arch = "wasm32"))]
        let sprite_gen_init = if !cfg!(test)
            && let (Some(archive), Some(cache_dir)) = (
                base_tfl_tags.clone(),
                crate::sprite_interp::cache_dir("tfl"),
            )
            && sprite_cache_overlay_needed(
                &archive,
                &cache_dir,
                crate::sprite_interp::installed(),
                setup.view.sprite_interpolation,
            ) {
            Some((archive, cache_dir))
        } else {
            None
        };
        #[cfg(not(target_arch = "wasm32"))]
        let defer_game = sprite_gen_init.is_some();
        #[cfg(target_arch = "wasm32")]
        let defer_game = false;
        let (menus, game, pending_game) = if opens_menus(args) {
            let dir = game_dir
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("TFL menus: no TFL data folder"))?;
            (
                Some(Menus::new(
                    dir,
                    args,
                    setup.audio.clone(),
                    base_tfl_tags.clone(),
                )?),
                None,
                None,
            )
        } else if defer_game {
            let map = map.ok_or_else(|| anyhow::anyhow!("TFL: no map loaded"))?;
            (None, None, Some((map, replay)))
        } else {
            let map = map.ok_or_else(|| anyhow::anyhow!("TFL: no map loaded"))?;
            (
                None,
                Some(GameView::new_with_tags(
                    args,
                    &setup.view,
                    map,
                    replay,
                    direct_tfl_tags.clone(),
                )),
                None,
            )
        };
        let tfl_tags = menus
            .as_ref()
            .and_then(|m| m.session.tfl())
            .map(|t| std::sync::Arc::clone(&t.archive))
            .or(direct_tfl_tags);
        #[cfg(not(target_arch = "wasm32"))]
        let sprite_gen = sprite_gen_init.map(|(archive, cache_dir)| SpriteCacheOverlay {
            phase: SpriteCachePhase::Prompt {
                archive,
                cache_dir,
                prompt: None,
            },
            gpu: None,
            pending_game,
            events: Vec::new(),
            modifiers: ModifiersState::empty(),
            is_integrated_or_cpu: false,
        });
        #[cfg(target_arch = "wasm32")]
        let _ = pending_game;
        let cursor = tfl_tags.as_deref().and_then(tfl_cursor_from_archive);
        if cursor.is_none() {
            info!("TFL: no cursor in the interface collection; the system's shows");
        }
        let system_arrow = shows_system_cursor(cursor.is_some());
        let mut app = Self {
            args: args.clone(),
            audio: setup.audio,
            system_arrow,
            window: None,
            focused: true,
            cursor: cursor.map(SoftwareCursor::new),
            mouse: None,
            ui: None,
            depth: None,
            scene_scale: None,
            size: (args.width, args.height),
            exit: false,
            load: LoadFlow::Idle,
            fade: None,
            game,
            report_backdrop: None,
            menus,
            controls,
            keys: HeldKeys::default(),
            caps_lock_key: Default::default(),
            menu_filter: setup.menu_filter,
            cutscene_filter: setup.cutscene_filter,
            ui_filter: setup.view.ui_filter,
            view: setup.view,
            wheel: Default::default(),
            wheel_notches: Default::default(),
            last_tick: Instant::now(),
            started: Instant::now(),
            parts: args
                .frame_budget
                .map(|s| tfl_frame_parts::FrameParts::new(s, args.frame_budget_wait)),
            quit_cache: QuitDialogCache::new(tfl_tags.clone()),
            tfl_tags,
            held_actions: Vec::new(),
            dev_console: crate::dev_console::DevConsole::new(),
            frame_timing: crate::dev_console::FrameTimingTracker::default(),
            fps_cap_override: None,
            ui_zoom_override: None,
            saved_sun: None,
            winit_modifiers: ModifiersState::empty(),
            #[cfg(not(target_arch = "wasm32"))]
            sprite_gen,
        };
        app.sync_dev_console_initial();
        if args.console_open {
            app.dev_console.open();
        }
        Ok(app)
    }

    pub(super) fn start_network_game(&mut self, net: Box<crate::tfl_net::TflNetWindow>) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(overlay) = self.sprite_gen.take()
            && let Some((map, replay)) = overlay.pending_game
        {
            self.game = Some(GameView::new_with_tags(
                &self.args,
                &self.view,
                map,
                replay,
                self.tfl_tags.clone(),
            ));
            self.sync_tfl_map_console_cvars();
        }
        let Some(view) = self.game.as_mut() else {
            tracing::error!("TFL network game: no map to play it on");
            return;
        };
        let p = &net.play.new_game.parameters;
        let level = (p.mesh, p.difficulty);
        println!(
            "TFL network game: {} (game type {}, difficulty {}), local player {} of {}",
            view.map.mesh_name,
            p.game_type,
            p.difficulty,
            net.play.new_game.local_player,
            net.play.new_game.players.len()
        );
        view.live = Some(Live::start(
            view,
            LiveGame::Net(net),
            &self.args,
            self.audio.clone(),
            level,
        ));
        view.film_end = None;
        self.keys = HeldKeys::default();
        self.last_tick = Instant::now();
    }

    pub(super) fn window_title(&self) -> String {
        let Some(game) = &self.game else {
            return "Myth: The Fallen Lords".to_string();
        };
        let mut t = format!("Myth: The Fallen Lords - {}", game.map.mesh_name);
        if let Some(live) = &game.live {
            t += &match live.game.stop() {
                None => format!(" - tick {}", live.game.tick()),
                Some(s) => format!(" - stopped at tick {}: {s}", live.game.tick()),
            };
            if live.game.is_net() {
                t += " (network game)";
            } else if game.quit.is_some() || game.paused {
                t += " (paused)";
            }
            return t;
        }
        if let Some(r) = &game.replay {
            t += &format!(" - {}", r.status());
            if r.stop().is_none() {
                if game.paused || game.quit.is_some() {
                    t += " (paused)";
                } else if game.speed.speed() != mandrake_sim::game_speed::NORMAL_SPEED {
                    t += &format!(" ({}/256 speed)", game.speed.speed());
                }
            }
        }
        t
    }

    pub(super) fn load_clock(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub(super) fn step_load(&mut self) {
        let now = self.load_clock();
        if matches!(self.load, LoadFlow::Idle) && self.game.is_none() {
            let launch = self.menus.as_mut().and_then(Menus::frame);
            match launch {
                Some(TflLaunch::Quit) => self.launch(TflLaunch::Quit),
                Some(launch)
                    if self
                        .menus
                        .as_mut()
                        .is_some_and(|m| std::mem::take(&mut m.on_black)) =>
                {
                    self.load = LoadFlow::Start(launch);
                }
                Some(launch) => {
                    if let Some(menus) = self.menus.as_mut() {
                        menus.fade_sound();
                    }
                    self.load = LoadFlow::begin(launch, now);
                }
                None => {}
            }
        } else if let Some(menus) = self.menus.as_mut() {
            menus.events.clear();
            let now_ms = menus.now_ms();
            menus.sound.update(now_ms);
            if self.game.is_none() {
                let _ = menus.metaserver_step(None);
            }
        }
        match self.load.step(now) {
            LoadWork::Start(launch) => {
                self.game = None;
                self.launch(launch);
            }
            LoadWork::Loaded => {
                self.last_tick = Instant::now();
                let net = self
                    .game
                    .as_ref()
                    .and_then(|g| g.live.as_ref())
                    .is_some_and(|l| l.game.is_net());
                if let Some(menus) = self.menus.as_mut()
                    && self.game.is_some()
                    && !net
                {
                    menus
                        .session
                        .game_event(mandrake_session::GameEvent::Loaded);
                }
            }
            LoadWork::AttachGpu => {
                if self.game.as_ref().is_some_and(|g| g.restoring.is_some()) {
                    self.load.restore();
                    self.restore_step();
                }
            }
            LoadWork::Restore => self.restore_step(),
            LoadWork::None | LoadWork::ForMap | LoadWork::PollLoad { .. } => {}
        }
    }

    pub(super) fn restore_step(&mut self) {
        let (Some(game), Some(menus)) = (self.game.as_mut(), self.menus.as_mut()) else {
            self.load.restored();
            return;
        };
        let Some(end) = game.restoring else {
            self.load.restored();
            return;
        };
        let replay = &mut game.replay;
        let step = game
            .live
            .as_mut()
            .and_then(|l| l.game.solo_mut())
            .map(|live| {
                live.restore_step(replay, end, RESTORE_FRAME_BUDGET)
                    .map(|over| (over, live.tick()))
            });
        match step {
            Some(Ok((over, tick))) => {
                menus
                    .session
                    .game_event(mandrake_session::GameEvent::Restoring { ticks: tick });
                if over {
                    println!("TFL game: restored to tick {tick}");
                    game.restoring = None;
                    game.motion_tick = None;
                    if let Some(mut old) = game.live.take() {
                        old.sound.stop();
                        let at = (old.level, old.difficulty);
                        let live = Live::start(game, old.game, &self.args, self.audio.clone(), at);
                        game.live = Some(live);
                    }
                    self.load.restored();
                }
                let now_ms = menus.now_ms();
                let input = MenuInput {
                    events: &[],
                    now_ms,
                    shift: false,
                    ctrl: false,
                    g_held: false,
                    music_busy: false,
                };
                let _ = menus.dialogs.frame(&menus.session, &input);
            }
            Some(Err(e)) => self.restore_failed(e),
            None => self.restore_failed("not a solo game".to_owned()),
        }
    }

    pub(super) fn snapshot_read(&mut self, gpu: &Gpu<'_>, _size: (u32, u32)) {
        let (Some(game), Some(menus)) = (self.game.as_mut(), self.menus.as_mut()) else {
            return;
        };
        let Some(copy) = game.snapshot_copy.take() else {
            return;
        };
        let snapshot = copy
            .and_then(|c| c.read(gpu.device).ok())
            .map(|(size, pixels)| {
                crate::app::save_game::snapshot_of_frame(
                    size,
                    &pixels.to_rgba8(),
                    (0, 0, size.0, size.1),
                )
            });
        if snapshot.is_none() {
            tracing::warn!("TFL game: the frame couldn't be read for the snapshot");
        }
        let lines = tfl_menu::snapshot_drawn(
            &mut menus.session,
            &mut game.snapshots,
            snapshot,
            tfl_live::save::saves_dir().as_deref(),
        );
        if let Some(hud) = game.hud.as_mut() {
            for line in &lines {
                hud.print(line.as_bytes());
            }
        }
    }

    pub(super) fn restore_failed(&mut self, error: String) {
        tracing::error!("TFL menus: the save didn't restore: {error}");
        self.load = LoadFlow::Idle;
        self.end_live_game();
        self.game = None;
        #[cfg(not(target_arch = "wasm32"))]
        let message = error.clone();
        crate::crash_report::record_sim_stop("tfl_restore_failed", &error, None);
        crate::crash_report::enter_menu("tfl");
        if let Some(menus) = self.menus.as_mut() {
            menus.clear_held_input();
            menus
                .session
                .game_event(mandrake_session::GameEvent::LoadFailed(error));
            menus.dialogs.reset();
        }
        #[cfg(not(target_arch = "wasm32"))]
        if crate::folder_picker::allows_native_dialogs(&self.args) {
            crate::folder_picker::show_error_dialog("Failed to load level", &message);
        }
    }

    pub(super) fn launch(&mut self, launch: TflLaunch) {
        if let TflLaunch::Net(mesh) = launch {
            self.launch_network_game(mesh);
            return;
        }
        let Some(menus) = self.menus.as_mut() else {
            return;
        };
        let Some(dir) = menus.session.tfl().map(|t| t.game_dir.clone()) else {
            return;
        };
        let active_plugin = menus
            .session
            .tfl()
            .and_then(|t| t.active_plugin.clone())
            .or_else(|| resolve_cli_tfl_plugin(&dir, &self.args));
        let plugin_path = active_plugin.as_ref().map(|p| p.path.as_path());
        let plugin_checksum = active_plugin.as_ref().map(|p| p.checksum);
        let active_tags = menus
            .session
            .tfl()
            .map(|t| std::sync::Arc::clone(&t.archive))
            .or_else(|| self.tfl_tags.clone());
        if let Some(tags) = active_tags.as_ref() {
            self.quit_cache.sync_tags(std::sync::Arc::clone(tags));
        }
        let loaded = match &launch {
            TflLaunch::Quit => {
                println!("TFL menus: Quit");
                self.exit = true;
                return;
            }
            TflLaunch::Net(_) => unreachable!("launched above"),
            TflLaunch::Level { .. } | TflLaunch::Restore(_) => {
                let started = match &launch {
                    TflLaunch::Level { level, difficulty } => {
                        println!("TFL menus: level {level} at difficulty {difficulty}");
                        load_tfl_map_with_plugin(
                            &dir,
                            None,
                            Some(level.as_str().trim_end()),
                            plugin_path,
                        )
                        .map(|mut map| {
                            let mut game = tfl_live::film::SoloGame::now(*level, *difficulty);
                            let script = tfl_live::LiveScript::from_env(*level);
                            if let Some(s) = &script {
                                game.seed = s.seed;
                                game.difficulty = s.difficulty;
                            }
                            let carry = tfl_menu::carry(&menus.session);
                            let (mut live, replay) = tfl_live::TflLive::start_with_plugin(
                                &dir,
                                &mut map,
                                game,
                                &carry,
                                plugin_path,
                                plugin_checksum,
                            );
                            if let Some(s) = script {
                                live.follow(s);
                            }
                            (map, live, replay, None)
                        })
                    }
                    TflLaunch::Restore(path) => {
                        println!("TFL menus: restoring {}", path.display());
                        tfl_live::save::read_save_bytes(path)
                            .ok()
                            .and_then(|b| tfl_live::save::TflSave::from_bytes(&b))
                            .and_then(|saved| saved.game().map(|g| (saved, g)))
                            .ok_or_else(|| anyhow::anyhow!("{} isn't a TFL save", path.display()))
                            .and_then(|(saved, game)| {
                                let mut map = load_tfl_map_with_plugin(
                                    &dir,
                                    None,
                                    Some(game.mesh.as_str().trim_end()),
                                    plugin_path,
                                )?;
                                let (live, replay, end) =
                                    tfl_live::TflLive::begin_restore_with_plugin(
                                        &dir,
                                        &mut map,
                                        &saved,
                                        plugin_path,
                                        plugin_checksum,
                                    )
                                    .map_err(anyhow::Error::msg)?;
                                Ok((map, live, replay, Some((saved.carry(), end))))
                            })
                    }
                    _ => unreachable!("matched above"),
                };
                match started {
                    Ok((map, mut live, replay, restored)) => {
                        let (level, difficulty) = (live.game.mesh, live.game.difficulty);
                        let restoring = restored.map(|(carry, end)| {
                            menus.session.tfl_restored(Box::new(carry));
                            end
                        });
                        live.record_to(tfl_live::our_films_dir());
                        menus.sound.stop();
                        let mut view = GameView::new_with_tags(
                            &self.args,
                            &self.view,
                            map,
                            replay,
                            active_tags.clone(),
                        );
                        view.live = Some(Live::start(
                            &view,
                            LiveGame::Solo(live),
                            &self.args,
                            self.audio.clone(),
                            (level, difficulty),
                        ));
                        view.replay_theater = None;
                        view.film_end = None;
                        view.restoring = restoring;
                        self.game = Some(view);
                        tfl_menu::list_saves(
                            &mut menus.session,
                            tfl_live::save::saves_dir().as_deref(),
                        );
                        self.sync_tfl_map_console_cvars();
                        self.keys = HeldKeys::default();
                        self.last_tick = Instant::now();
                        return;
                    }
                    Err(e) => Err(e),
                }
            }
            TflLaunch::Film(path) => {
                println!("TFL menus: replaying {}", path.display());
                load_tfl_map_with_plugin(&dir, Some(path), None, plugin_path).map(|m| {
                    let replay = TflReplay::new_as_with_plugin(&dir, &m, 0, plugin_path);
                    (m, replay)
                })
            }
        };
        match loaded {
            Ok((map, replay)) => {
                menus.sound.stop();
                self.game = Some(GameView::new_with_tags(
                    &self.args,
                    &self.view,
                    map,
                    replay,
                    active_tags,
                ));
                self.sync_tfl_map_console_cvars();
                self.keys = HeldKeys::default();
                self.last_tick = Instant::now();
            }
            Err(e) => {
                let message = format!("{e:#}");
                tracing::error!("TFL menus: {message}");
                crate::crash_report::record_sim_stop("tfl_load_failed", &message, None);
                menus
                    .session
                    .game_event(mandrake_session::GameEvent::LoadFailed(message.clone()));
                menus.dialogs.reset();
                #[cfg(not(target_arch = "wasm32"))]
                if crate::folder_picker::allows_native_dialogs(&self.args) {
                    crate::folder_picker::show_error_dialog("Failed to load level", &message);
                }
            }
        }
    }

    pub(super) fn launch_network_game(&mut self, mesh: FourCC) {
        let Some(menus) = self.menus.as_mut() else {
            return;
        };
        let Some(dir) = menus.session.tfl().map(|t| t.game_dir.clone()) else {
            return;
        };
        println!("TFL menus: the network game's map {mesh}");
        match menus.net.take_game(&self.args, &dir) {
            Ok((net, map, replay)) => {
                menus.sound.stop();
                menus
                    .session
                    .game_event(mandrake_session::GameEvent::Loaded);
                menus.drain_metaserver_requests();
                menus
                    .report_metaserver_game_started(replay.as_ref().and_then(TflReplay::sim), &net);
                let active_tags = menus
                    .session
                    .tfl()
                    .map(|t| std::sync::Arc::clone(&t.archive))
                    .or_else(|| self.tfl_tags.clone());
                if let Some(tags) = active_tags.as_ref() {
                    self.quit_cache.sync_tags(std::sync::Arc::clone(tags));
                }
                self.game = Some(GameView::new_with_tags(
                    &self.args,
                    &self.view,
                    map,
                    replay,
                    active_tags,
                ));
                self.sync_tfl_map_console_cvars();
                self.start_network_game(net);
            }
            Err(e) => {
                let message = format!("{e:#}");
                tracing::error!("TFL menus: the network game's map: {message}");
                crate::crash_report::record_sim_stop("tfl_net_load_failed", &message, None);
                menus
                    .session
                    .game_event(mandrake_session::GameEvent::LoadFailed(message.clone()));
                let _ = menus.pump(None);
                menus.dialogs.reset();
                #[cfg(not(target_arch = "wasm32"))]
                if crate::folder_picker::allows_native_dialogs(&self.args) {
                    crate::folder_picker::show_error_dialog("Failed to load level", &message);
                }
            }
        }
    }

    pub(super) fn net_game_to_menus(&mut self, report: Option<mandrake_session::PostgameReport>) {
        let Some(menus) = self.menus.as_mut() else {
            return;
        };
        let Some(mut live) = self.game.as_mut().and_then(|g| g.live.take()) else {
            return;
        };
        live.sound.stop();
        let LiveGame::Net(net) = live.game else {
            return;
        };
        let game = self.game.take();
        if let Some(sim) = game
            .as_ref()
            .and_then(|g| g.replay.as_ref())
            .and_then(TflReplay::sim)
        {
            menus.report_metaserver_game_score(sim, &net);
        }
        menus.clear_held_input();
        menus.dialogs.reset();
        menus.net.hold(net);
        if let Some(report) = report {
            let next = game.as_ref().and_then(|g| {
                let header = g
                    .map
                    .tag(b"mesh", g.map.mesh.mesh_id)
                    .and_then(|d| tfl_menu::TflLevelHeader::from_mesh(&d))?;
                match report.end_code {
                    1 => header.next,
                    2 => header.alternative,
                    _ => None,
                }
            });
            if let Some(next) =
                next.filter(|&n| Some(n) != game.as_ref().map(|g| g.map.mesh.mesh_id))
            {
                println!("TFL network game: the next map is {next}");
                menus.session.game_event(mandrake_session::GameEvent::Net(
                    mandrake_session::net::NetEvent::NextMap(next),
                ));
            }
            menus
                .session
                .game_event(mandrake_session::GameEvent::MapOver {
                    report,
                    veterans: Vec::new(),
                });
        } else {
            println!("TFL network game: back to the menus");
        }
        let _ = menus.pump(None);
        menus.drain_metaserver_requests();
    }

    pub(super) fn finish_game(&mut self) {
        let net = self
            .game
            .as_mut()
            .and_then(|g| g.live.as_mut())
            .and_then(|l| l.game.net_mut());
        let menus_net = self.menus.is_some();
        if let Some(net) = net {
            if net.reported && !menus_net {
                if net.may_leave() {
                    self.end_live_game();
                    self.exit = true;
                }
                return;
            }
            net.reported = true;
        }
        let is_net = self
            .game
            .as_ref()
            .and_then(|g| g.live.as_ref())
            .is_some_and(|l| l.game.is_net());
        let carry = self
            .game
            .as_mut()
            .filter(|g| g.live.is_some())
            .and_then(|g| g.replay.as_mut())
            .and_then(TflReplay::sim_mut)
            .map(|sim| {
                let stats = sim.epilogue().ok().flatten();
                (stats, tfl_live::TflCarry::at_map_end(sim))
            });
        let Some(game) = self.game.as_ref() else {
            return;
        };
        let tick = game.replay.as_ref().map_or(0, TflReplay::tick);
        let reason = game
            .replay
            .as_ref()
            .and_then(TflReplay::sim)
            .map_or(0, |s| s.map_actions.game.end_reason);
        let alternative = game
            .map
            .tag(b"mesh", game.map.mesh.mesh_id)
            .and_then(|d| tfl_menu::TflLevelHeader::from_mesh(&d))
            .is_some_and(|h| h.alternative.is_some());
        let word = match reason {
            0 => "no end",
            _ => crate::carnage_report::result_word(reason, alternative),
        };
        println!(
            "TFL game over at tick {tick}: {word} (end code {reason}) on {}",
            game.map.mesh_name
        );
        let live = game.live.as_ref().map(|l| (l.level, l.difficulty));
        let level = live.map_or(game.map.mesh.mesh_id, |l| l.0);
        let difficulty = live.map_or(0, |l| l.1);
        let sim = game.replay.as_ref().and_then(TflReplay::sim);
        let pages = sim
            .filter(|s| is_net || s.game_options & mandrake_common::game_options::COOPERATIVE == 0)
            .and_then(|s| tfl_menu::carnage_pages(&game.map.archive, s));
        let make_report = |film: bool, report_pages| mandrake_session::PostgameReport {
            map: mandrake_session::Text(game.map.mesh_name.clone().into_bytes()),
            result_word: mandrake_session::Text(word.as_bytes().to_vec()),
            end_tick: tick as i32,
            end_code: reason,
            film,
            pages: report_pages,
            ..mandrake_session::PostgameReport::default()
        };
        let film_report =
            (live.is_none() && pages.is_some()).then(|| make_report(true, pages.clone()));
        let (stats, carry) = match carry {
            Some((stats, carry)) => (stats, Some(carry)),
            None => (
                game.replay
                    .as_ref()
                    .and_then(TflReplay::sim)
                    .and_then(|s| s.epilogue().ok().flatten()),
                None,
            ),
        };
        if let Some(stats) = &stats {
            let page = tfl_menu::epilogue_page(&game.map.archive, level, difficulty, stats);
            let mut out = std::io::stdout().lock();
            let _ = crate::carnage_report::write_epilogue(&mut out, &page);
        }
        if is_net {
            if menus_net {
                let mut report = make_report(false, pages);
                if let (Some(stats), Some(menus)) = (&stats, self.menus.as_ref())
                    && let Some(tfl) = menus.session.tfl()
                {
                    report.epilogue = Some(tfl_menu::epilogue_page(
                        &tfl.archive,
                        level,
                        difficulty,
                        stats,
                    ));
                }
                self.net_game_to_menus(Some(report));
            }
            return;
        }
        let now = self.load_clock();
        match (live, self.menus.is_some()) {
            (Some((level, difficulty)), true) => {
                self.end_live_game();
                self.game = None;
                let menus = self.menus.as_mut().expect("the menus");
                menus.clear_held_input();
                menus.dialogs.reset();
                match carry {
                    Some(Ok(carry)) => menus.session.tfl_map_over(Box::new(carry)),
                    Some(Err(stop)) => {
                        tracing::error!("TFL game: the veterans weren't kept: {stop}")
                    }
                    None => {}
                }
                let page = stats
                    .as_ref()
                    .zip(menus.session.tfl())
                    .map(|(s, tfl)| tfl_menu::epilogue_page(&tfl.archive, level, difficulty, s));
                menus
                    .session
                    .tfl_level_over(level, difficulty, reason, page);
                if let Some(launch) =
                    tfl_menu::take_launch(&mut menus.session, menus.progress.as_ref())
                {
                    self.load = LoadFlow::begin(launch, now);
                }
            }
            (None, true) => {
                let mut game = self.game.take();
                if let Some(sound) = game.as_mut().and_then(|g| g.film_sound.as_mut()) {
                    sound.stop();
                }
                if film_report.is_some() {
                    println!("TFL film: the carnage report (pocr)");
                    self.report_backdrop = game.map(|mut g| {
                        g.hover_frames = false;
                        g.quit = None;
                        g
                    });
                }
                let menus = self.menus.as_mut().expect("the menus");
                menus.clear_held_input();
                menus.session.tfl_film_over(film_report);
                menus.dialogs.reset();
            }
            (_, false) => {
                self.end_live_game();
                self.exit = true;
            }
        }
    }

    pub(super) fn leave_game(&mut self) {
        self.end_live_game();
        self.game = None;
        match self.menus.as_mut() {
            Some(menus) => {
                menus.clear_held_input();
                menus.session.tfl_back_to_menu();
                menus.dialogs.reset();
                crate::crash_report::enter_menu("tfl");
            }
            None => self.exit = true,
        }
    }

    pub(super) fn end_live_game(&mut self) {
        let Some(live) = self.game.as_mut().and_then(|g| g.live.as_mut()) else {
            return;
        };
        live.sound.stop();
        let LiveGame::Solo(solo) = &mut live.game else {
            if let Some(LiveGame::Net(net)) = self
                .game
                .as_mut()
                .and_then(|g| g.live.take())
                .map(|l| l.game)
            {
                net.leave();
            }
            return;
        };
        match solo.write_film() {
            Some(Ok(path)) => println!(
                "TFL game: ended at tick {}; recorded as {}",
                solo.tick(),
                path.display()
            ),
            Some(Err(e)) => tracing::error!("TFL game: the film wasn't saved: {e}"),
            None => tracing::error!("TFL game: no folder for the film"),
        }
    }

    pub(super) fn quit_frame(&mut self) {
        let now = self.started.elapsed().as_millis() as u64;
        let Some(menus) = self.menus.as_mut() else {
            self.net_quit_frame(now);
            return;
        };
        let Some(game) = self.game.as_mut() else {
            return;
        };
        if let Some(net) = game.live.as_mut().and_then(|l| l.game.net_mut()) {
            for event in net.play.take_session_events() {
                menus
                    .session
                    .game_event(mandrake_session::GameEvent::Net(event));
            }
            let may_open = game.quit.is_none()
                && matches!(
                    menus.session.screen(),
                    mandrake_session::Screen::Playing { overlay: None }
                );
            for event in net.trading_events(game.replay.as_ref(), may_open) {
                menus
                    .session
                    .game_event(mandrake_session::GameEvent::Net(event));
            }
        }
        let trading = matches!(
            menus.session.screen(),
            mandrake_session::Screen::Playing {
                overlay: Some(mandrake_session::Overlay::UnitTrading(_))
            }
        );
        if trading && game.quit.is_none() {
            let dir = menus.session.tfl().map(|t| t.game_dir.clone());
            game.quit = Self::open_quit_dialog(&mut self.quit_cache, dir);
            println!("TFL network game: untr open");
        }
        let quit_actions = if let Some(quit) = game.quit.as_mut() {
            let events = std::mem::take(&mut game.quit_events);
            quit.frame(&menus.session, &events, now)
        } else {
            Vec::new()
        };
        if !quit_actions.is_empty() {
            let sim = game.replay.as_ref().and_then(TflReplay::sim);
            let net = game.live.as_ref().and_then(|l| l.game.net());
            apply_tfl_quit_actions(
                menus,
                quit_actions,
                |menus| {
                    if let (Some(sim), Some(net)) = (sim, net) {
                        menus.report_metaserver_game_score(sim, net);
                    }
                },
                |menus, action| menus.session.act(action),
            );
        }
        let launch = match game.live.as_ref().and_then(|l| l.game.solo()) {
            Some(live) => {
                let _ = menus.metaserver_step(None);
                tfl_menu::take_game_requests(
                    &mut menus.session,
                    menus.progress.as_ref(),
                    live,
                    tfl_live::save::saves_dir,
                    &mut game.snapshots,
                )
            }
            None => {
                let mut net = game.live.as_mut().and_then(|l| l.game.net_mut());
                let from_meta = menus.metaserver_step(net.as_deref_mut());
                let from_pump = menus.pump(net);
                menus.drain_metaserver_requests();
                from_meta.or(from_pump)
            }
        };
        let is_net = game.live.as_ref().is_some_and(|l| l.game.is_net());
        if is_net
            && launch.is_none()
            && matches!(menus.session.screen(), mandrake_session::Screen::Net(_))
        {
            self.net_game_to_menus(None);
            return;
        }
        let screen = menus.session.screen();
        let playing = matches!(screen, mandrake_session::Screen::Playing { .. });
        let loading = matches!(
            screen,
            mandrake_session::Screen::Loading(_) | mandrake_session::Screen::Restoring(_)
        );
        let open = matches!(
            screen,
            mandrake_session::Screen::Playing { overlay: Some(_) }
        );
        if launch.is_none() && (playing || loading) {
            if !open && game.quit.is_some() {
                println!("TFL game: resumed");
                Self::close_quit_dialog(&mut self.quit_cache, &mut game.quit);
                if let Some(live) = game.live.as_mut() {
                    live.mouse = Mouse {
                        cursor: live.mouse.cursor,
                        ..Mouse::default()
                    };
                }
            }
            return;
        }
        if self.load.drop_game(launch.is_some()) {
            println!("TFL game: Quit");
            self.leave_game();
        } else if let Some(launch) = launch {
            println!("TFL game: ended for {launch:?}");
            menus.dialogs.reset();
            Self::close_quit_dialog(&mut self.quit_cache, &mut game.quit);
            self.end_live_game();
            self.load = LoadFlow::begin(launch, self.load_clock());
        }
    }

    pub(super) fn net_quit_frame(&mut self, now: u64) {
        let Some(game) = self.game.as_mut() else {
            return;
        };
        if Self::net_trade_frame(game, &self.args, &mut self.quit_cache, now) {
            return;
        }
        let (Some(quit), Some(paused)) = (game.quit.as_mut(), game.net_pause.as_ref()) else {
            return;
        };
        let events = std::mem::take(&mut game.quit_events);
        let screen = mandrake_session::Screen::Playing {
            overlay: Some(mandrake_session::Overlay::Paused(paused)),
        };
        let actions = quit.frame_screen(&screen, &events, now);
        for action in actions {
            match action {
                mandrake_session::Action::Resume => {
                    println!("TFL network game: the quit dialog closed");
                    Self::close_quit_dialog(&mut self.quit_cache, &mut game.quit);
                    game.net_pause = None;
                    if let Some(live) = game.live.as_mut() {
                        live.mouse = Mouse {
                            cursor: live.mouse.cursor,
                            ..Mouse::default()
                        };
                    }
                    return;
                }
                mandrake_session::Action::QuitToMenu => {
                    println!("TFL network game: Quit");
                    self.leave_game();
                    return;
                }
                other => tracing::debug!(?other, "TFL network game: not in its quit dialog"),
            }
        }
    }

    pub(super) fn net_trade_frame(
        game: &mut GameView,
        args: &Args,
        quit_cache: &mut QuitDialogCache,
        now: u64,
    ) -> bool {
        use mandrake_session::net::NetEvent;
        let Some(net) = game.live.as_mut().and_then(|l| l.game.net_mut()) else {
            return false;
        };
        for event in net.trading_events(game.replay.as_ref(), game.quit.is_none()) {
            match event {
                NetEvent::UnitTrading(trade) => {
                    let dir = crate::tfl_game::chosen_game(args).1;
                    game.quit = Self::open_quit_dialog(quit_cache, dir);
                    if game.quit.is_some() {
                        game.net_trade = Some(*trade);
                        println!("TFL network game: untr open");
                    }
                }
                NetEvent::TradingOver => {
                    if let Some(trade) = game.net_trade.take() {
                        net.trade_units(&trade.counts);
                        Self::close_quit_dialog(quit_cache, &mut game.quit);
                        println!("TFL network game: untr closed at the planning time's end");
                    }
                }
                _ => {}
            }
        }
        let (Some(quit), Some(trade)) = (game.quit.as_mut(), game.net_trade.as_mut()) else {
            return false;
        };
        let events = std::mem::take(&mut game.quit_events);
        let actions = quit.frame_screen(
            &mandrake_session::Screen::Playing {
                overlay: Some(mandrake_session::Overlay::UnitTrading(trade)),
            },
            &events,
            now,
        );
        for action in actions {
            match action {
                mandrake_session::Action::SetTradeCounts(counts)
                    if counts.len() == trade.counts.len() =>
                {
                    trade.counts = counts;
                }
                mandrake_session::Action::Ok | mandrake_session::Action::Cancel => {
                    if action == mandrake_session::Action::Ok {
                        net.trade_units(&trade.counts);
                    }
                    println!("TFL network game: untr closed ({action:?})");
                    Self::close_quit_dialog(quit_cache, &mut game.quit);
                    game.net_trade = None;
                    return false;
                }
                other => tracing::debug!(?other, "TFL network game: not in untr"),
            }
        }
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn disable_tfl_sprite_interpolation(&mut self) {
        self.view.sprite_interpolation = false;
        crate::sprite_interp::install(false);
        if let Some(path) = crate::settings::user_settings_path()
            && let Err(e) = crate::settings::save_tfl_sprite_interpolation(&path, false)
        {
            tracing::warn!(
                "TFL: failed saving sprite_interpolation = false to {}: {e}",
                path.display()
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn finish_sprite_cache_overlay(&mut self) {
        let pending = self.sprite_gen.take().and_then(|o| o.pending_game);
        if let Some((map, replay)) = pending {
            self.game = Some(GameView::new_with_tags(
                &self.args,
                &self.view,
                map,
                replay,
                self.tfl_tags.clone(),
            ));
            self.sync_tfl_map_console_cvars();
        }
        self.last_tick = Instant::now();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn draw_overlay_cursor(&mut self, frame: &mut SceneFrame<'_>) {
        if let (Some(cursor), Some(at)) = (self.cursor.as_mut(), self.mouse) {
            let ui_filter = frame.ui.filter(self.ui_filter).into();
            cursor.draw(
                frame.device,
                frame.queue,
                frame.formats.interface,
                frame.encoder,
                frame.interface,
                &frame.ui,
                at,
                ui_filter,
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn sprite_cache_event(&mut self, event: &WindowEvent) {
        let Some(overlay) = self.sprite_gen.as_mut() else {
            return;
        };
        let fit = CanvasFit::new(self.size, CANVAS);
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y) = fit.to_canvas(position.x.floor() as i32, position.y.floor() as i32);
                overlay.events.push(UiEvent::PointerMoved { x, y });
            }
            WindowEvent::ModifiersChanged(m) => overlay.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                crate::app::shell_menu::key_events(
                    event.physical_key,
                    pressed,
                    event.repeat,
                    event.text.as_deref(),
                    overlay.modifiers,
                    &mut overlay.events,
                );
            }
            WindowEvent::Focused(false) => {
                overlay.modifiers = ModifiersState::empty();
            }
            other => overlay
                .events
                .extend(crate::app::shell_menu::ui_event(other)),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn step_sprite_cache_gen(&mut self, frame: &mut SceneFrame<'_>) -> bool {
        let now_ms = self.started.elapsed().as_millis() as u64;
        let menu_filter = self.menu_filter;
        let Some(overlay) = self.sprite_gen.as_mut() else {
            return false;
        };
        let events = std::mem::take(&mut overlay.events);

        enum Action {
            Continue,
            StartBuild,
            SkipOrCancel,
            Finish,
        }

        let action = match &mut overlay.phase {
            SpriteCachePhase::Prompt {
                archive, prompt, ..
            } => {
                if prompt.is_none() {
                    *prompt = mandrake_dialogs::tfl::TflSpriteCachePrompt::new(
                        std::sync::Arc::clone(archive),
                        overlay.is_integrated_or_cpu,
                    );
                }
                let Some(prompt_dialog) = prompt.as_mut() else {
                    self.finish_sprite_cache_overlay();
                    return false;
                };
                match prompt_dialog.handle_events(&events, now_ms) {
                    Some(mandrake_dialogs::tfl::SpriteCachePromptChoice::BuildCache) => {
                        Action::StartBuild
                    }
                    Some(mandrake_dialogs::tfl::SpriteCachePromptChoice::Skip) => {
                        Action::SkipOrCancel
                    }
                    None => {
                        let menu_gpu = overlay.gpu.get_or_insert_with(|| {
                            MenuGpu::new(&InterfaceFrame {
                                device: frame.device,
                                queue: frame.queue,
                                encoder: frame.encoder,
                                target: frame.interface,
                                format: frame.formats.interface,
                                size: frame.size,
                            })
                        });
                        menu_gpu.draw(
                            &mut InterfaceFrame {
                                device: frame.device,
                                queue: frame.queue,
                                encoder: frame.encoder,
                                target: frame.interface,
                                format: frame.formats.interface,
                                size: frame.size,
                            },
                            prompt_dialog.menu_canvas(),
                            menu_filter,
                        );
                        Action::Continue
                    }
                }
            }
            SpriteCachePhase::Generating {
                generator,
                screen,
                next_step_at,
            } => {
                if let Some(screen) = screen.as_mut()
                    && screen.handle_events(&events, now_ms)
                {
                    Action::SkipOrCancel
                } else {
                    let now = Instant::now();
                    let step = if now >= *next_step_at {
                        let step_start = Instant::now();
                        let res = generator.step(
                            frame.device,
                            frame.queue,
                            std::time::Duration::from_millis(25),
                        );
                        if matches!(res, crate::sprite_interp_gen::StepResult::Working) {
                            let cooldown = crate::sprite_interp_gen::adaptive_step_cooldown(
                                step_start.elapsed(),
                                overlay.is_integrated_or_cpu,
                            );
                            *next_step_at = Instant::now() + cooldown;
                        }
                        Some(res)
                    } else {
                        None
                    };
                    match step {
                        None | Some(crate::sprite_interp_gen::StepResult::Working) => {
                            let (status, frac) = generator.status();
                            if let Some(screen) = screen.as_mut() {
                                screen.update(&status, frac);
                                let menu_gpu = overlay.gpu.get_or_insert_with(|| {
                                    MenuGpu::new(&InterfaceFrame {
                                        device: frame.device,
                                        queue: frame.queue,
                                        encoder: frame.encoder,
                                        target: frame.interface,
                                        format: frame.formats.interface,
                                        size: frame.size,
                                    })
                                });
                                menu_gpu.draw(
                                    &mut InterfaceFrame {
                                        device: frame.device,
                                        queue: frame.queue,
                                        encoder: frame.encoder,
                                        target: frame.interface,
                                        format: frame.formats.interface,
                                        size: frame.size,
                                    },
                                    screen.menu_canvas(),
                                    menu_filter,
                                );
                            }
                            Action::Continue
                        }
                        Some(crate::sprite_interp_gen::StepResult::Done { generated, elapsed }) => {
                            println!(
                                "TFL: generated {generated} sprite interpolation cache files in {:.2}s",
                                elapsed.as_secs_f64()
                            );
                            Action::Finish
                        }
                        Some(crate::sprite_interp_gen::StepResult::Failed(err)) => {
                            tracing::warn!(
                                "TFL: sprite interpolation cache generation failed ({err}); continuing with drawn frames"
                            );
                            Action::Finish
                        }
                    }
                }
            }
        };

        match action {
            Action::Continue => {
                self.draw_overlay_cursor(frame);
                true
            }
            Action::StartBuild => {
                let Some(overlay) = self.sprite_gen.as_mut() else {
                    return false;
                };
                let (archive, cache_dir) = match &overlay.phase {
                    SpriteCachePhase::Prompt {
                        archive, cache_dir, ..
                    } => (std::sync::Arc::clone(archive), cache_dir.clone()),
                    SpriteCachePhase::Generating { .. } => return true,
                };
                let Some(generator) = crate::sprite_interp_gen::TflSpriteCacheGen::start(
                    std::sync::Arc::clone(&archive),
                    cache_dir,
                ) else {
                    self.finish_sprite_cache_overlay();
                    return false;
                };
                let mut screen = mandrake_dialogs::tfl::TflProgressScreen::new(archive);
                let (status, frac) = generator.status();
                if let Some(screen) = screen.as_mut() {
                    screen.update(&status, frac);
                    let menu_gpu = overlay.gpu.get_or_insert_with(|| {
                        MenuGpu::new(&InterfaceFrame {
                            device: frame.device,
                            queue: frame.queue,
                            encoder: frame.encoder,
                            target: frame.interface,
                            format: frame.formats.interface,
                            size: frame.size,
                        })
                    });
                    menu_gpu.draw(
                        &mut InterfaceFrame {
                            device: frame.device,
                            queue: frame.queue,
                            encoder: frame.encoder,
                            target: frame.interface,
                            format: frame.formats.interface,
                            size: frame.size,
                        },
                        screen.menu_canvas(),
                        menu_filter,
                    );
                }
                overlay.phase = SpriteCachePhase::Generating {
                    generator: Box::new(generator),
                    screen,
                    next_step_at: Instant::now(),
                };
                self.draw_overlay_cursor(frame);
                true
            }
            Action::SkipOrCancel => {
                self.disable_tfl_sprite_interpolation();
                self.finish_sprite_cache_overlay();
                false
            }
            Action::Finish => {
                self.finish_sprite_cache_overlay();
                false
            }
        }
    }
}

pub(super) fn draw_menus(
    gpu: &Gpu<'_>,
    menus: &mut Menus,
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    size: (u32, u32),
    cutscene_filter: InterfaceFilter,
) {
    drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("TFL Menus Clear"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    }));
    if let Some(playing) = menus.movie.as_mut() {
        if let Some(film) = playing.film.as_mut() {
            film.draw(
                gpu.device,
                gpu.queue,
                encoder,
                target,
                gpu.interface_format,
                size,
                cutscene_filter,
            );
        }
        return;
    }
    let menu_gpu = menus.gpu.get_or_insert_with(|| {
        MenuGpu::new(&InterfaceFrame {
            device: gpu.device,
            queue: gpu.queue,
            encoder,
            target,
            format: gpu.interface_format,
            size,
        })
    });
    menu_gpu.draw(
        &mut InterfaceFrame {
            device: gpu.device,
            queue: gpu.queue,
            encoder,
            target,
            format: gpu.interface_format,
            size,
        },
        menus.dialogs.menu_canvas(),
        gpu.menu_filter,
    );
}

pub(super) fn draw_quit(
    gpu: &Gpu<'_>,
    game: &mut GameView,
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    size: (u32, u32),
) {
    let Some(quit) = game.quit.as_ref() else {
        return;
    };
    let quit_gpu = game
        .quit_gpu
        .get_or_insert_with(|| LiveGpu::new(gpu.device, gpu.interface_format));
    quit_gpu.draw_quit(
        (gpu.device, gpu.queue),
        quit,
        encoder,
        (target, size),
        (gpu.menu_filter, gpu.ui),
    );
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn tfl_non_menu_startup_requires_map() {
        let args = Args::parse_from([
            "mandrake",
            "--game",
            "tfl",
            "--mesh",
            "01",
            "--tfl-data",
            "/nonexistent",
        ]);
        assert!(!opens_menus(&args));
        let setup = SceneSetup {
            audio: None,
            view: ViewSettings::of(&args),
            menu_filter: InterfaceFilter::Nearest,
            cutscene_filter: InterfaceFilter::Nearest,
        };
        let err = TflApp::new(&args, setup, None, None, Controls::default())
            .err()
            .expect("non-menu startup without map must error");
        assert!(err.to_string().contains("no map loaded"), "{err}");
    }

    fn tfl_hosted_playing_metaserver_session() -> mandrake_session::Session {
        use mandrake_net::metaserver::client::MetaserverEvent;
        use mandrake_net::metaserver::wire::{DEFAULT_LOGIN_PORT, RoomInfo};
        use mandrake_net::tfl::NO_PLUGIN;
        use mandrake_session::metaserver::{
            MetaserverAction, MetaserverConfig, MetaserverSettings,
        };
        use mandrake_session::net::{CODE_START, NetEvent, NetSettings, Networking};
        use mandrake_session::tfl::{TflGame, TflPrefs};
        use mandrake_session::{Action, GameEvent, Screen, Session, Text};
        use mandrake_tag::TagArchive;

        let archive = TagArchive::from_tfl_tags("synthetic", Vec::new());
        let game = TflGame::with(
            std::path::Path::new("/nonexistent"),
            archive,
            TflPrefs::default(),
            None,
        );
        let mut session = Session::new_tfl(game, None, [0x1122_3344, NO_PLUGIN]);
        let mut net_settings = NetSettings::default();
        net_settings.set_name(&Text(b"Alric".to_vec()));
        net_settings.set_team(&Text(b"Legion".to_vec()));
        session.game_event(GameEvent::Net(NetEvent::Available(Box::new(Networking {
            settings: net_settings,
            plugins: Vec::new(),
            foundation_checksum: 0,
            allow_downloads: false,
            server: None,
        }))));
        session.enable_metaserver(MetaserverConfig {
            settings: MetaserverSettings::default(),
            installed_plugins: Vec::new(),
            active_plugin: None,
            default_host: "meta.invalid".to_owned(),
            default_port: DEFAULT_LOGIN_PORT,
            room_names: std::collections::BTreeMap::new(),
        });
        session.act(Action::Multiplayer);
        session.metaserver_action(MetaserverAction::Connect {
            login: Text(b"Alric".to_vec()),
            password: Text(b"sword".to_vec()),
            guest: false,
            save_password: false,
            update_appearance: false,
        });
        let _ = session.drain_metaserver_requests();
        session.metaserver_wire_event(MetaserverEvent::LoggedIn {
            user_id: 101,
            order_id: 0,
        });
        session.metaserver_wire_event(MetaserverEvent::RoomList(vec![RoomInfo {
            room_id: 1,
            player_count: 1,
            host_ip: 0,
            port: 6322,
            game_count: 0,
            room_type: 1,
            room_flags: 0,
            unused: [0; 4],
        }]));
        let _ = session.drain_metaserver_requests();
        session.metaserver_wire_event(MetaserverEvent::RoomEntered {
            room_id: 1,
            user_id: 101,
            max_players_per_room: 64,
        });
        let _ = session.drain_metaserver_requests();

        session.metaserver_action(MetaserverAction::HostGame {
            name: Text(b"TFL Host Quit".to_vec()),
            password: Text::default(),
            port: 3453,
            autohost: false,
        });
        let _ = session.take_requests();
        let _ = session.drain_metaserver_requests();
        session.game_event(GameEvent::Net(NetEvent::Listening));
        let _ = session.drain_metaserver_requests();
        session.game_event(GameEvent::Net(NetEvent::Configuration(CODE_START)));
        let _ = session.drain_metaserver_requests();
        session.game_event(GameEvent::Loaded);
        session.game_event(GameEvent::Net(NetEvent::AllSynced));
        let _ = session.drain_metaserver_requests();
        assert!(matches!(
            session.screen(),
            Screen::Playing { overlay: None }
        ));
        session.act(Action::OpenPause);
        assert!(matches!(
            session.screen(),
            Screen::Playing {
                overlay: Some(mandrake_session::Overlay::Paused(_))
            }
        ));
        session
    }

    #[test]
    fn tfl_host_quit_reports_score_before_game_remove_and_deduplicates() {
        use mandrake_net::metaserver::wire::GameScorePacket;
        use mandrake_session::metaserver::{MetaserverRequest, MetaserverScreen};
        use mandrake_session::{Action, Screen};

        struct Harness {
            session: mandrake_session::Session,
            score_reported_for_match: bool,
            emitted: Vec<MetaserverRequest>,
        }

        let mut h = Harness {
            session: tfl_hosted_playing_metaserver_session(),
            score_reported_for_match: false,
            emitted: Vec::new(),
        };

        // Joiner path must not report a score.
        assert!(!report_metaserver_score_once(
            &mut h.session,
            &mut h.score_reported_for_match,
            false,
            || GameScorePacket {
                game_id: 700,
                ..GameScorePacket::default()
            },
        ));
        assert!(!h.score_reported_for_match);
        assert!(h.session.drain_metaserver_requests().is_empty());

        apply_tfl_quit_actions(
            &mut h,
            [Action::QuitToMenu],
            |h| {
                if report_metaserver_score_once(
                    &mut h.session,
                    &mut h.score_reported_for_match,
                    true,
                    || GameScorePacket {
                        game_id: 700,
                        ..GameScorePacket::default()
                    },
                ) {
                    h.emitted.extend(h.session.drain_metaserver_requests());
                }
            },
            |h, action| h.session.act(action),
        );
        h.emitted.extend(h.session.drain_metaserver_requests());

        assert!(h.score_reported_for_match);
        assert!(matches!(h.session.screen(), Screen::MainMenu(_)));
        assert!(matches!(
            h.session.metaserver_screen(),
            Some(MetaserverScreen::Room(_))
        ));
        assert!(!h.session.active_game_is_metaserver());

        let score_pos = h
            .emitted
            .iter()
            .position(|r| matches!(r, MetaserverRequest::SendGameScore(s) if s.game_id == 700))
            .expect("SendGameScore must be emitted on TFL host quit");
        let remove_pos = h
            .emitted
            .iter()
            .position(|r| matches!(r, MetaserverRequest::SyncGameRemove))
            .expect("SyncGameRemove must be emitted on TFL host quit");
        assert!(
            score_pos < remove_pos,
            "SendGameScore ({score_pos}) must precede SyncGameRemove ({remove_pos})"
        );
        assert_eq!(
            h.emitted
                .iter()
                .filter(|r| matches!(r, MetaserverRequest::SendGameScore(_)))
                .count(),
            1
        );

        // Second report in the same match is suppressed even while active_game is still live,
        // and resetting the flag on a new match allows reporting again.
        let mut session = tfl_hosted_playing_metaserver_session();
        let mut reported = false;
        assert!(report_metaserver_score_once(
            &mut session,
            &mut reported,
            true,
            || GameScorePacket {
                game_id: 701,
                ..GameScorePacket::default()
            },
        ));
        assert!(!report_metaserver_score_once(
            &mut session,
            &mut reported,
            true,
            || GameScorePacket {
                game_id: 701,
                ..GameScorePacket::default()
            },
        ));
        let first_match = session.drain_metaserver_requests();
        assert_eq!(
            first_match
                .iter()
                .filter(|r| matches!(r, MetaserverRequest::SendGameScore(_)))
                .count(),
            1
        );

        reported = false;
        assert!(report_metaserver_score_once(
            &mut session,
            &mut reported,
            true,
            || GameScorePacket {
                game_id: 702,
                ..GameScorePacket::default()
            },
        ));
        let next_match = session.drain_metaserver_requests();
        assert_eq!(
            next_match
                .iter()
                .filter(|r| matches!(r, MetaserverRequest::SendGameScore(s) if s.game_id == 702))
                .count(),
            1
        );
    }

    fn synthetic_tfl_gor_bytes(
        name: &str,
        checksum: u32,
        tags: &[(&[u8; 4], &[u8; 4], &[u8])],
    ) -> Vec<u8> {
        let mut out = vec![0u8; mandrake_tag::tfl::GorHeader::DATA_START as usize];
        let mut dir = Vec::new();
        for (group, id, data) in tags {
            let mut e = [0u8; mandrake_tag::tfl::GorTagHeader::SIZE];
            e[..4].copy_from_slice(&id[..]);
            e[0x20..0x24].copy_from_slice(&group[..]);
            e[0x24..0x28].copy_from_slice(&id[..]);
            e[0x2a..0x2c].copy_from_slice(&1u16.to_be_bytes());
            e[0x30..0x34].copy_from_slice(&(out.len() as u32).to_be_bytes());
            e[0x34..0x38].copy_from_slice(&(data.len() as u32).to_be_bytes());
            e[0x3c..0x40].copy_from_slice(b"myth");
            out.extend_from_slice(data);
            dir.extend_from_slice(&e);
        }
        let dir_off = out.len() as u32;
        out[0..2].copy_from_slice(&1u16.to_be_bytes());
        out[2..4].copy_from_slice(&1u16.to_be_bytes());
        let name_bytes = name.as_bytes();
        let copy_len = name_bytes.len().min(31);
        out[4..4 + copy_len].copy_from_slice(&name_bytes[..copy_len]);
        out[0x24..0x28].copy_from_slice(&checksum.to_be_bytes());
        out[0x28..0x2c].copy_from_slice(&dir_off.to_be_bytes());
        out[0x2c..0x2e].copy_from_slice(&(tags.len() as u16).to_be_bytes());
        out[0x2e..0x30]
            .copy_from_slice(&(mandrake_tag::tfl::GorTagHeader::SIZE as u16).to_be_bytes());
        out.extend_from_slice(&dir);
        out
    }

    fn synthetic_tfl_map(archive: mandrake_tag::TagArchive) -> TflMap {
        let tfl_mesh = mandrake_tag::tfl::TflMesh {
            landscape_tag: FourCC(*b"00tm"),
            media_tag: None,
            submesh_w: 4,
            submesh_h: 4,
            cell_width: 64,
            cell_height: 64,
            cells: Vec::new(),
            palettes: Vec::new(),
            markers: Vec::new(),
            ambient_sound_tag: None,
            map_action_count: 0,
            string_list_tag: None,
            postgame_tag: None,
            pregame_tag: None,
            overhead_tag: None,
            next_mesh_tag: None,
        };
        let mesh = mandrake_tag::MeshTag {
            mesh_id: FourCC(*b"00tm"),
            landscape_tag: FourCC(*b"00tm"),
            media_tag: FourCC(*b"00tm"),
            submesh_w: 4,
            submesh_h: 4,
            cell_width: 64,
            cell_height: 64,
            total_cells: 0,
            mesh_offset: 0,
            mesh_size: 0,
            cells: Vec::new(),
            palette_count: 0,
            palette_offset: 0,
            marker_count: 0,
            marker_offset: 0,
            palettes: Vec::new(),
            markers: Vec::new(),
            string_list_tag: None,
            overhead_tag: None,
            pregame_story_tag: None,
            postgame_tag: None,
            next_mesh_id: None,
            landscape_shading: Default::default(),
            reverb: None,
        };
        TflMap {
            tfl_mesh,
            mesh,
            mesh_name: "Test TFL Map".to_owned(),
            texture: None,
            archive,
            film: None,
            film_bytes: None,
            active_plugin: None,
        }
    }

    #[test]
    fn tfl_plugins_reports_mounted_external_gor_and_addon_checksums() {
        use crate::dev_console::{DevConsoleHost, PluginInfo};

        let vfs = mandrake_common::MemoryVfs::new();
        vfs.insert(
            "tfl/tags/ARTSOUND.GOR",
            synthetic_tfl_gor_bytes("artsound.gor", 0x1111_0001, &[(b"soun", b"0801", b"pcm")]),
        );
        vfs.insert(
            "tfl/tags/TAGS.GOR",
            synthetic_tfl_gor_bytes("tags.gor", 0x1111_0002, &[(b"mesh", b"00tm", b"cells")]),
        );
        vfs.insert(
            "tfl/tags/PRIVATE.GOR",
            synthetic_tfl_gor_bytes("private.gor", 0x1111_0003, &[(b"stli", b"inmn", b"ok\0")]),
        );
        vfs.insert(
            "tfl/tags/plugins/bagrada_tfl.gor",
            synthetic_tfl_gor_bytes(
                "Bagrada TFL",
                0x89ab_cdef,
                &[(b"mesh", b"00tm", b"plugin cells")],
            ),
        );

        let addon_header = mandrake_tag::SBMonoHeader {
            r#type: mandrake_tag::tag_files::TYPE_ADDON,
            version: 1,
            name: mandrake_tag::encode_c_string("TFL HD Sprites"),
            description: [0; 64],
            entry_tag_count: 0,
            tag_list_count: 0,
            checksum: 0x4242_1337u32.to_be_bytes(),
            flags: 0,
            size: mandrake_tag::SBMonoHeader::SIZE as u32,
            header_checksum: [0; 4],
            padding: [0; 4],
            signature: mandrake_tag::SBMonoHeader::SIG_MTH2,
        };
        let addon_bytes = mandrake_tag::write_monolith(&addon_header, &[], &[]).unwrap();
        vfs.insert("tfl/plugins/tfl_hd_pack", addon_bytes);

        let stock_archive = mandrake_tag::tag_files::open_tfl_tags_with_plugin_in_vfs(
            &vfs,
            std::path::Path::new("tfl"),
            None,
        )
        .unwrap();
        let plugin_archive = mandrake_tag::tag_files::open_tfl_tags_with_plugin_in_vfs(
            &vfs,
            std::path::Path::new("tfl"),
            Some(std::path::Path::new("tfl/tags/plugins/bagrada_tfl.gor")),
        )
        .unwrap();
        let addon_archive =
            mandrake_tag::TagArchive::open(&vfs, "tfl/plugins/tfl_hd_pack").unwrap();

        let args = Args::parse_from([
            "mandrake",
            "--game",
            "tfl",
            "--mesh",
            "00tm",
            "--tfl-data",
            "/nonexistent",
            "--plugin",
            "MissingCliPlugin",
        ]);
        let setup_for = |a: &Args| SceneSetup {
            audio: None,
            view: ViewSettings::of(a),
            menu_filter: InterfaceFilter::Nearest,
            cutscene_filter: InterfaceFilter::Nearest,
        };

        let stock_app = TflApp::new(
            &args,
            setup_for(&args),
            synthetic_tfl_map(stock_archive),
            None,
            Controls::default(),
        )
        .unwrap();
        assert!(stock_app.plugins().is_empty());

        let mounted_archive = plugin_archive.with_overrides(vec![addon_archive]);
        let plugin_app = TflApp::new(
            &args,
            setup_for(&args),
            synthetic_tfl_map(mounted_archive),
            None,
            Controls::default(),
        )
        .unwrap();
        assert_eq!(
            plugin_app.plugins(),
            vec![
                PluginInfo {
                    name: "Bagrada TFL".to_owned(),
                    checksum: 0x89ab_cdef,
                },
                PluginInfo {
                    name: "TFL HD Sprites".to_owned(),
                    checksum: 0x4242_1337,
                },
            ]
        );
    }

    #[test]
    fn tfl_confined_cursor_on_leave_gates_fullscreen_focus_console_and_menus() {
        use crate::app::game_scene::FrameScene;

        let args = Args::parse_from([
            "mandrake",
            "--game",
            "tfl",
            "--mesh",
            "00tm",
            "--tfl-data",
            "/nonexistent",
        ]);
        let setup = SceneSetup {
            audio: None,
            view: ViewSettings::of(&args),
            menu_filter: InterfaceFilter::Nearest,
            cutscene_filter: InterfaceFilter::Nearest,
        };
        let mut controls = Controls::default();
        controls.options.confine_cursor = true;
        let mut app = TflApp::new(
            &args,
            setup,
            synthetic_tfl_map(mandrake_tag::TagArchive::from_tfl_tags("test", Vec::new())),
            None,
            controls,
        )
        .unwrap();
        app.size = (1920, 1080);
        app.mouse = Some((1918, 240));

        assert_eq!(app.confined_cursor_on_leave(true), Some((1919.0, 240.0)));
        assert_eq!(app.confined_cursor_on_leave(false), None);

        app.controls.options.confine_cursor = false;
        assert_eq!(app.confined_cursor_on_leave(true), None);
        app.controls.options.confine_cursor = true;

        app.window_event(&WindowEvent::Focused(false), (1920, 1080));
        app.mouse = Some((1918, 240));
        assert_eq!(app.confined_cursor_on_leave(true), None);
        app.window_event(&WindowEvent::Focused(true), (1920, 1080));
        assert_eq!(app.confined_cursor_on_leave(true), Some((1919.0, 240.0)));

        app.dev_console.open();
        assert_eq!(app.confined_cursor_on_leave(true), None);
        app.dev_console.close();

        let saved_game = app.game.take();
        assert_eq!(app.confined_cursor_on_leave(true), None);
        app.game = saved_game;
        assert_eq!(app.confined_cursor_on_leave(true), Some((1919.0, 240.0)));
    }

    #[test]
    fn tfl_net_menu_tracks_metaserver_game_name_on_player_save() {
        use mandrake_session::net::NetSettings;
        use mandrake_session::{Request, Text};

        assert_eq!(
            crate::metaserver::default_metaserver_game_name(&NetSettings::default()),
            Text::default()
        );

        let archive =
            std::sync::Arc::new(mandrake_tag::TagArchive::from_tfl_tags("test", Vec::new()));
        let mut net = crate::tfl_net::menu::TflMenuNet::new_with_options(
            archive,
            true,
            None,
            None,
            mandrake_net::tfl::TflWireMode::Mandrake,
            None,
        );
        let mut initial = NetSettings {
            port: 3453,
            ..NetSettings::default()
        };
        initial.set_name(&Text(b"Alric".to_vec()));
        net.set_host_defaults(
            initial.port,
            crate::metaserver::default_metaserver_game_name(&initial),
        );
        assert_eq!(net.host_port(), 3453);
        assert_eq!(net.host_game_name(), &Text(b"Alric's Game".to_vec()));

        let mut updated = NetSettings {
            port: 3459,
            ..NetSettings::default()
        };
        updated.set_name(&Text(b"Rabican".to_vec()));
        let _ = net.perform(Request::SaveNetPlayer(updated), None, true);
        assert_eq!(net.host_port(), 3459);
        assert_eq!(net.host_game_name(), &Text(b"Rabican's Game".to_vec()));
    }

    #[test]
    fn tfl_menus_startup_activates_cli_tfl_plugin_and_restores_stock_on_switch() {
        use mandrake_session::net::{NetEvent, NetRequest};
        use mandrake_session::tfl::LEVEL_SOLO;
        use mandrake_session::{Action, Request, Screen};
        use mandrake_tag::tfl::gor::{GorHeader, GorTagHeader};

        type GorTagSpec<'a> = ([u8; 4], [u8; 4], &'a str, u16, &'a [u8]);

        fn build_gor(name: &str, checksum: u32, gor_type: u16, tags: &[GorTagSpec<'_>]) -> Vec<u8> {
            let mut out = vec![0u8; GorHeader::DATA_START as usize];
            let mut dir = Vec::new();
            for &(group, id, tag_name, version, payload) in tags {
                let mut entry = [0u8; GorTagHeader::SIZE];
                let nb = tag_name.as_bytes();
                let nlen = nb.len().min(31);
                entry[..nlen].copy_from_slice(&nb[..nlen]);
                entry[0x20..0x24].copy_from_slice(&group);
                entry[0x24..0x28].copy_from_slice(&id);
                entry[0x2a..0x2c].copy_from_slice(&version.to_be_bytes());
                entry[0x30..0x34].copy_from_slice(&(out.len() as u32).to_be_bytes());
                entry[0x34..0x38].copy_from_slice(&(payload.len() as u32).to_be_bytes());
                entry[0x3c..0x40].copy_from_slice(&GorTagHeader::SIGNATURE.0);
                out.extend_from_slice(payload);
                dir.extend_from_slice(&entry);
            }
            let dir_off = out.len() as u32;
            out[0..2].copy_from_slice(&gor_type.to_be_bytes());
            out[2..4].copy_from_slice(&1u16.to_be_bytes());
            let nb = name.as_bytes();
            let nlen = nb.len().min(31);
            out[4..4 + nlen].copy_from_slice(&nb[..nlen]);
            out[0x24..0x28].copy_from_slice(&checksum.to_be_bytes());
            out[0x28..0x2c].copy_from_slice(&dir_off.to_be_bytes());
            out[0x2c..0x2e].copy_from_slice(&(tags.len() as u16).to_be_bytes());
            out[0x2e..0x30].copy_from_slice(&(GorTagHeader::SIZE as u16).to_be_bytes());
            out.extend_from_slice(&dir);
            out
        }

        fn mesh_payload(flags: u32, names: &[u8; 4]) -> Vec<u8> {
            let mut d = vec![0u8; 0x110];
            d[0x4c..0x50].copy_from_slice(&flags.to_be_bytes());
            d[0x8c..0x90].copy_from_slice(names);
            d
        }

        let tmp = std::env::temp_dir().join(format!(
            "mandrake_tfl_menus_cli_plugin_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let tags_dir = tmp.join("tags");
        let plugins_dir = tags_dir.join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();

        let private_checksum = 0x22cb_50e1;
        let plugin_checksum = 0xcafe_babe;
        let stock_mesh = mesh_payload(LEVEL_SOLO, b"st01");
        let plugin_mesh = mesh_payload(LEVEL_SOLO, b"pl01");

        std::fs::write(
            tags_dir.join("ARTSOUND.GOR"),
            build_gor(
                "ARTSOUND",
                0x1111_0000,
                0,
                &[(*b"soun", *b"s001", "snd", 1, &[1, 2, 3, 4])],
            ),
        )
        .unwrap();
        std::fs::write(
            tags_dir.join("TAGS.GOR"),
            build_gor(
                "TAGS",
                0x0000_2222,
                0,
                &[
                    (*b"mesh", *b"ambu", "01 crow's bridge", 7, &stock_mesh),
                    (*b"stli", *b"st01", "st01", 1, b"Crow's Bridge\0"),
                ],
            ),
        )
        .unwrap();
        std::fs::write(
            tags_dir.join("PRIVATE.GOR"),
            build_gor(
                "PRIVATE",
                private_checksum,
                0,
                &[(*b"text", *b"t001", "priv", 1, b"hi")],
            ),
        )
        .unwrap();
        let plugin_path = plugins_dir.join("FallenCampaign.gor");
        std::fs::write(
            &plugin_path,
            build_gor(
                "Fallen Campaign",
                plugin_checksum,
                1,
                &[
                    (*b"mesh", *b"zm01", "zm01 Prologue", 7, &plugin_mesh),
                    (*b"stli", *b"pl01", "pl01", 1, b"~ Prologue ~\0"),
                ],
            ),
        )
        .unwrap();

        let args = Args::parse_from([
            "mandrake",
            "--game",
            "tfl",
            "--tfl-data",
            &tmp.to_string_lossy(),
            "--tfl-plugin",
            "FallenCampaign.gor",
        ]);
        let mut menus = Menus::new(&tmp, &args, None, None).expect("open TFL menus with plugin");

        assert_eq!(menus.session.tfl_data()[1], plugin_checksum);
        assert_eq!(
            menus.session.tfl().unwrap().active_plugin_path(),
            Some(plugin_path.as_path())
        );

        menus.session.act(Action::NewGame {
            all_levels: false,
            include_secret: false,
        });
        let Screen::NewGame(ng) = menus.session.screen() else {
            panic!("expected NewGame");
        };
        assert!(ng.levels.iter().any(|l| l.mesh == FourCC(*b"zm01")));
        assert_eq!(ng.level, Some(FourCC(*b"zm01")));

        let described = menus.net.perform(
            Request::DescribeNetGame(Box::new(mandrake_session::films::FilmGame {
                mesh: FourCC(*b"zm01"),
                ..Default::default()
            })),
            None,
            false,
        );
        assert!(matches!(
            described.as_slice(),
            [NetEvent::GameDescribed(g)] if g.map_name.as_ref().is_some_and(|n| n.0 == b"~ Prologue ~")
        ));

        menus.net.perform(
            Request::Net(NetRequest::SwitchTflPlugin(private_checksum)),
            None,
            false,
        );
        let described_after_stock = menus.net.perform(
            Request::DescribeNetGame(Box::new(mandrake_session::films::FilmGame {
                mesh: FourCC(*b"zm01"),
                ..Default::default()
            })),
            None,
            false,
        );
        assert!(matches!(
            described_after_stock.as_slice(),
            [NetEvent::GameDescribed(g)] if g.map_name.is_none()
        ));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tfl_menus_metaserver_startup_arms_target_and_uses_shared_m2_fallback() {
        use mandrake_session::metaserver::{MetaserverStartupAction, MetaserverStartupTarget};
        use mandrake_session::{MetaserverScreen, MetaserverSettings, NetScreen, Screen, Text};
        use mandrake_tag::tfl::gor::{GorHeader, GorTagHeader};

        fn minimal_gor(name: &str, checksum: u32) -> Vec<u8> {
            let mut out = vec![0u8; GorHeader::DATA_START as usize];
            let mut entry = [0u8; GorTagHeader::SIZE];
            entry[0..3].copy_from_slice(b"tag");
            entry[0x20..0x24].copy_from_slice(b"text");
            entry[0x24..0x28].copy_from_slice(b"t001");
            entry[0x2a..0x2c].copy_from_slice(&1u16.to_be_bytes());
            entry[0x30..0x34].copy_from_slice(&(out.len() as u32).to_be_bytes());
            entry[0x34..0x38].copy_from_slice(&2u32.to_be_bytes());
            entry[0x3c..0x40].copy_from_slice(&GorTagHeader::SIGNATURE.0);
            out.extend_from_slice(b"hi");
            let dir_off = out.len() as u32;
            out[2..4].copy_from_slice(&1u16.to_be_bytes());
            let nb = name.as_bytes();
            out[4..4 + nb.len().min(31)].copy_from_slice(&nb[..nb.len().min(31)]);
            out[0x24..0x28].copy_from_slice(&checksum.to_be_bytes());
            out[0x28..0x2c].copy_from_slice(&dir_off.to_be_bytes());
            out[0x2c..0x2e].copy_from_slice(&1u16.to_be_bytes());
            out[0x2e..0x30].copy_from_slice(&(GorTagHeader::SIZE as u16).to_be_bytes());
            out.extend_from_slice(&entry);
            out
        }

        let tmp = std::env::temp_dir().join(format!(
            "mandrake_tfl_ms_startup_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let tags_dir = tmp.join("tags");
        std::fs::create_dir_all(&tags_dir).unwrap();
        for (file, csum) in [
            ("ARTSOUND.GOR", 0x1111_0000),
            ("TAGS.GOR", 0x0000_2222),
            ("PRIVATE.GOR", 0x22cb_50e1),
        ] {
            std::fs::write(tags_dir.join(file), minimal_gor(file, csum)).unwrap();
        }

        let profile_path = tmp.join("net_profile.toml");
        let empty_args = Args::parse_from([
            "mandrake",
            "--game",
            "tfl",
            "--tfl-data",
            &tmp.to_string_lossy(),
            "--metaserver-room",
            "2",
            "--metaserver-join-host",
            "88",
        ]);
        let mut unauth_menus =
            Menus::new_with_net_profile(&tmp, &empty_args, None, None, Some(profile_path.clone()))
                .expect("open TFL menus without saved credentials");
        assert_eq!(
            unauth_menus.session.metaserver_startup_target(),
            Some(&MetaserverStartupTarget {
                room_id: Some(2),
                action: MetaserverStartupAction::JoinGame {
                    host_user_id: Some(88),
                    game_name: None,
                },
            })
        );
        let _ = unauth_menus.frame();
        assert!(matches!(
            unauth_menus.session.screen(),
            Screen::Net(NetScreen::Player(_))
        ));
        assert!(unauth_menus.session.metaserver_screen().is_none());
        assert!(!profile_path.exists());

        let mut shared_m2 = MetaserverSettings {
            login: Text(b"Balin".to_vec()),
            save_password: true,
            host_override: Some("127.0.0.1:1".to_owned()),
            ..MetaserverSettings::default()
        };
        shared_m2.set_password_plaintext(b"secretpw");
        crate::settings::save_metaserver_settings(&profile_path, &shared_m2).unwrap();
        let before_disk = std::fs::read_to_string(&profile_path).unwrap();

        let fallback_args = Args::parse_from([
            "mandrake",
            "--game",
            "tfl",
            "--tfl-data",
            &tmp.to_string_lossy(),
            "--metaserver-host",
            "127.0.0.1:1",
            "--metaserver-room",
            "3",
            "--metaserver-host-game",
        ]);
        let mut auto_menus = Menus::new_with_net_profile(
            &tmp,
            &fallback_args,
            None,
            None,
            Some(profile_path.clone()),
        )
        .expect("open TFL menus with shared Myth II metaserver profile");
        let _ = auto_menus.frame();
        assert!(matches!(
            auto_menus.session.metaserver_screen(),
            Some(MetaserverScreen::Connecting(_) | MetaserverScreen::Error(_, _))
        ));
        let after_disk = std::fs::read_to_string(&profile_path).unwrap();
        assert_eq!(
            before_disk, after_disk,
            "transient shared-credential auto-connect must not modify net_profile.toml"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

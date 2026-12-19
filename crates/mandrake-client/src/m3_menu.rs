use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mandrake_common::FourCC;
use mandrake_dialogs::m3::M3Dialogs;
use mandrake_dialogs::resources::Resources;
use mandrake_m3_sim::M3CarnageReport;
use mandrake_rec::m3::{M3MonsterInitializer, M3Recording, M3RecordingHeader};
use mandrake_rec::saved_game::Snapshot;
use mandrake_render::{InterfaceFrame, InterfacePresenter};
use mandrake_session::films::FilmGame;
use mandrake_session::m3::{
    M3_LAST_RECORDING_FILE, M3_PROGRESS_FILE, M3Game, M3Prefs, films_dir, level_header, level_name,
    look_up_film, m3_string, m3_string_lines,
};
use mandrake_session::report::{
    EpiloguePage, FilmPages, Graph, GraphLine, PostgameReport, RankRow, ReportSection, SectionKind,
};
use mandrake_session::saves::{LocalZone, SaveFile, autosave_name, date_string, quicksave_name};
use mandrake_session::{
    Action, FrameInput, GameEvent, GameStart, MetaserverAction, MetaserverRequest,
    MetaserverSessionEvent, MetaserverSettings, Overlay, Request, Screen, Session, SoundCue, Text,
    UiEvent,
};
use mandrake_tag::TagArchive;
use mandrake_view::canvas_fit::CanvasFit;
use mandrake_view::interface_picture::{InterfaceFilter, InterfacePicture};
use winit::event::WindowEvent;
use winit::keyboard::ModifiersState;

use crate::app::cursor::{CursorBitmap, SoftwareCursor};
use crate::app::input::WheelNotches;
use crate::app::menu_sound::NO_MENU_MUSIC;
use crate::args::Args;
use crate::audio_out::AudioLink;
use crate::clock::Instant;
use crate::m3_audio::{
    M3_EPILOGUE_MUSIC, M3_MENU_MUSIC_TRACKS, M3_UI_SOUND_CANCEL, M3_UI_SOUND_MENU_IN,
    M3_UI_SOUND_MENU_OUT, M3_UI_SOUND_OK, M3MenuSound,
};
use crate::ui_scale::UiScale;

const MAX_FILM_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) const M3_MENU_TITLE: &str = "Myth III: The Wolf Age";
pub(crate) const OVERLAY_CANVAS: (u32, u32) = crate::ui_scale::ZOOM_REFERENCE;
const UNIT_TRADING_BASE_HEIGHT: i32 = 146;

pub(crate) fn overlay_fit(ui: UiScale) -> CanvasFit {
    crate::ui_scale::dialog_fit(ui, OVERLAY_CANVAS)
}

fn ui_scale_for(size: (u32, u32), zoom_percent: Option<u16>) -> UiScale {
    let mode = match zoom_percent {
        Some(pct) => crate::ui_scale::UiScaleMode::Zoom(pct),
        None => crate::ui_scale::UiScaleMode::Native,
    };
    UiScale::new(mode, size.0, size.1)
}

pub(crate) fn unit_trading_overlay_fit(
    ui: UiScale,
    hud_defs: &crate::m3_hud::M3HudDialogDefs,
    dialog_height: i32,
) -> CanvasFit {
    let base = overlay_fit(ui);
    let layout = crate::m3_hud::M3HudLayout::compute_for_ui(ui, hud_defs, 1.0);
    let aligned_top = ui.view_bars((layout.unit_set_bar.top, 0)).0;
    let scaled_h = (f64::from(dialog_height.max(1)) * base.factor).round() as i32;
    let max_y = (ui.window.1 as i32 - scaled_h).max(0);
    let origin_y = aligned_top.clamp(0, max_y);
    CanvasFit {
        origin: (base.origin.0, origin_y),
        factor: base.factor,
        size: base.size,
    }
}

pub(crate) fn scale_overlay_dst(dst: [i32; 4], fit: CanvasFit) -> [i32; 4] {
    let x0 = fit.origin.0 + (f64::from(dst[0]) * fit.factor).round() as i32;
    let y0 = fit.origin.1 + (f64::from(dst[1]) * fit.factor).round() as i32;
    let x1 = fit.origin.0 + (f64::from(dst[0] + dst[2]) * fit.factor).round() as i32;
    let y1 = fit.origin.1 + (f64::from(dst[1] + dst[3]) * fit.factor).round() as i32;
    [x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum M3Launch {
    Level {
        level: FourCC,
        difficulty: i16,
        veterans: Vec<M3MonsterInitializer>,
    },
    Film(PathBuf),
    Restore(PathBuf),
    NetGame(FourCC),
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum M3SaveRequest {
    Named(Vec<u8>),
    Autosave,
    Quicksave,
}

#[derive(Debug, Default)]
pub struct M3MenuStep {
    pub launch: Option<M3Launch>,
    pub paused: Option<bool>,
    pub drop_game: bool,
    pub take_snapshot: bool,
    pub save_game: Vec<M3SaveRequest>,
}

impl M3MenuStep {
    fn merge(&mut self, other: Self) {
        if other.drop_game {
            self.drop_game = true;
        }
        if let Some(p) = other.paused {
            self.paused = Some(p);
        }
        if other.take_snapshot {
            self.take_snapshot = true;
        }
        self.save_game.extend(other.save_game);
        if let Some(launch) = other.launch {
            self.launch = Some(launch);
        }
    }
}

pub(crate) fn our_m3_films_dir() -> Option<PathBuf> {
    crate::user_dirs::config_file("m3-recordings")
}

pub(crate) fn our_m3_saves_dir() -> Option<PathBuf> {
    crate::user_dirs::config_file("m3-saves")
}

fn open_session_with_archive(
    game_dir: &Path,
    archive: Arc<TagArchive>,
    our_films: Option<PathBuf>,
    our_saves: Option<PathBuf>,
    progress_path: Option<PathBuf>,
) -> (Session, Option<crate::settings::ProgressFile>) {
    let game = M3Game::with_shared_archive(
        game_dir,
        archive,
        M3Prefs::read(game_dir),
        our_films,
        our_saves,
    );
    let file = progress_path
        .map(|path| crate::settings::ProgressFile::new(path, game.game_dir.clone(), "Myth III"));
    let (progress, file) = match file.as_ref().map(|f| (f.load(), f)) {
        Some((Ok(progress), _)) => (progress, file),
        Some((Err(e), f)) => {
            tracing::warn!(
                "Myth III progress: {}: {e}; using game preferences without saving",
                f.path().display()
            );
            (None, None)
        }
        None => (None, None),
    };
    (Session::new_m3(game, progress), file)
}

fn launch_of(start: &GameStart) -> M3Launch {
    if start.net.is_some() {
        return M3Launch::NetGame(start.mesh);
    }
    match &start.film {
        Some(path) if start.restore => M3Launch::Restore(path.clone()),
        Some(path) => M3Launch::Film(path.clone()),
        None => M3Launch::Level {
            level: start.mesh,
            difficulty: start.difficulty,
            veterans: start.veterans.iter().cloned().map(Into::into).collect(),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuScreenTag {
    MainMenu,
    SubMenu,
    Cutscene,
    Briefing,
    Postgame,
    CampaignEnd,
    FilmReport,
    Playing,
    Overlay,
    Other,
}

impl MenuScreenTag {
    fn of(screen: &Screen<'_>) -> Self {
        match screen {
            Screen::MainMenu(_) => Self::MainMenu,
            Screen::NewGame(_) | Screen::Films(_) | Screen::SavedGames(_) | Screen::Net(_) => {
                Self::SubMenu
            }
            Screen::Cutscene(_) => Self::Cutscene,
            Screen::Briefing(_) => Self::Briefing,
            Screen::Postgame(_) => Self::Postgame,
            Screen::CampaignEnd(_) => Self::CampaignEnd,
            Screen::FilmReport(_) => Self::FilmReport,
            Screen::Playing { overlay: None } => Self::Playing,
            Screen::Playing { overlay: Some(_) } | Screen::Restoring(_) => Self::Overlay,
            _ => Self::Other,
        }
    }
}

pub struct M3Menus {
    session: Session,
    progress: Option<crate::settings::ProgressFile>,
    net: crate::m3_menu_net::M3MenuNet,
    metaserver: crate::metaserver::MetaserverConnection,
    metaserver_waker_set: bool,
    active_metaserver_game_id: u32,
    metaserver_user_id: u32,
    score_reported_for_match: bool,
    metaserver_settings: MetaserverSettings,
    disk_metaserver_host_override: Option<String>,
    cli_metaserver_host: Option<String>,
    pending_metaserver_startup: Option<Option<MetaserverAction>>,
    metaserver_settings_path: Option<PathBuf>,
    game_dir: PathBuf,
    dialogs: M3Dialogs,
    presenter: Option<InterfacePresenter>,
    sound: M3MenuSound,
    music_enabled: bool,
    music_index: usize,
    events: Vec<UiEvent>,
    wheel: WheelNotches,
    clock: Instant,
    modifiers: ModifiersState,
    last_screen: MenuScreenTag,
    pending_launch: Option<M3Launch>,
    prompt_snapshot: Option<Snapshot>,
    menu_filter: InterfaceFilter,
    cursor: Option<SoftwareCursor>,
    cursor_in_window: bool,
    last_cursor: Option<(i32, i32)>,
    last_compact_overlay: bool,
    last_overlay_fit: Option<CanvasFit>,
    hud_defs: crate::m3_hud::M3HudDialogDefs,
    #[cfg(not(target_arch = "wasm32"))]
    allow_native_dialogs: bool,
}

impl M3Menus {
    pub(crate) fn new(
        game_dir: &Path,
        args: &Args,
        audio: Option<AudioLink>,
        menu_filter: InterfaceFilter,
    ) -> anyhow::Result<Self> {
        let progress_path = crate::user_dirs::config_file(M3_PROGRESS_FILE);
        Self::new_with_dirs(
            game_dir,
            args,
            audio,
            menu_filter,
            our_m3_films_dir(),
            our_m3_saves_dir(),
            progress_path,
        )
    }

    pub fn new_headless(
        game_dir: &Path,
        args: &Args,
        settings_path: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        Self::new_with_net_settings(
            game_dir,
            args,
            None,
            InterfaceFilter::default(),
            None,
            None,
            None,
            settings_path,
        )
    }

    pub(crate) fn new_with_dirs(
        game_dir: &Path,
        args: &Args,
        audio: Option<AudioLink>,
        menu_filter: InterfaceFilter,
        our_films: Option<PathBuf>,
        our_saves: Option<PathBuf>,
        progress_path: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        Self::new_with_net_settings(
            game_dir,
            args,
            audio,
            menu_filter,
            our_films,
            our_saves,
            progress_path,
            crate::settings::user_net_profile_path(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_net_settings(
        game_dir: &Path,
        args: &Args,
        audio: Option<AudioLink>,
        menu_filter: InterfaceFilter,
        our_films: Option<PathBuf>,
        our_saves: Option<PathBuf>,
        progress_path: Option<PathBuf>,
        net_settings_path: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let plugin_refs: Vec<&str> = args.plugin.iter().map(String::as_str).collect();
        let tag_files = mandrake_tag::m3::m3_tag_files_with_plugins(game_dir, &plugin_refs);
        if !tag_files.missing_plugins.is_empty() {
            tracing::warn!(
                "Myth III plugins not installed: {}",
                tag_files.missing_plugins.join(", ")
            );
        }
        let archive = Arc::new(
            mandrake_tag::m3::open_m3_tag_files(game_dir, &tag_files, args.include_local())
                .map_err(|e| anyhow::anyhow!("Myth III tags in {}: {e}", game_dir.display()))?,
        );
        let (mut session, progress) = open_session_with_archive(
            game_dir,
            Arc::clone(&archive),
            our_films,
            our_saves,
            progress_path,
        );
        let saved_metaserver = match net_settings_path.as_deref() {
            Some(p) if crate::settings::user_net_profile_path().as_deref() == Some(p) => {
                crate::settings::load_user_m3_metaserver_settings()
            }
            Some(p) => crate::settings::load_m3_metaserver_settings(p),
            None => Ok(MetaserverSettings::default()),
        }
        .unwrap_or_else(|err| {
            tracing::warn!("settings: Myth III metaserver settings were not loaded: {err}");
            MetaserverSettings::default()
        });
        let disk_metaserver_host_override = saved_metaserver.host_override.clone();
        let cli_metaserver_host =
            crate::metaserver::normalize_cli_host_override(args.metaserver_host.as_deref());
        let ms_config = crate::m3::metaserver::discover_m3_metaserver_config(
            &archive,
            saved_metaserver,
            cli_metaserver_host.as_deref(),
        );
        session.enable_metaserver(ms_config);
        let mut metaserver_settings = session.metaserver_settings().cloned().unwrap_or_default();
        if args.metaserver_startup_requested() {
            metaserver_settings.use_metaserver = true;
        }
        let net_settings = match net_settings_path.as_deref() {
            Some(p) if crate::settings::user_net_profile_path().as_deref() == Some(p) => {
                crate::settings::load_user_m3_net_settings().ok()
            }
            Some(p) => crate::settings::load_m3_net_settings(p).ok(),
            None => None,
        }
        .unwrap_or_else(crate::settings::net_defaults);
        let mut net = crate::m3_menu_net::M3MenuNet::new_with_metaserver_host(
            game_dir.to_path_buf(),
            Arc::clone(&archive),
            true,
            net_settings_path.clone(),
            cli_metaserver_host.clone(),
        );
        net.set_metaserver_startup_requested(args.metaserver_startup_requested());
        #[cfg(not(target_arch = "wasm32"))]
        net.set_upnp(args.upnp_enabled());
        let initial_game_name = crate::m3::metaserver::default_m3_game_name(&net_settings);
        let pending_metaserver_startup = if args.metaserver_startup_requested() {
            let shared_m2 = if metaserver_settings.login.0.is_empty() && !args.metaserver_guest {
                let m2_dir = Some(mandrake_common::data_dirs::myth2_dir())
                    .filter(|d| d.join("tags").is_dir());
                let persist =
                    crate::conf::persist_imported_profile(args.conf.as_deref(), args.is_headless());
                let loaded = match net_settings_path.as_deref() {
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
                    let host = crate::metaserver::resolve_shared_m2_metaserver_host(
                        &ms,
                        m2_dir.as_deref(),
                    );
                    (ms, host)
                })
            } else {
                None
            };
            let target = crate::metaserver::build_metaserver_startup_target(
                args,
                initial_game_name.clone(),
                net_settings.port,
            );
            session.set_metaserver_startup_target(target);
            let active_host = session
                .metaserver_config()
                .map(|c| c.active_endpoint().0)
                .unwrap_or_default();
            Some(crate::metaserver::resolve_startup_connect_action(
                args,
                &metaserver_settings,
                &active_host,
                shared_m2.as_ref().map(|(ms, h)| (ms, h.as_str())),
            ))
        } else {
            None
        };
        let audio = audio.filter(|_| !args.mute);
        let flags = crate::m3_audio::m3_sound_preference_flags(game_dir);
        let music_enabled = !args.mute && (flags & NO_MENU_MUSIC == 0);
        let seed = crate::clock::SystemTime::now()
            .duration_since(crate::clock::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let dialogs_archive = Arc::clone(&archive);
        let dialogs_res = Resources::from_source(move |group, id| {
            let entry = dialogs_archive.find_tag_by_id(group, id)?;
            dialogs_archive.get_tag_data(entry).ok()
        });
        let cursor = CursorBitmap::m3_default_from_archive(&archive).map(SoftwareCursor::new);
        let hud_defs = crate::m3_hud::M3HudDialogDefs::from_archive(&archive);
        let sound = M3MenuSound::new(audio, archive, game_dir.to_path_buf(), seed);
        let mut dialogs = M3Dialogs::with_resources(dialogs_res).with_menu_filter(menu_filter);
        dialogs.set_metaserver_settings(Some(metaserver_settings.clone()));
        dialogs.set_metaserver_host_port(net_settings.port);
        dialogs.set_metaserver_game_name(initial_game_name);
        let last_screen = MenuScreenTag::of(&session.screen());
        Ok(Self {
            session,
            progress,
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
            metaserver_settings_path: net_settings_path,
            game_dir: game_dir.to_path_buf(),
            dialogs,
            presenter: None,
            sound,
            music_enabled,
            music_index: 0,
            events: Vec::new(),
            wheel: WheelNotches::default(),
            clock: Instant::now(),
            modifiers: ModifiersState::empty(),
            last_screen,
            pending_launch: None,
            prompt_snapshot: None,
            menu_filter,
            cursor,
            cursor_in_window: false,
            last_cursor: None,
            last_compact_overlay: false,
            last_overlay_fit: None,
            hud_defs,
            #[cfg(not(target_arch = "wasm32"))]
            allow_native_dialogs: crate::folder_picker::allows_native_dialogs(args),
        })
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn dialogs(&self) -> &M3Dialogs {
        &self.dialogs
    }

    pub fn dialogs_mut(&mut self) -> &mut M3Dialogs {
        &mut self.dialogs
    }

    pub fn net(&self) -> &crate::m3_menu_net::M3MenuNet {
        &self.net
    }

    pub fn net_mut(&mut self) -> &mut crate::m3_menu_net::M3MenuNet {
        &mut self.net
    }

    pub(crate) fn set_net_waker(&mut self, waker: Option<mandrake_net::transport::Waker>) {
        if let Some(waker) = waker {
            if !self.metaserver_waker_set {
                self.metaserver.set_waker(Some(waker.clone()));
                self.metaserver_waker_set = true;
            }
            self.net.set_waker(Some(waker));
        } else {
            self.metaserver.set_waker(None);
            self.metaserver_waker_set = false;
            self.net.set_waker(None);
        }
    }

    pub fn metaserver_is_active(&self) -> bool {
        self.metaserver.is_active()
    }

    pub fn active_metaserver_game_id(&self) -> u32 {
        self.active_metaserver_game_id
    }

    pub fn metaserver_user_id(&self) -> u32 {
        self.metaserver_user_id
    }

    pub fn metaserver_settings(&self) -> &MetaserverSettings {
        &self.metaserver_settings
    }

    pub fn disconnect_metaserver(&mut self) {
        self.active_metaserver_game_id = 0;
        self.metaserver_user_id = 0;
        self.score_reported_for_match = false;
        let _ = self.metaserver.send_request(MetaserverRequest::Disconnect);
    }

    pub fn metaserver_step(
        &mut self,
        mut game: Option<&mut crate::m3::net::M3NetWindow>,
    ) -> M3MenuStep {
        let mut combined = M3MenuStep::default();
        let incoming = self.metaserver.poll();
        for event in incoming {
            crate::metaserver::update_metaserver_user_id(&mut self.metaserver_user_id, &event);
            self.session.metaserver_event(event);
            combined.merge(self.pump_requests_with_game(game.as_deref_mut()));
        }
        let now_ms = self.now_ms();
        self.session
            .metaserver_action(MetaserverAction::Tick { now_ms });
        combined.merge(self.pump_requests_with_game(game));
        self.drain_metaserver_requests();
        combined
    }

    pub fn poll_metaserver_in_game(
        &mut self,
        game: Option<&mut crate::m3::net::M3NetWindow>,
    ) -> M3MenuStep {
        if !self.metaserver.is_active() && self.session.metaserver_screen().is_none() {
            return M3MenuStep::default();
        }
        self.metaserver_step(game)
    }

    pub fn drain_metaserver_requests(&mut self) {
        use crate::metaserver::{
            MetaserverDrainState, ShellMetaserverRequest, dispatch_common_metaserver_request,
            resolve_metaserver_settings_for_disk_save,
        };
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
                        log_prefix: "Myth III metaserver",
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
                        if let Some(path) = &self.metaserver_settings_path {
                            let result = if crate::settings::user_net_profile_path().as_deref()
                                == Some(path.as_path())
                            {
                                crate::settings::save_user_m3_metaserver_settings(
                                    &to_save,
                                    Some(&self.game_dir),
                                )
                            } else if crate::settings::is_net_profile_path(path) {
                                crate::settings::save_m3_metaserver_settings_to_profile(
                                    path,
                                    &to_save,
                                    Some(&self.game_dir),
                                )
                            } else {
                                crate::settings::save_m3_metaserver_settings(path, &to_save)
                            };
                            if let Err(err) = result {
                                tracing::warn!(
                                    "settings: Myth III metaserver settings were not saved: {err}"
                                );
                            }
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

    pub fn report_metaserver_game_started(
        &mut self,
        sim: &mandrake_m3_sim::M3Sim,
        net: &crate::m3::net::M3NetWindow,
    ) {
        self.score_reported_for_match = false;
        if self.session.active_game_is_metaserver() && net.play.is_host() {
            let teams = crate::m3::metaserver::m3_game_player_teams_from_sim(
                self.active_metaserver_game_id,
                sim,
                &net.play.header,
                &net.play.lobby_players,
            );
            self.session
                .metaserver_event(MetaserverSessionEvent::GamePlayerTeamsReady(teams));
            self.drain_metaserver_requests();
        }
    }

    pub fn report_metaserver_game_score(
        &mut self,
        sim: &mandrake_m3_sim::M3Sim,
        net: &crate::m3::net::M3NetWindow,
    ) {
        let game_id = self.active_metaserver_game_id;
        let user_id = self.metaserver_user_id;
        if crate::metaserver::report_metaserver_score_once(
            &mut self.session,
            &mut self.score_reported_for_match,
            net.play.is_host(),
            || {
                let dropped = net.play.dropped_slots();
                crate::m3::metaserver::m3_game_score_from_sim(
                    game_id,
                    user_id,
                    sim,
                    &net.play.header,
                    &net.play.lobby_players,
                    &dropped,
                )
            },
        ) {
            self.drain_metaserver_requests();
        }
    }

    pub fn metaserver_action(&mut self, action: MetaserverAction) -> M3MenuStep {
        crate::metaserver::note_metaserver_action_for_cli_override(
            &action,
            &mut self.cli_metaserver_host,
        );
        self.session.metaserver_action(action);
        let step = self.pump_requests();
        self.drain_metaserver_requests();
        step
    }

    pub fn reset_dialogs(&mut self) {
        self.dialogs.reset();
    }

    pub fn can_open_unit_trading(&self) -> bool {
        matches!(self.session.screen(), Screen::Playing { overlay: None })
    }

    pub fn is_net_loading(&self) -> bool {
        matches!(self.session.screen(), Screen::Loading(_))
    }

    pub fn has_overlay(&self) -> bool {
        matches!(
            self.session.screen(),
            Screen::Playing { overlay: Some(_) } | Screen::Restoring(_)
        )
    }

    pub(crate) fn is_compact_overlay(&self) -> bool {
        self.session.metaserver_screen().is_none()
            && matches!(
                self.session.screen(),
                Screen::Playing {
                    overlay: Some(Overlay::Paused(_) | Overlay::Hints(_) | Overlay::UnitTrading(_)),
                }
            )
    }

    pub(crate) fn is_unit_trading_overlay(&self) -> bool {
        matches!(
            self.session.screen(),
            Screen::Playing {
                overlay: Some(Overlay::UnitTrading(_)),
            }
        )
    }

    pub(crate) fn active_overlay_fit(&self, ui: UiScale) -> CanvasFit {
        if self.is_unit_trading_overlay() {
            let dialog_h = self
                .dialogs
                .stack()
                .find(mandrake_dialogs::m3::unit_trading::UNTR)
                .or_else(|| {
                    self.dialogs
                        .stack()
                        .find(mandrake_dialogs::m3::unit_trading::UNT8)
                })
                .or_else(|| {
                    self.dialogs
                        .stack()
                        .find(mandrake_dialogs::m3::unit_trading::UNT1)
                })
                .map_or(UNIT_TRADING_BASE_HEIGHT, |d| d.bounds().height());
            unit_trading_overlay_fit(ui, &self.hud_defs, dialog_h)
        } else {
            overlay_fit(ui)
        }
    }

    pub fn active_overlay_fit_scaled(
        &self,
        size: (u32, u32),
        zoom_percent: Option<u16>,
    ) -> CanvasFit {
        self.active_overlay_fit(ui_scale_for(size, zoom_percent))
    }

    pub fn top_bar_bottom_scaled(&self, size: (u32, u32), zoom_percent: Option<u16>) -> i32 {
        let ui = ui_scale_for(size, zoom_percent);
        let layout = crate::m3_hud::M3HudLayout::compute_for_ui(ui, &self.hud_defs, 1.0);
        ui.view_bars((layout.unit_set_bar.top, 0)).0
    }

    pub fn overlay_layer_dsts_scaled(
        &mut self,
        size: (u32, u32),
        zoom_percent: Option<u16>,
    ) -> Vec<[i32; 4]> {
        self.overlay_layer_dsts(ui_scale_for(size, zoom_percent))
    }

    #[cfg(all(test, feature = "slow-tests"))]
    pub(crate) fn hud_defs(&self) -> &crate::m3_hud::M3HudDialogDefs {
        &self.hud_defs
    }

    pub(crate) fn has_cursor(&self) -> bool {
        self.cursor.is_some()
    }

    pub(crate) fn record_cursor(&mut self, x: i32, y: i32) {
        self.last_cursor = Some((x, y));
        self.cursor_in_window = true;
    }

    pub(crate) fn clear_cursor(&mut self) {
        self.cursor_in_window = false;
    }

    pub(crate) fn overlay_layer_dsts(&mut self, ui: UiScale) -> Vec<[i32; 4]> {
        if !self.last_compact_overlay {
            return Vec::new();
        }
        let fit = self.active_overlay_fit(ui);
        match self.dialogs.picture(OVERLAY_CANVAS) {
            InterfacePicture::Layers { layers, .. } => layers
                .into_iter()
                .map(|l| scale_overlay_dst(l.dst, fit))
                .collect(),
            InterfacePicture::Menu(_) => Vec::new(),
        }
    }

    pub(crate) fn our_films_dir(&self) -> Option<&Path> {
        self.session.m3()?.our_films.as_deref()
    }

    pub(crate) fn our_saves_dir(&self) -> Option<&Path> {
        self.session.m3()?.our_saves.as_deref()
    }

    pub(crate) fn quicksave_name(&self) -> Vec<u8> {
        let folder = self
            .session
            .m3()
            .map(M3Game::save_folder)
            .unwrap_or_default();
        quicksave_name(&folder)
    }

    pub(crate) fn autosave_name(&self) -> Vec<u8> {
        let now = crate::clock::SystemTime::now()
            .duration_since(crate::clock::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        autosave_name(now, &LocalZone::system())
    }

    #[cfg(all(test, feature = "slow-tests"))]
    pub(crate) fn is_playing(&self) -> bool {
        matches!(self.session.screen(), Screen::Playing { .. })
    }

    pub(crate) fn clear_input(&mut self) {
        self.events.clear();
        self.wheel = WheelNotches::default();
        self.modifiers = ModifiersState::empty();
    }

    pub(crate) fn on_window_event(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let notches = self.wheel.push(*delta);
                let dir = if notches > 0 { 1 } else { -1 };
                for _ in 0..notches.unsigned_abs() {
                    self.events.push(UiEvent::Wheel(dir));
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                crate::app::shell_menu::key_events(
                    event.physical_key,
                    event.state == winit::event::ElementState::Pressed,
                    event.repeat,
                    event.text.as_deref(),
                    self.modifiers,
                    &mut self.events,
                );
            }
            WindowEvent::Focused(false) => {
                self.cursor_in_window = false;
                self.clear_input();
            }
            WindowEvent::CursorEntered { .. } => {
                self.cursor_in_window = true;
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_in_window = false;
            }
            other => {
                if let WindowEvent::CursorMoved { position, .. } = other {
                    self.last_cursor = Some((position.x.floor() as i32, position.y.floor() as i32));
                    self.cursor_in_window = true;
                }
                if let Some(ev) = crate::app::shell_menu::ui_event(other) {
                    self.events.push(ev);
                }
            }
        }
    }

    fn now_ms(&self) -> u64 {
        self.clock.elapsed().as_millis() as u64
    }

    fn update_menu_music(&mut self, now_ms: u64) {
        let tag = if self.session.metaserver_screen().is_some() {
            MenuScreenTag::SubMenu
        } else {
            MenuScreenTag::of(&self.session.screen())
        };
        if tag != self.last_screen {
            let prev = self.last_screen;
            self.last_screen = tag;
            match (prev, tag) {
                (MenuScreenTag::MainMenu, MenuScreenTag::SubMenu)
                | (MenuScreenTag::Playing, MenuScreenTag::Overlay) => {
                    self.sound.play_ui_sfx(M3_UI_SOUND_MENU_IN);
                }
                (MenuScreenTag::SubMenu, MenuScreenTag::MainMenu)
                | (MenuScreenTag::Overlay, MenuScreenTag::Playing) => {
                    self.sound.play_ui_sfx(M3_UI_SOUND_MENU_OUT);
                }
                _ => {}
            }
            if prev == MenuScreenTag::Postgame && tag != MenuScreenTag::Postgame {
                self.sound.stop();
            }
            if tag == MenuScreenTag::CampaignEnd && self.music_enabled {
                self.sound
                    .cue(SoundCue::Narration(M3_EPILOGUE_MUSIC), now_ms);
            }
        }

        if self.music_enabled
            && matches!(tag, MenuScreenTag::MainMenu | MenuScreenTag::SubMenu)
            && !self.sound.busy()
        {
            let track = M3_MENU_MUSIC_TRACKS[self.music_index % M3_MENU_MUSIC_TRACKS.len()];
            self.music_index = (self.music_index + 1) % M3_MENU_MUSIC_TRACKS.len();
            self.sound.cue(SoundCue::Music(track), now_ms);
        }
    }

    fn play_action_sfx(&mut self, action: &Action) {
        match action {
            Action::Cancel | Action::Quit | Action::QuitToMenu | Action::CloseHints => {
                self.sound.play_ui_sfx(M3_UI_SOUND_CANCEL);
            }
            Action::NewGame { .. }
            | Action::OpenFilms
            | Action::OpenSavedGames
            | Action::StartLevel
            | Action::ViewFilm
            | Action::OpenSave
            | Action::NextLevel
            | Action::RestartLevel
            | Action::Resume
            | Action::CloseReport => {
                self.sound.play_ui_sfx(M3_UI_SOUND_OK);
            }
            _ => {}
        }
    }

    fn pump_requests(&mut self) -> M3MenuStep {
        self.pump_requests_with_game(None)
    }

    pub(crate) fn pump_requests_with_game(
        &mut self,
        mut game: Option<&mut crate::m3::net::M3NetWindow>,
    ) -> M3MenuStep {
        #[cfg(target_arch = "wasm32")]
        self.net
            .set_bridge_base(self.metaserver.bridge_base().map(str::to_owned));
        let mut step = M3MenuStep::default();
        for _ in 0..16 {
            let requests = self.session.take_requests();
            if requests.is_empty() {
                break;
            }
            let mut followup = false;
            for request in requests {
                match request {
                    Request::SaveProgress(progress) => {
                        if let Some(file) = self.progress.as_ref() {
                            file.save(&progress);
                        }
                    }
                    Request::LoadGame(start) => {
                        step.launch = Some(launch_of(&start));
                    }
                    Request::Exit => {
                        step.launch = Some(M3Launch::Quit);
                    }
                    Request::SetPaused(paused) => {
                        step.paused = Some(paused);
                    }
                    Request::DropGame => {
                        step.drop_game = true;
                    }
                    Request::ListFilms => {
                        self.session.m3_list_films();
                        followup = true;
                    }
                    Request::ListSaves => {
                        self.session.m3_list_saves();
                        followup = true;
                    }
                    Request::SaveFilm { name } => {
                        let saved = self.session.m3().and_then(|m3| {
                            let ours = m3.our_films.as_deref()?;
                            let install = films_dir(&m3.game_dir);
                            match save_m3_last_film(ours, &install, &name.0) {
                                Ok(file) => {
                                    tracing::info!(
                                        "Myth III: saved film {}",
                                        String::from_utf8_lossy(&file)
                                    );
                                    Some(file)
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "Myth III: Save Film {} failed: {e}",
                                        name.to_plain_utf8()
                                    );
                                    None
                                }
                            }
                        });
                        self.session.game_event(GameEvent::FilmSaved(saved));
                        followup = true;
                    }
                    Request::DeleteFilm { file_name } => {
                        if let Some(ours) = self.session.m3().and_then(|m| m.our_films.as_deref())
                            && let Err(e) = delete_m3_file(ours, &file_name)
                        {
                            tracing::warn!(
                                "Myth III: Delete Film {} failed: {e}",
                                String::from_utf8_lossy(&file_name)
                            );
                        }
                    }
                    Request::RenameFilm { file_name, name } => {
                        let now = self
                            .session
                            .m3()
                            .and_then(|m3| {
                                let ours = m3.our_films.as_deref()?;
                                let existing = m3.film_folder().file_names;
                                match rename_m3_film(ours, &file_name, &name.0, &existing) {
                                    Ok(renamed) => Some(renamed),
                                    Err(e) => {
                                        tracing::warn!(
                                            "Myth III: Rename Film {} failed: {e}",
                                            String::from_utf8_lossy(&file_name)
                                        );
                                        None
                                    }
                                }
                            })
                            .unwrap_or(file_name);
                        self.session.game_event(GameEvent::FilmRenamed(now));
                        followup = true;
                    }
                    Request::DeleteSave { file_name } => {
                        if let Some(ours) = self.session.m3().and_then(|m| m.our_saves.as_deref())
                            && let Err(e) = delete_m3_file(ours, &file_name)
                        {
                            tracing::warn!(
                                "Myth III: Delete Save {} failed: {e}",
                                String::from_utf8_lossy(&file_name)
                            );
                        }
                    }
                    Request::TakeSnapshot => {
                        self.prompt_snapshot = None;
                        step.take_snapshot = true;
                    }
                    Request::SaveGame { name } => {
                        step.save_game.push(M3SaveRequest::Named(name.0));
                    }
                    Request::Autosave => {
                        step.save_game.push(M3SaveRequest::Autosave);
                    }
                    Request::Quicksave => {
                        step.save_game.push(M3SaveRequest::Quicksave);
                    }
                    Request::BeginPlay => {}
                    req @ (Request::SaveNetPlayer(_)
                    | Request::Net(_)
                    | Request::NetChatTo(..)
                    | Request::DescribeNetGame(_)) => {
                        if let Request::SaveNetPlayer(ref settings) = req {
                            self.dialogs.set_metaserver_host_port(settings.port);
                            self.dialogs.set_metaserver_game_name(
                                crate::m3::metaserver::default_m3_game_name(settings),
                            );
                        }
                        let on_metaserver = self.session.active_game_is_metaserver();
                        let events = self.net.perform(req, game.as_deref_mut(), on_metaserver);
                        if !events.is_empty() {
                            followup = true;
                            for event in events {
                                self.session.game_event(GameEvent::Net(event));
                            }
                        }
                    }
                    other => {
                        tracing::debug!(?other, "Myth III menus: unhandled request");
                    }
                }
            }
            if !followup {
                break;
            }
        }
        step
    }

    pub(crate) fn feed_net_events(
        &mut self,
        events: Vec<mandrake_session::net::NetEvent>,
        game: Option<&mut crate::m3::net::M3NetWindow>,
    ) -> M3MenuStep {
        for event in events {
            self.session.game_event(GameEvent::Net(event));
        }
        self.pump_requests_with_game(game)
    }

    pub(crate) fn step(&mut self, ui: UiScale) -> M3MenuStep {
        self.step_with_game(ui, None)
    }

    pub fn step_headless(&mut self, size: (u32, u32)) -> M3MenuStep {
        self.step_headless_with_game(size, None)
    }

    pub fn step_headless_with_game(
        &mut self,
        size: (u32, u32),
        game: Option<&mut crate::m3::net::M3NetWindow>,
    ) -> M3MenuStep {
        self.step_headless_scaled(size, None, game)
    }

    pub fn step_headless_scaled(
        &mut self,
        size: (u32, u32),
        zoom_percent: Option<u16>,
        game: Option<&mut crate::m3::net::M3NetWindow>,
    ) -> M3MenuStep {
        self.step_with_game(ui_scale_for(size, zoom_percent), game)
    }

    pub fn feed_net_events_headless(
        &mut self,
        events: Vec<mandrake_session::net::NetEvent>,
        game: Option<&mut crate::m3::net::M3NetWindow>,
    ) -> M3MenuStep {
        self.feed_net_events(events, game)
    }

    pub fn notify_loaded_headless(&mut self) -> M3MenuStep {
        self.notify_loaded()
    }

    pub fn notify_map_over_headless(
        &mut self,
        report: PostgameReport,
        veterans: Vec<M3MonsterInitializer>,
    ) -> M3MenuStep {
        self.notify_map_over(report, veterans)
    }

    pub(crate) fn step_with_game(
        &mut self,
        ui: UiScale,
        game: Option<&mut crate::m3::net::M3NetWindow>,
    ) -> M3MenuStep {
        self.step_with_game_and_sim(ui, game, None)
    }

    pub(crate) fn step_with_game_and_sim(
        &mut self,
        ui: UiScale,
        mut game: Option<&mut crate::m3::net::M3NetWindow>,
        sim: Option<&mandrake_m3_sim::M3Sim>,
    ) -> M3MenuStep {
        if let Some(launch) = self.pending_launch.take() {
            return M3MenuStep {
                launch: Some(launch),
                ..M3MenuStep::default()
            };
        }
        let mut combined = M3MenuStep::default();
        if game.is_none() {
            self.net.step(&mut self.session);
            if let Some(connect_action) = self.pending_metaserver_startup.take() {
                self.session.act(Action::Multiplayer);
                if let Some(action) = connect_action {
                    self.session.metaserver_action(action);
                }
            }
            let net_step = self.pump_requests_with_game(None);
            self.drain_metaserver_requests();
            let has_launch = net_step.launch.is_some();
            combined.merge(net_step);
            if has_launch {
                self.sound.stop();
                return combined;
            }
        }
        let meta_step = self.metaserver_step(game.as_deref_mut());
        let meta_has_launch = meta_step.launch.is_some();
        combined.merge(meta_step);
        if meta_has_launch {
            self.sound.stop();
            return combined;
        }
        self.dialogs.set_metaserver_host_port(self.net.host_port());
        let now_ms = self.now_ms();
        self.sound.update(now_ms);
        self.update_menu_music(now_ms);

        let compact = self.is_compact_overlay();
        let mut events = std::mem::take(&mut self.events);
        let size = if compact {
            let fit = self.active_overlay_fit(ui);
            if self.last_overlay_fit != Some(fit)
                && !events
                    .iter()
                    .any(|e| matches!(e, UiEvent::PointerMoved { .. }))
                && let Some((cx, cy)) = self.last_cursor
            {
                events.insert(0, UiEvent::PointerMoved { x: cx, y: cy });
            }
            for event in &mut events {
                if let UiEvent::PointerMoved { x, y } = event {
                    (*x, *y) = fit.to_canvas(*x, *y);
                }
            }
            self.last_overlay_fit = Some(fit);
            OVERLAY_CANVAS
        } else {
            self.last_overlay_fit = None;
            ui.window
        };
        self.last_compact_overlay = compact;

        let input = FrameInput {
            events: &events,
            now_ms,
            size,
            shift_held: self.modifiers.shift_key(),
            ctrl_held: self.modifiers.control_key(),
            sound_busy: self.sound.busy(),
        };
        let out = {
            let screen = self.session.screen();
            let metaserver_screen = self.session.metaserver_screen();
            self.dialogs
                .frame_with_metaserver(&screen, metaserver_screen.as_ref(), &input)
        };
        for cue in out.sounds {
            self.sound.cue(cue, now_ms);
        }
        for url in out.clicked_urls {
            if let Err(err) = crate::metaserver::open_url(&url) {
                tracing::warn!("Myth III metaserver: {err}");
            }
        }
        for action in out.metaserver_actions {
            crate::metaserver::note_metaserver_action_for_cli_override(
                &action,
                &mut self.cli_metaserver_host,
            );
            self.session.metaserver_action(action);
            let step = self.pump_requests_with_game(game.as_deref_mut());
            self.drain_metaserver_requests();
            let has_launch = step.launch.is_some();
            combined.merge(step);
            if has_launch {
                self.sound.stop();
                return combined;
            }
        }
        self.drain_metaserver_requests();

        for action in out.actions {
            if action == Action::QuitToMenu
                && let (Some(sim), Some(net)) = (sim, game.as_deref())
            {
                self.report_metaserver_game_score(sim, net);
            }
            self.play_action_sfx(&action);
            self.session.act(action);
            let step = self.pump_requests_with_game(game.as_deref_mut());
            self.drain_metaserver_requests();
            let has_launch = step.launch.is_some();
            combined.merge(step);
            if has_launch {
                self.sound.stop();
                break;
            }
        }
        self.drain_metaserver_requests();
        self.update_menu_music(now_ms);
        combined
    }

    pub(crate) fn draw(&mut self, frame: &mut InterfaceFrame<'_>, ui: UiScale, clear_black: bool) {
        if clear_black {
            crate::app::shell::clear_target(
                frame.encoder,
                frame.target,
                wgpu::Color::BLACK,
                "m3 menu clear",
            );
        }
        let compact_fit = self
            .last_compact_overlay
            .then(|| self.active_overlay_fit(ui));
        let presenter = self
            .presenter
            .get_or_insert_with(|| InterfacePresenter::new(frame));
        let picture = if let Some(fit) = compact_fit {
            match self.dialogs.picture(OVERLAY_CANVAS) {
                InterfacePicture::Layers {
                    mut layers,
                    revision,
                } => {
                    for layer in &mut layers {
                        layer.dst = scale_overlay_dst(layer.dst, fit);
                    }
                    InterfacePicture::Layers { layers, revision }
                }
                other => other,
            }
        } else {
            self.dialogs.picture(frame.size)
        };
        presenter.draw(frame, picture, self.menu_filter);
        if self.cursor_in_window
            && let Some(at) = self.last_cursor
            && let Some(cursor) = self.cursor.as_mut()
        {
            cursor.draw(
                frame.device,
                frame.queue,
                frame.format,
                frame.encoder,
                frame.target,
                &ui,
                at,
                self.menu_filter,
            );
        }
    }

    pub(crate) fn release_gpu(&mut self) {
        self.presenter = None;
        if let Some(cursor) = &mut self.cursor {
            cursor.release_gpu();
        }
    }

    pub(crate) fn stop_sound(&mut self) {
        self.sound.stop();
    }

    pub(crate) fn notify_loaded(&mut self) -> M3MenuStep {
        self.session.game_event(GameEvent::Loaded);
        let step = self.pump_requests();
        self.drain_metaserver_requests();
        step
    }

    pub(crate) fn notify_load_failed(&mut self, err: String) -> M3MenuStep {
        tracing::error!("Myth III: level load failed: {err}");
        #[cfg(not(target_arch = "wasm32"))]
        let message = err.clone();
        self.session.game_event(GameEvent::LoadFailed(err));
        let step = self.pump_requests();
        self.drain_metaserver_requests();
        #[cfg(not(target_arch = "wasm32"))]
        if self.allow_native_dialogs {
            crate::folder_picker::show_error_dialog("Failed to load level", &message);
        }
        step
    }

    pub(crate) fn notify_map_over(
        &mut self,
        report: PostgameReport,
        veterans: Vec<M3MonsterInitializer>,
    ) -> M3MenuStep {
        self.session.game_event(GameEvent::MapOver {
            report,
            veterans: veterans.into_iter().map(Into::into).collect(),
        });
        let step = self.pump_requests();
        self.drain_metaserver_requests();
        step
    }

    pub(crate) fn open_pause(&mut self) -> M3MenuStep {
        self.session.act(Action::OpenPause);
        self.pump_requests()
    }

    pub(crate) fn open_hints(&mut self) -> M3MenuStep {
        self.session.act(Action::OpenHints);
        self.pump_requests()
    }

    pub(crate) fn quicksave(&mut self) -> M3MenuStep {
        self.session.act(Action::Quicksave);
        self.pump_requests()
    }

    pub(crate) fn notify_restoring(&mut self, ticks: u32) -> M3MenuStep {
        self.session.game_event(GameEvent::Restoring { ticks });
        self.pump_requests()
    }

    pub(crate) fn notify_snapshot(&mut self, snapshot: Snapshot) -> M3MenuStep {
        self.prompt_snapshot = Some(snapshot.clone());
        self.session.game_event(GameEvent::Snapshot(snapshot));
        self.pump_requests()
    }

    pub(crate) fn take_prompt_snapshot(&mut self) -> Option<Snapshot> {
        self.prompt_snapshot.take()
    }

    pub(crate) fn notify_game_saved(&mut self, saved: Option<SaveFile>) -> M3MenuStep {
        self.session.game_event(GameEvent::GameSaved(saved));
        self.pump_requests()
    }

    pub fn act(&mut self, action: Action) -> M3MenuStep {
        self.session.act(action);
        let step = self.pump_requests();
        self.drain_metaserver_requests();
        step
    }

    pub fn push_ui_event(&mut self, event: UiEvent) {
        self.events.push(event);
    }
}

pub(crate) fn current_m3_timestamp() -> String {
    let now = crate::clock::SystemTime::now()
        .duration_since(crate::clock::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    date_string(now, &LocalZone::system())
}

fn validate_single_file_name(file_name: &[u8]) -> std::io::Result<String> {
    let name = String::from_utf8_lossy(file_name).into_owned();
    if name.is_empty() || name.contains(['/', '\\', '\0']) || name == "." || name == ".." {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid file name: {name:?}"),
        ));
    }
    Ok(name)
}

fn atomic_write(dir: &Path, file_name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let target = dir.join(file_name);
    let tmp = dir.join(format!("{file_name}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &target)?;
    Ok(target)
}

fn retag_m3_header(file: &mut [u8], tag_name: &[u8], tag_id: Option<FourCC>) {
    let name_slot = &mut file[4..36];
    name_slot.fill(0);
    let len = tag_name.len().min(31);
    name_slot[..len].copy_from_slice(&tag_name[..len]);
    if let Some(id) = tag_id {
        file[40..44].copy_from_slice(&id.0);
    }
}

fn read_bounded_film(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("film exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

fn read_m3_film_subgroup_prefix(path: &Path) -> Option<(Vec<u8>, FourCC)> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut tag = [0u8; M3RecordingHeader::TAG_HEADER_SIZE];
    file.read_exact(&mut tag).ok()?;
    let is_tag = (tag[36..40] == M3RecordingHeader::TAG_TYPE.0
        || tag[36..40] == M3RecordingHeader::SAVE_TAG_TYPE.0)
        && tag[60..64] == M3RecordingHeader::SIGNATURE.0;
    if !is_tag {
        return None;
    }
    let data_offset = u64::from(u32::from_be_bytes([tag[44], tag[45], tag[46], tag[47]]))
        .max(M3RecordingHeader::TAG_HEADER_SIZE as u64);
    file.seek(SeekFrom::Start(data_offset)).ok()?;
    let mut body = [0u8; 0x1c];
    file.read_exact(&mut body).ok()?;
    let version = u16::from_be_bytes([body[0], body[1]]);
    let thumb_off = u32::from_be_bytes([body[0x0c], body[0x0d], body[0x0e], body[0x0f]]) as usize;
    let thumb_sz = u32::from_be_bytes([body[0x10], body[0x11], body[0x12], body[0x13]]) as usize;
    if version != 3 || thumb_off != M3RecordingHeader::FIXED_HEADER_SIZE || thumb_sz < 320 * 240 * 4
    {
        return None;
    }
    let name_end = tag[4..36].iter().position(|&b| b == 0).unwrap_or(32);
    let id = FourCC([tag[40], tag[41], tag[42], tag[43]]);
    Some((tag[4..4 + name_end].to_vec(), id))
}

fn scan_taken_subgroups(dir: &Path) -> Vec<(Vec<u8>, FourCC)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Some(found) = read_m3_film_subgroup_prefix(&path) {
            out.push(found);
        }
    }
    out
}

pub(crate) fn write_m3_last_recording(dir: &Path, rec: &M3Recording) -> std::io::Result<PathBuf> {
    let bytes = rec
        .to_bytes()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let name = String::from_utf8_lossy(M3_LAST_RECORDING_FILE);
    atomic_write(dir, &name, &bytes)
}

pub(crate) fn save_m3_last_film(
    ours: &Path,
    install_films: &Path,
    name: &[u8],
) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind};
    let (tag_name, file_name, _) = mandrake_rec::writer::save_names(name)
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "empty film name"))?;
    if file_name.eq_ignore_ascii_case(M3_LAST_RECORDING_FILE) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "cannot overwrite Last Recording",
        ));
    }
    let last_name = String::from_utf8_lossy(M3_LAST_RECORDING_FILE);
    let src = if ours.join(last_name.as_ref()).is_file() {
        ours.join(last_name.as_ref())
    } else {
        install_films.join(last_name.as_ref())
    };
    let mut bytes = read_bounded_film(&src, MAX_FILM_BYTES)?;
    if !M3RecordingHeader::is_m3_film(&bytes) {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "Last Recording is not a valid Myth III film",
        ));
    }
    let existing = scan_taken_subgroups(ours);
    let taken: Vec<FourCC> = existing.iter().map(|(_, id)| *id).collect();
    let id = existing
        .iter()
        .find(|(n, _)| n == &tag_name)
        .map(|(_, id)| *id)
        .unwrap_or_else(|| mandrake_rec::writer::subgroup_for_name(&tag_name, &taken));
    retag_m3_header(&mut bytes, &tag_name, Some(id));
    let file_str = validate_single_file_name(&file_name)?;
    atomic_write(ours, &file_str, &bytes)?;
    Ok(file_name)
}

pub(crate) fn delete_m3_file(dir: &Path, file_name: &[u8]) -> std::io::Result<()> {
    let name = validate_single_file_name(file_name)?;
    std::fs::remove_file(dir.join(name))
}

pub(crate) fn rename_m3_film(
    ours: &Path,
    file_name: &[u8],
    new_name: &[u8],
    existing: &[Vec<u8>],
) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind};
    let old_name = validate_single_file_name(file_name)?;
    let (tag_name, new_file, _) = mandrake_rec::writer::save_names(new_name)
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "empty film name"))?;
    let same = new_file == file_name;
    if !same
        && (new_file.eq_ignore_ascii_case(M3_LAST_RECORDING_FILE)
            || existing.iter().any(|f| f.eq_ignore_ascii_case(&new_file)))
    {
        return Ok(file_name.to_vec());
    }
    let old_path = ours.join(&old_name);
    let mut bytes = read_bounded_film(&old_path, MAX_FILM_BYTES)?;
    if !M3RecordingHeader::is_m3_film(&bytes) {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "not a valid Myth III film",
        ));
    }
    retag_m3_header(&mut bytes, &tag_name, None);
    let new_str = validate_single_file_name(&new_file)?;
    atomic_write(ours, &new_str, &bytes)?;
    if !same {
        let _ = std::fs::remove_file(&old_path);
    }
    Ok(new_file)
}

pub(crate) fn write_m3_save_file(
    ours: &Path,
    archive: &TagArchive,
    name: &[u8],
    rec: &mut M3Recording,
) -> std::io::Result<SaveFile> {
    use std::io::{Error, ErrorKind};
    let (tag_name, file_name, _) = mandrake_rec::writer::save_names(name)
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "empty save name"))?;
    let existing = scan_taken_subgroups(ours);
    let taken: Vec<FourCC> = existing.iter().map(|(_, id)| *id).collect();
    let id = existing
        .iter()
        .find(|(n, _)| n == &tag_name)
        .map(|(_, id)| *id)
        .unwrap_or_else(|| mandrake_rec::writer::subgroup_for_name(&tag_name, &taken));

    rec.header.name = String::from_utf8_lossy(&tag_name).into_owned();
    rec.header.tag_type = M3RecordingHeader::SAVE_TAG_TYPE;
    rec.header.tag_id = id;
    rec.header.version = 3;
    rec.header.sub_version = 1;
    if rec.header.timestamp.is_empty() {
        rec.header.timestamp = current_m3_timestamp();
    }

    let bytes = rec
        .to_bytes()
        .map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let file_str = validate_single_file_name(&file_name)?;
    let path = atomic_write(ours, &file_str, &bytes)?;

    let modified = crate::clock::SystemTime::now()
        .duration_since(crate::clock::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let snapshot = rec.header.thumbnail.as_ref().map(|t| Snapshot {
        width: u32::from(t.width),
        height: u32::from(t.height),
        rgba: t.to_rgba(),
    });
    let mut game = FilmGame {
        mode: rec.header.mode,
        game_type: rec.header.game_type,
        options: rec.header.game_options_flags,
        time_limit: rec.header.time_limit as i32,
        mesh: rec.header.mesh_tag_id,
        difficulty: rec.header.difficulty,
        planning_time: rec.header.planning_time as i32,
        ..FilmGame::default()
    };
    look_up_film(archive, &mut game);

    Ok(SaveFile {
        path,
        name: Text(tag_name),
        modified,
        date: Text(rec.header.timestamp.as_bytes().to_vec()),
        game,
        end_tick: rec.header.end_tick,
        veterans: rec
            .header
            .monster_initializers
            .iter()
            .cloned()
            .map(Into::into)
            .collect(),
        snapshot,
        subgroup: id,
    })
}

pub(crate) fn m3_monster_display_name(
    archive: &TagArchive,
    monster_tag: FourCC,
    unit_tag: FourCC,
    count: u32,
) -> Vec<u8> {
    let mons_tag = if monster_tag.0 != [0; 4] {
        monster_tag
    } else {
        archive
            .find_tag_by_id(FourCC(*b"unit"), unit_tag)
            .and_then(|e| archive.get_tag_data(e).ok())
            .and_then(|raw| mandrake_tag::m3::M3UnitTag::from_bytes(&raw).ok())
            .map(|u| u.monster_tag)
            .unwrap_or(unit_tag)
    };

    if let Some(entry) = archive.find_tag_by_id(FourCC(*b"mons"), mons_tag) {
        if let Ok(raw) = archive.get_tag_data(entry)
            && let Some(b) = raw.get(0x1a8..0x1ac)
        {
            let stli_id = FourCC([b[0], b[1], b[2], b[3]]);
            if stli_id.0 != [0; 4] && stli_id.0 != [0xff; 4] {
                let lines = m3_string_lines(archive, stli_id);
                let idx = usize::from(count != 1);
                if let Some(name) = lines
                    .get(idx)
                    .or_else(|| lines.first())
                    .filter(|s| !s.is_empty())
                {
                    return name.clone();
                }
            }
        }
        return entry.name.as_bytes().to_vec();
    }

    archive
        .find_tag_by_id(FourCC(*b"unit"), unit_tag)
        .map_or_else(
            || unit_tag.as_str().as_bytes().to_vec(),
            |e| e.name.as_bytes().to_vec(),
        )
}

pub(crate) fn epilogue_page_from_carnage(
    archive: &TagArchive,
    mesh_id: FourCC,
    difficulty: i16,
    report: &M3CarnageReport,
) -> EpiloguePage {
    const MAX_TABLE_ROWS: usize = 4;

    let map_name = level_header(archive, mesh_id)
        .map(|h| level_name(archive, mesh_id, &h))
        .unwrap_or_else(|| mesh_id.as_str().as_bytes().to_vec());
    let diff_name = m3_string(archive, FourCC(*b"indl"), difficulty.clamp(0, 4) as usize)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| b"Mighty".to_vec());
    let mut title = map_name;
    title.extend_from_slice(b" (");
    title.extend_from_slice(&diff_name);
    title.push(b')');

    let labels = m3_string_lines(archive, FourCC(*b"in03"));
    let label = |idx: usize, fallback: &[u8]| -> Text {
        Text(
            labels
                .get(idx)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| fallback.to_vec()),
        )
    };

    let mut sections = Vec::new();
    let total_survivors: u32 = report
        .units
        .iter()
        .filter(|u| {
            u.team_index == 0 && u.alive && u.player_owned && !matches!(u.monster_class, 5 | 6)
        })
        .count() as u32;

    struct FriendlyTally {
        alive: u32,
        dmg: u32,
        kills: u32,
        losses: u32,
        class_6: bool,
        unit_tag: FourCC,
    }

    let mut by_mons: BTreeMap<FourCC, FriendlyTally> = BTreeMap::new();
    for u in report
        .units
        .iter()
        .filter(|u| u.team_index == 0 && u.player_owned && !u.hidden_in_report)
    {
        let key = if u.monster_tag.0 != [0; 4] {
            u.monster_tag
        } else {
            u.unit_tag
        };
        let entry = by_mons.entry(key).or_insert(FriendlyTally {
            alive: 0,
            dmg: 0,
            kills: 0,
            losses: 0,
            class_6: u.monster_class == 6,
            unit_tag: u.unit_tag,
        });
        if u.alive {
            entry.alive += 1;
        } else {
            entry.losses += 1;
        }
        entry.dmg = entry.dmg.saturating_add(u.damage_dealt);
        entry.kills = entry.kills.saturating_add(u.kills);
        entry.class_6 = u.monster_class == 6;
    }

    let total_friendly_damage: u32 = by_mons.values().map(|v| v.dmg).sum();
    let mut sorted_friendly: Vec<(FourCC, FriendlyTally)> = by_mons
        .into_iter()
        .filter(|(_, tally)| !tally.class_6)
        .collect();
    if !sorted_friendly.is_empty() {
        let heading_text = if total_survivors == 1 {
            "1 Survivor".to_owned()
        } else {
            format!("{total_survivors} Survivors")
        };
        sorted_friendly.sort_by(|a, b| b.1.dmg.cmp(&a.1.dmg).then_with(|| a.0.0.cmp(&b.0.0)));
        sorted_friendly.truncate(MAX_TABLE_ROWS);
        let rows = sorted_friendly
            .into_iter()
            .map(|(mons_tag, tally)| {
                let total = tally.alive.saturating_add(tally.losses);
                let unit_name = m3_monster_display_name(archive, mons_tag, tally.unit_tag, total);
                let pct = if total_friendly_damage > 0 {
                    (f64::from(tally.dmg) * 100.0) / f64::from(total_friendly_damage)
                } else {
                    0.0
                };
                vec![
                    Text(unit_name),
                    Text(format!("{pct:.1}%").into_bytes()),
                    Text(tally.kills.to_string().into_bytes()),
                    Text(format!("{}/{total}", tally.losses).into_bytes()),
                ]
            })
            .collect();
        sections.push(ReportSection {
            kind: SectionKind::Survivors,
            heading: Text(heading_text.into_bytes()),
            columns: vec![
                label(2, b"Unit"),
                label(3, b"Damage Inflicted"),
                label(4, b"Kills"),
                label(5, b"Casualties"),
            ],
            rows,
        });
    }

    struct EnemyTally {
        dead: u32,
        total: u32,
        unit_tag: FourCC,
    }

    let mut enemy_by_mons: BTreeMap<FourCC, EnemyTally> = BTreeMap::new();
    for u in report
        .units
        .iter()
        .filter(|u| u.team_index != 0 && u.player_owned && !u.hidden_in_report)
    {
        let key = if u.monster_tag.0 != [0; 4] {
            u.monster_tag
        } else {
            u.unit_tag
        };
        let entry = enemy_by_mons.entry(key).or_insert(EnemyTally {
            dead: 0,
            total: 0,
            unit_tag: u.unit_tag,
        });
        entry.total += 1;
        if !u.alive {
            entry.dead += 1;
        }
    }
    let mut sorted_enemies: Vec<(FourCC, EnemyTally)> = enemy_by_mons
        .into_iter()
        .filter(|(_, tally)| tally.dead > 0)
        .collect();
    let total_enemy_dead: u32 = sorted_enemies.iter().map(|(_, t)| t.dead).sum();
    if total_enemy_dead > 0 {
        sorted_enemies.sort_by(|a, b| b.1.dead.cmp(&a.1.dead).then_with(|| a.0.0.cmp(&b.0.0)));
        sorted_enemies.truncate(MAX_TABLE_ROWS);
        let rows = sorted_enemies
            .into_iter()
            .map(|(mons_tag, tally)| {
                let unit_name =
                    m3_monster_display_name(archive, mons_tag, tally.unit_tag, tally.total);
                vec![Text(unit_name), Text(tally.dead.to_string().into_bytes())]
            })
            .collect();
        sections.push(ReportSection {
            kind: SectionKind::Kills,
            heading: Text(format!("{total_enemy_dead} Kills").into_bytes()),
            columns: vec![label(7, b"Unit"), label(8, b"Dead")],
            rows,
        });
    }

    let team0 = report.teams.iter().find(|t| t.team_index == 0);
    let dmg_dealt = team0.map_or(0, |t| t.damage_dealt);
    let dmg_taken = team0.map_or(0, |t| t.damage_taken);
    let kills = team0.map_or(0, |t| t.kills);
    let casualties = team0.map_or(0, |t| t.casualties);

    let dmg_heading = if dmg_taken == 0 {
        label(21, b"No Damage Taken")
    } else {
        Text(format!("Damage Ratio {:.2}:1", dmg_dealt as f64 / dmg_taken as f64).into_bytes())
    };
    sections.push(ReportSection {
        kind: SectionKind::DamageRatio,
        heading: dmg_heading,
        columns: Vec::new(),
        rows: Vec::new(),
    });

    let (kill_heading, no_casualties) = if casualties == 0 {
        (label(22, b"No Casualties!"), true)
    } else {
        (
            Text(format!("Kill Ratio {:.2}:1", kills as f64 / casualties as f64).into_bytes()),
            false,
        )
    };
    sections.push(ReportSection {
        kind: SectionKind::KillRatio { no_casualties },
        heading: kill_heading,
        columns: Vec::new(),
        rows: Vec::new(),
    });

    EpiloguePage {
        title: Text(title),
        sections,
    }
}

fn default_m3_team_color(team: i16) -> [u16; 3] {
    match team {
        0 => [0xffff, 0xffff, 0xffff],
        1 => [0x4000, 0x4000, 0x4000],
        2 => [0x4000, 0x0000, 0x0000],
        _ => [0x8000, 0x8000, 0x8000],
    }
}

fn resolve_player_color(color: [u16; 3], team: i16) -> [u16; 3] {
    if color == [0, 0, 0] {
        default_m3_team_color(team)
    } else {
        color
    }
}

pub fn film_pages_from_sim(sim: &mandrake_m3_sim::M3Sim) -> FilmPages {
    let header = &sim.data.film.header;
    let report = sim.carnage_report();
    let stats = &sim.statistics;
    let game_type = header.game_type;
    let rank_columns = mandrake_m3_sim::m3_ranking_columns(game_type);

    struct PlayerEntry {
        name: String,
        team: i16,
        primary: [u16; 3],
        secondary: [u16; 3],
    }

    let mut players: Vec<PlayerEntry> = if sim.is_network_game() {
        header
            .players
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.is_observer() && !p.is_computer() && !p.name.is_empty())
            .filter_map(|(slot, p)| {
                let team = sim.mp_state.player_team(slot as i16);
                (team >= 0).then(|| PlayerEntry {
                    name: p.name.clone(),
                    team,
                    primary: resolve_player_color(p.primary_color, team),
                    secondary: resolve_player_color(p.secondary_color, team),
                })
            })
            .collect()
    } else {
        header
            .players
            .iter()
            .filter(|p| p.field_02 == 0 && p.team >= 0 && !p.name.is_empty())
            .map(|p| PlayerEntry {
                name: p.name.clone(),
                team: p.team,
                primary: resolve_player_color(p.primary_color, p.team),
                secondary: resolve_player_color(p.secondary_color, p.team),
            })
            .collect()
    };

    if players.is_empty() {
        let active_teams: Vec<i16> = report.teams.iter().map(|t| t.team_index).collect();
        let fallback_players: Vec<_> = header
            .players
            .iter()
            .filter(|p| p.field_02 == 0 && !p.name.is_empty())
            .collect();
        if !fallback_players.is_empty() {
            for (idx, p) in fallback_players.into_iter().enumerate() {
                let team = active_teams.get(idx).copied().unwrap_or(idx as i16);
                players.push(PlayerEntry {
                    name: p.name.clone(),
                    team,
                    primary: resolve_player_color(p.primary_color, team),
                    secondary: resolve_player_color(p.secondary_color, team),
                });
            }
        } else {
            let team = active_teams.first().copied().unwrap_or(0);
            players.push(PlayerEntry {
                name: "Light".to_owned(),
                team,
                primary: default_m3_team_color(team),
                secondary: default_m3_team_color(team),
            });
        }
    }

    let mut team_order: Vec<i16> = Vec::new();
    for p in &players {
        if !team_order.contains(&p.team) {
            team_order.push(p.team);
        }
    }

    let team_metrics = |team: i16| -> (u32, u32, i32, u32) {
        let survivors = sim.non_ambient_survivors(team);
        let row = report.teams.iter().find(|t| t.team_index == team);
        let kills = row.map_or(0, |t| t.kills);
        let losses = row.map_or(0, |t| t.casualties);
        let net_dmg = stats.team_net_damage(team);
        (survivors, kills, net_dmg, losses)
    };

    let victory = report
        .outcome
        .is_some_and(|o| o.kind == mandrake_m3_sim::M3GameOutcomeKind::Victory);
    let winning_team = if sim.is_network_game() {
        sim.mp_state.winning_team
    } else if victory {
        Some(0)
    } else {
        None
    };
    team_order.sort_by(|&a, &b| {
        let a_win = winning_team == Some(a);
        let b_win = winning_team == Some(b);
        let (sa, ka, da, _) = team_metrics(a);
        let (sb, kb, db, _) = team_metrics(b);
        b_win
            .cmp(&a_win)
            .then_with(|| kb.cmp(&ka))
            .then_with(|| db.cmp(&da))
            .then_with(|| sb.cmp(&sa))
            .then_with(|| a.cmp(&b))
    });

    let mut rank = Vec::new();
    let mut perm_rows = Vec::new();

    for (team_rank, &team) in team_order.iter().enumerate() {
        let members: Vec<&PlayerEntry> = players.iter().filter(|p| p.team == team).collect();
        if members.is_empty() {
            continue;
        }
        let (survivors, kills, net_dmg, losses) = team_metrics(team);
        let dmg_display = mandrake_m3_sim::format_m3_damage(net_dmg);
        let first_cell = match game_type {
            0 => dmg_display.to_string(),
            _ => String::new(),
        };
        let in_team = members.len() > 1;
        if in_team {
            let lead = members[0];
            let cells = (0u8..8)
                .map(|bit| {
                    if rank_columns & (1 << bit) == 0 {
                        return Text::default();
                    }
                    match bit {
                        0 => Text::from_plain_utf8(&first_cell),
                        1 => Text::from_plain_utf8(&lead.name),
                        4 => Text::from_plain_utf8(&survivors.to_string()),
                        5 => Text::from_plain_utf8(&kills.to_string()),
                        6 => Text::from_plain_utf8(&dmg_display.to_string()),
                        7 => Text::from_plain_utf8(&losses.to_string()),
                        _ => Text::default(),
                    }
                })
                .collect();
            rank.push(RankRow {
                color: lead.primary,
                team: true,
                in_team: false,
                cells,
            });
        }
        let place = if team_order.len() == 1
            && report
                .outcome
                .is_some_and(|o| o.kind == mandrake_m3_sim::M3GameOutcomeKind::Defeat)
        {
            1usize
        } else {
            team_rank
        };
        let points = 0x10000i32 / (place as i32 + 1);
        let score = points as f32 * 1.525_878_9e-5;
        let mut places = [0u16; 3];
        if place < 3 {
            places[place] = 1;
        }
        for p in members {
            let cells = (0u8..8)
                .map(|bit| {
                    if rank_columns & (1 << bit) == 0 {
                        return Text::default();
                    }
                    match bit {
                        0 => Text::from_plain_utf8(&first_cell),
                        1 => Text::from_plain_utf8(&p.name),
                        4 => Text::from_plain_utf8(&survivors.to_string()),
                        5 => Text::from_plain_utf8(&kills.to_string()),
                        6 => Text::from_plain_utf8(&dmg_display.to_string()),
                        7 => Text::from_plain_utf8(&losses.to_string()),
                        _ => Text::default(),
                    }
                })
                .collect();
            rank.push(RankRow {
                color: if in_team { p.secondary } else { p.primary },
                team: false,
                in_team,
                cells,
            });

            perm_rows.push(RankRow {
                color: p.primary,
                team: false,
                in_team: false,
                cells: vec![
                    Text::from_plain_utf8(&format!("{score:2.2}")),
                    Text::from_plain_utf8(&p.name),
                    Text::from_plain_utf8(&places[0].to_string()),
                    Text::from_plain_utf8(&places[1].to_string()),
                    Text::from_plain_utf8(&places[2].to_string()),
                    Text::from_plain_utf8(&kills.to_string()),
                    Text::from_plain_utf8(&dmg_display.to_string()),
                    Text::from_plain_utf8(&losses.to_string()),
                ],
            });
        }
    }

    let mut graph_teams: Vec<(i16, [u16; 3])> = Vec::new();
    for p in &header.players {
        if p.team >= 0 && !graph_teams.iter().any(|(t, _)| *t == p.team) {
            graph_teams.push((p.team, resolve_player_color(p.primary_color, p.team)));
        }
    }
    for row in &report.teams {
        if row.team_index >= 0 && !graph_teams.iter().any(|(t, _)| *t == row.team_index) {
            graph_teams.push((row.team_index, default_m3_team_color(row.team_index)));
        }
    }
    if graph_teams.is_empty() {
        graph_teams.push((0, default_m3_team_color(0)));
    }
    graph_teams.sort_by_key(|(t, _)| *t);

    let local_team = header
        .players
        .get(usize::try_from(header.local_player).unwrap_or(0))
        .map(|p| p.team)
        .filter(|&t| t >= 0)
        .or_else(|| team_order.first().copied())
        .unwrap_or(0);

    let sample_count = i32::from(stats.sample.max(1));
    let graphs = (0i16..5)
        .map(|graph| {
            let valid = match graph {
                0 => game_type == 10,
                1 | 2 | 4 => true,
                _ => false,
            };
            valid.then(|| Graph {
                count: sample_count,
                period: i32::from(stats.period),
                tick: i32::from(stats.counter),
                lines: graph_teams
                    .iter()
                    .map(|&(team, color)| GraphLine {
                        color,
                        values: (0..sample_count as usize)
                            .map(|s| stats.graph_value(graph, s, team, local_team))
                            .collect(),
                    })
                    .collect(),
            })
        })
        .collect();

    FilmPages {
        game_type,
        rank_columns,
        rank,
        perm: Some(perm_rows),
        graphs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[cfg(feature = "slow-tests")]
    use mandrake_tag::m3::is_m3_data_dir;

    #[test]
    fn scan_taken_subgroups_reads_header_prefix_and_bounded_read_caps_size() {
        let dir =
            std::env::temp_dir().join(format!("mandrake_m3_menu_bounded_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut prefix_only = vec![0u8; M3RecordingHeader::TAG_HEADER_SIZE + 0x1c];
        prefix_only[4..11].copy_from_slice(b"My Film");
        prefix_only[36..40].copy_from_slice(&M3RecordingHeader::TAG_TYPE.0);
        prefix_only[40..44].copy_from_slice(b"mf01");
        prefix_only[44..48]
            .copy_from_slice(&(M3RecordingHeader::TAG_HEADER_SIZE as u32).to_be_bytes());
        prefix_only[60..64].copy_from_slice(&M3RecordingHeader::SIGNATURE.0);
        let body = &mut prefix_only[M3RecordingHeader::TAG_HEADER_SIZE..];
        body[0..2].copy_from_slice(&3u16.to_be_bytes());
        body[0x0c..0x10]
            .copy_from_slice(&(M3RecordingHeader::FIXED_HEADER_SIZE as u32).to_be_bytes());
        body[0x10..0x14].copy_from_slice(&((320u32 * 240 * 4) + 4).to_be_bytes());

        std::fs::write(dir.join("prefix_only"), &prefix_only).unwrap();
        std::fs::write(dir.join("short_junk"), b"short").unwrap();

        let taken = scan_taken_subgroups(&dir);
        assert_eq!(taken, vec![(b"My Film".to_vec(), FourCC(*b"mf01"))]);

        let bounded_path = dir.join("bounded_test");
        std::fs::write(&bounded_path, vec![0xab; 32]).unwrap();
        assert_eq!(read_bounded_film(&bounded_path, 32).unwrap().len(), 32);
        let err = read_bounded_film(&bounded_path, 31).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn menus_surface_plugin_solo_maps_and_local_overrides() {
        use mandrake_session::m3::{LEVEL_LISTED, LEVEL_SOLO};
        use mandrake_tag::archive_writer::{MonolithTag, write_monolith};
        use mandrake_tag::header::{SBEntryTag, SBMonoHeader, SBTagHeader, encode_c_string};
        use mandrake_tag::m3::M3MeshTag;
        use mandrake_tag::tag_files::TYPE_PLUGIN;

        let dir =
            std::env::temp_dir().join(format!("mandrake_m3_menu_plugin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tags")).unwrap();
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::fs::create_dir_all(dir.join("local/stli")).unwrap();

        let make_solo_mesh = |stli_id: [u8; 4]| -> Vec<u8> {
            let mut raw = vec![0u8; M3MeshTag::HEADER_SIZE + 32 * 32 * 32];
            raw[0x08..0x0a].copy_from_slice(&1u16.to_be_bytes());
            raw[0x0a..0x0c].copy_from_slice(&1u16.to_be_bytes());
            raw[0x18..0x1c].copy_from_slice(&(M3MeshTag::HEADER_SIZE as u32).to_be_bytes());
            raw[0x1c..0x20].copy_from_slice(&((32 * 32 * 32) as u32).to_be_bytes());
            raw[0x4c..0x50].copy_from_slice(&(LEVEL_SOLO | LEVEL_LISTED).to_be_bytes());
            raw[0x8c..0x90].copy_from_slice(&stli_id);
            raw
        };

        let make_tag = |group: &[u8; 4], id: &[u8; 4], name: &str, data: Vec<u8>| MonolithTag {
            header: SBTagHeader {
                identifier: 0,
                flags: 0,
                tag_type_idx: 0,
                name: encode_c_string(name),
                tag_type: FourCC::new(*group),
                tag_id: FourCC::new(*id),
                tag_data_offset: 0,
                tag_data_size: 0,
                user_data: 0,
                version: 1,
                destination: 0,
                owner_index: 0,
                signature: SBTagHeader::SIGNATURE,
            },
            data,
        };

        let write_mono =
            |path: &Path, ty: i16, name: &str, entries: &[SBEntryTag], tags: &[MonolithTag]| {
                let header = SBMonoHeader {
                    r#type: ty,
                    version: 0,
                    name: encode_c_string(name),
                    description: [0; 64],
                    entry_tag_count: 0,
                    tag_list_count: 0,
                    checksum: [0; 4],
                    flags: 0,
                    size: 0,
                    header_checksum: [0; 4],
                    padding: [0; 4],
                    signature: SBMonoHeader::SIG_DNG2,
                };
                let bytes = write_monolith(&header, entries, tags).expect("write monolith");
                std::fs::write(path, bytes).expect("write archive");
            };

        write_mono(
            &dir.join("tags/small.tag"),
            3,
            "small",
            &[],
            &[
                make_tag(b"mesh", b"01yu", "01 stock", make_solo_mesh(*b"s01y")),
                make_tag(b"stli", b"s01y", "stock name", b"Stock Level\r\n".to_vec()),
            ],
        );

        let entry_tag = SBEntryTag {
            tag_id: FourCC::new(*b"50cm"),
            reserved1: [0; 12],
            internal_name: encode_c_string("50 custom"),
            display_name: encode_c_string("Custom Plugin Level"),
            description: [0; 32],
        };
        write_mono(
            &dir.join("plugins/CustomSolo.tag"),
            TYPE_PLUGIN,
            "CustomSolo",
            std::slice::from_ref(&entry_tag),
            &[
                make_tag(b"mesh", b"50cm", "50 custom", make_solo_mesh(*b"s50c")),
                make_tag(
                    b"stli",
                    b"s50c",
                    "plugin stli",
                    b"Plugin Level Name\r\n".to_vec(),
                ),
            ],
        );

        let local_stli = b"Local Renamed Level\r\n";
        let mut loose = Vec::new();
        SBTagHeader {
            identifier: 0,
            flags: 0,
            tag_type_idx: 0,
            name: encode_c_string("local stli"),
            tag_type: FourCC::new(*b"stli"),
            tag_id: FourCC::new(*b"s50c"),
            tag_data_offset: SBTagHeader::SIZE as i32,
            tag_data_size: local_stli.len() as i32,
            user_data: 0,
            version: 1,
            destination: 0,
            owner_index: 0,
            signature: SBTagHeader::SIGNATURE,
        }
        .write(&mut loose)
        .unwrap();
        loose.extend_from_slice(local_stli);
        std::fs::write(dir.join("local/stli/s50c"), loose).unwrap();

        let args = Args::parse_from([
            "mandrake",
            "--game",
            "myth3",
            "--mute",
            "--plugin",
            "CustomSolo",
            "--m3-local",
        ]);
        let mut menus = M3Menus::new_with_dirs(
            &dir,
            &args,
            None,
            InterfaceFilter::default(),
            None,
            None,
            None,
        )
        .expect("create M3Menus with plugin and local");
        menus.act(Action::NewGame {
            all_levels: true,
            include_secret: false,
        });
        match menus.session().screen() {
            Screen::NewGame(ng) => {
                let custom = ng
                    .levels
                    .iter()
                    .find(|l| l.mesh == FourCC(*b"50cm"))
                    .expect("plugin solo level listed in New Game");
                assert_eq!(custom.name.to_plain_utf8(), "Local Renamed Level");
            }
            other => panic!("expected Screen::NewGame, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m3_menus_metaserver_startup_selects_playmyth_and_uses_shared_m2_fallback() {
        use mandrake_session::metaserver::{MetaserverStartupAction, MetaserverStartupTarget};
        use mandrake_session::{MetaserverScreen, NetScreen};

        let tmp = std::env::temp_dir().join(format!(
            "mandrake_m3_ms_startup_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(tmp.join("tags")).unwrap();
        let mono = mandrake_tag::write_monolith(
            &mandrake_tag::SBMonoHeader {
                r#type: 3,
                version: 0,
                name: mandrake_tag::encode_c_string("small"),
                description: [0; 64],
                entry_tag_count: 0,
                tag_list_count: 0,
                checksum: [0; 4],
                flags: 0,
                size: 0,
                header_checksum: [0; 4],
                padding: [0; 4],
                signature: mandrake_tag::SBMonoHeader::SIG_DNG2,
            },
            &[],
            &[],
        )
        .unwrap();
        std::fs::write(tmp.join("tags/small.tag"), mono).unwrap();

        let profile_path = tmp.join("net_profile.toml");
        let unauth_args = <Args as clap::Parser>::parse_from([
            "mandrake",
            "--game",
            "myth3",
            "--mute",
            "--metaserver-room",
            "2",
            "--metaserver-join-host",
            "77",
        ]);
        let mut unauth_menus =
            M3Menus::new_headless(&tmp, &unauth_args, Some(profile_path.clone()))
                .expect("open headless M3Menus without saved credentials");
        assert!(unauth_menus.metaserver_settings().use_metaserver);
        assert_eq!(
            unauth_menus.session().metaserver_startup_target(),
            Some(&MetaserverStartupTarget {
                room_id: Some(2),
                action: MetaserverStartupAction::JoinGame {
                    host_user_id: Some(77),
                    game_name: None,
                },
            })
        );
        let _ = unauth_menus.step_headless((800, 600));
        assert!(matches!(
            unauth_menus.session().screen(),
            Screen::Net(NetScreen::Player(_))
        ));
        assert!(unauth_menus.session().metaserver_screen().is_none());
        assert!(!profile_path.exists());

        let mut shared_m2 = MetaserverSettings {
            login: Text(b"Connacht".to_vec()),
            save_password: true,
            host_override: Some("127.0.0.1:1".to_owned()),
            ..MetaserverSettings::default()
        };
        shared_m2.set_password_plaintext(b"wolfage");
        crate::settings::save_metaserver_settings(&profile_path, &shared_m2).unwrap();
        let before_disk = std::fs::read_to_string(&profile_path).unwrap();

        let auto_args = <Args as clap::Parser>::parse_from([
            "mandrake",
            "--game",
            "myth3",
            "--mute",
            "--metaserver-host",
            "127.0.0.1:1",
            "--metaserver-room",
            "1",
            "--metaserver-host-game",
        ]);
        let mut auto_menus = M3Menus::new_headless(&tmp, &auto_args, Some(profile_path.clone()))
            .expect("open headless M3Menus with shared Myth II metaserver profile");
        let _ = auto_menus.step_headless((800, 600));
        assert!(matches!(
            auto_menus.session().metaserver_screen(),
            Some(MetaserverScreen::Connecting(_) | MetaserverScreen::Error(_, _))
        ));
        let after_disk = std::fs::read_to_string(&profile_path).unwrap();
        assert_eq!(before_disk, after_disk);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(feature = "slow-tests")]
    #[test]
    fn m3_menus_read_m3_sound_preferences_instead_of_myth2() {
        let base = std::env::temp_dir().join(format!(
            "mandrake_m3_sound_prefs_menu_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let m2_dir = base.join("myth2");
        let m3_dir = base.join("myth3");
        std::fs::create_dir_all(m2_dir.join("preferences")).unwrap();
        std::fs::create_dir_all(m3_dir.join("preferences")).unwrap();
        std::fs::create_dir_all(m3_dir.join("tags")).unwrap();

        let mono = mandrake_tag::write_monolith(
            &mandrake_tag::SBMonoHeader {
                r#type: 3,
                version: 0,
                name: mandrake_tag::encode_c_string("small"),
                description: [0; 64],
                entry_tag_count: 0,
                tag_list_count: 0,
                checksum: [0; 4],
                flags: 0,
                size: 0,
                header_checksum: [0; 4],
                padding: [0; 4],
                signature: mandrake_tag::SBMonoHeader::SIG_DNG2,
            },
            &[],
            &[],
        )
        .unwrap();
        std::fs::write(m3_dir.join("tags/small.tag"), mono).unwrap();

        let write_sound_prefs = |dir: &Path, flags: u16| {
            let mut file = vec![0u8; 0x48];
            file[0x24..0x2c].copy_from_slice(b"prefsoun");
            file[0x38..0x3a].copy_from_slice(&[0, 1]);
            file[0x40..0x42].copy_from_slice(&flags.to_be_bytes());
            std::fs::write(dir.join("preferences/sound"), &file).unwrap();
        };

        let mut args = <Args as clap::Parser>::parse_from([
            "mandrake",
            "--game",
            "myth3",
            "--archive",
            m2_dir.to_str().unwrap(),
        ]);
        args.no_local = true;

        write_sound_prefs(&m2_dir, NO_MENU_MUSIC);
        write_sound_prefs(&m3_dir, 0);
        let enabled = M3Menus::new_with_dirs(
            &m3_dir,
            &args,
            None,
            InterfaceFilter::Nearest,
            None,
            None,
            None,
        )
        .expect("open synthetic m3 menus");
        assert!(
            enabled.music_enabled,
            "Myth II NO_MENU_MUSIC must not mute Myth III menu music"
        );

        write_sound_prefs(&m2_dir, 0);
        write_sound_prefs(&m3_dir, NO_MENU_MUSIC);
        let disabled = M3Menus::new_with_dirs(
            &m3_dir,
            &args,
            None,
            InterfaceFilter::Nearest,
            None,
            None,
            None,
        )
        .expect("open synthetic m3 menus");
        assert!(
            !disabled.music_enabled,
            "Myth III NO_MENU_MUSIC must disable Myth III menu music"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}

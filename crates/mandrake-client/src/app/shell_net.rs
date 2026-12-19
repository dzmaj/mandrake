use crate::clock::Instant;

#[cfg(not(target_arch = "wasm32"))]
use mandrake_net::endpoint::{Endpoint, HostMode};
use mandrake_session::metaserver::{MetaserverRequest, MetaserverSessionEvent};
use mandrake_session::net::{NetEvent, NetRequest, Networking, Plugin};
use mandrake_session::{GameEvent, Request, Text};
use tracing::{info, warn};
use winit::event_loop::ActiveEventLoop;

use crate::app::myth2_scene::Myth2Scene;
use crate::app::shell::ShellHost;
use crate::app::shell_game::LoadFlow;
use crate::net_game::NetPlay;

pub(super) fn installed_plugins(game_dir: &std::path::Path) -> Vec<Plugin> {
    let mut names: Vec<String> = crate::game_files::list_dir(&game_dir.join("plugins"))
        .iter()
        .filter_map(|p| mandrake_tag::tag_files::plugin_name(p))
        .collect();
    for name in mandrake_tag::tag_files::downloaded_plugins()
        .iter()
        .filter_map(|p| mandrake_tag::tag_files::plugin_name(p))
    {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    crate::app::recording::plugin_infos(game_dir, &names)
        .into_iter()
        .map(|p| Plugin {
            checksum: p.checksum,
            name: mandrake_common::mac_roman::encode(&p.name),
            url: mandrake_common::mac_roman::encode(&p.url),
        })
        .collect()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn sync_host_peer_plugins_with(
    args: &crate::args::Args,
    game_dir: &std::path::Path,
    peer_hash_cache: &mandrake_net::plugin_transfer::HostPluginHashCache,
    endpoint: &Endpoint,
    description: Option<&mandrake_net::game_description::GameDescription>,
) {
    sync_host_peer_plugins_for_allow_flag(
        args.plugins_settings.allow_peer_uploads,
        game_dir,
        peer_hash_cache,
        endpoint,
        description,
    );
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn sync_host_peer_plugins_for_allow_flag(
    allow_peer_uploads: bool,
    game_dir: &std::path::Path,
    peer_hash_cache: &mandrake_net::plugin_transfer::HostPluginHashCache,
    endpoint: &Endpoint,
    description: Option<&mandrake_net::game_description::GameDescription>,
) {
    let max_bytes = crate::settings::download_settings().max_bytes.clamp(
        1024 * 1024,
        mandrake_common::plugin_registry::DEFAULT_PLUGIN_MAX_DOWNLOAD_BYTES,
    );
    endpoint.set_peer_plugin_config(mandrake_net::plugin_transfer::PeerPluginServerConfig {
        allow_peer_uploads,
        max_plugin_bytes: max_bytes,
        ..mandrake_net::plugin_transfer::PeerPluginServerConfig::default()
    });
    if !allow_peer_uploads {
        endpoint.set_peer_shared_plugins(Vec::new());
        return;
    }
    let desc = match description {
        Some(d) => d,
        None => match endpoint.as_host() {
            Some(host) => host.lobby().description(),
            None => return,
        },
    };
    let mut shared = Vec::new();
    let mut active_list = desc.plugins.clone();
    active_list.remove_gameplay_versions();
    for p in &active_list.0 {
        if p.checksum == 0
            || p.checksum == u32::MAX
            || mandrake_session::net::is_built_in_plugin_name(p.checksum, &p.name)
            || mandrake_session::m3_in_m2::is_m3_virtual_net_plugin(p)
        {
            continue;
        }
        let raw_name =
            mandrake_rec::mac_roman::decode(mandrake_net::player_data::until_nul(&p.name));
        let Ok(clean_name) =
            mandrake_common::plugin_registry::sanitize_peer_plugin_filename(&raw_name)
        else {
            continue;
        };
        let files = mandrake_tag::tag_files::engine_tag_files(game_dir, &[clean_name.as_str()]);
        if files.missing_plugins.is_empty()
            && let Some(path) = files.paths.last()
            && let Ok(file) = std::fs::File::open(path)
            && mandrake_tag::plugin_catalog::verify_myth2_plugin_reader(
                Box::new(file),
                &clean_name,
                Some(p.checksum),
                max_bytes,
            )
            .is_ok_and(|v| v.header_type == mandrake_tag::tag_files::TYPE_PLUGIN)
            && let Ok(entry) =
                peer_hash_cache.load_shared_plugin(clean_name, p.checksum, path.clone(), max_bytes)
        {
            shared.push(entry);
        }
    }
    endpoint.set_peer_shared_plugins(shared);
}

impl Myth2Scene {
    pub(super) fn wire_net_waker(&mut self, shell: &ShellHost) {
        let Some(waker) = shell.net_waker.clone() else {
            return;
        };
        if !self.metaserver_waker_set {
            self.metaserver.set_waker(Some(waker.clone()));
            self.metaserver_waker_set = true;
        }
        if let Some(net) = self.pending_net.as_mut() {
            net.ensure_waker(&waker);
        }
        if let Some(net) = self.app.as_mut().and_then(|app| app.net.as_mut()) {
            net.ensure_waker(&waker);
        }
    }

    pub(super) fn net_wake(&mut self, shell: &ShellHost) {
        let map_drives = self.app.is_some()
            && !matches!(self.load, LoadFlow::AttachGpu | LoadFlow::Loading { .. });
        if let Some(app) = self.app.as_mut().filter(|_| map_drives)
            && app.net.as_ref().is_some_and(NetPlay::is_loaded)
        {
            app.poll_network();
            return;
        }
        let in_map = self.app.as_ref().is_some_and(|app| app.net.is_some());
        if !in_map && let Some(net) = self.pending_net.as_mut() {
            net.window_occluded = Some(shell.window_facts.occluded);
            net.poll_lobby();
        }
    }

    fn net_play(&mut self) -> Option<&mut NetPlay> {
        match self.app.as_mut().and_then(|app| app.net.as_mut()) {
            Some(net) => Some(net),
            None => self.pending_net.as_mut(),
        }
    }

    fn owner_request(&mut self, request: &NetRequest) -> bool {
        let Some(net) = self.net_play() else {
            return false;
        };
        let sent =
            net.as_owner(|j| crate::net_menu_common::send_owner_joiner_request(j, request, true));
        if sent {
            let what = match request {
                NetRequest::Description(_) | NetRequest::Options(_) => {
                    "the description".to_string()
                }
                NetRequest::Start { .. } => "Start (code 100)".to_string(),
                NetRequest::Restart => "Restart Game (code 100)".to_string(),
                NetRequest::ForceEnd(kind) => format!("the forced end, kind {kind}"),
                other => format!("{other:?}"),
            };
            info!("net: owner: {what} to our server");
        }
        sent
    }

    pub(super) fn net_request(
        &mut self,
        shell: &mut ShellHost,
        request: Request,
        event_loop: &ActiveEventLoop,
    ) {
        if let Request::Net(r) = &request
            && self.owner_request(r)
        {
            return;
        }
        match request {
            Request::SaveNetPlayer(settings) => {
                self.last_net_settings = Some(settings.clone());
                if let Some(menu) = self.menu.as_mut() {
                    menu.set_metaserver_host_port(settings.port);
                    menu.set_metaserver_game_name(crate::metaserver::default_metaserver_game_name(
                        &settings,
                    ));
                }
                let game_dir = self.menu.as_ref().map(|m| m.game_dir());
                if let Err(e) = crate::settings::save_user_net_settings(&settings, game_dir) {
                    warn!("settings: the player wasn't saved: {e}");
                }
            }
            Request::Net(NetRequest::Join { address, request }) => {
                let text = String::from_utf8_lossy(&address.0).into_owned();
                #[cfg(not(target_arch = "wasm32"))]
                let connecting = {
                    let on_metaserver = self
                        .menu
                        .as_ref()
                        .is_some_and(|m| m.active_game_is_metaserver());
                    if on_metaserver {
                        anyhow::Ok(crate::net_game::Connecting::resolve_and_start_metaserver(
                            text, *request, None, 0,
                        ))
                    } else {
                        anyhow::Ok(crate::net_game::Connecting::resolve_and_start(
                            text, *request, 0,
                        ))
                    }
                };
                #[cfg(target_arch = "wasm32")]
                let connecting = {
                    let on_metaserver = self
                        .menu
                        .as_ref()
                        .is_some_and(|m| m.active_game_is_metaserver());
                    if on_metaserver {
                        let origin = crate::web::site_origin();
                        let base = self
                            .metaserver
                            .bridge_base()
                            .or(shell.args.metaserver_host.as_deref())
                            .unwrap_or(crate::metaserver::DEFAULT_WEB_METASERVER_PATH);
                        crate::metaserver::web_bridge_game_url(base, origin.as_ref(), &text)
                            .map_err(anyhow::Error::msg)
                            .and_then(|url| {
                                crate::web::Connecting::start_metaserver(&url, *request, None)
                                    .map_err(|e| anyhow::anyhow!("{url}: {e}"))
                            })
                    } else {
                        crate::web::Connecting::start(&text, *request)
                            .map_err(|e| anyhow::anyhow!("{text}: {e}"))
                    }
                };
                match connecting {
                    Ok(c) => {
                        self.net_clock = Instant::now();
                        self.connecting = Some(c);
                    }
                    Err(e) => {
                        warn!("net: {e}");
                        self.net_events(shell, vec![NetEvent::TimedOut], event_loop);
                    }
                }
            }
            Request::Net(NetRequest::Ready(ready)) => {
                if let Some(net) = self.net_play() {
                    net.set_ready(ready);
                }
            }
            Request::Net(
                request @ (NetRequest::TeamButton(_)
                | NetRequest::TeamKick(_)
                | NetRequest::TeamLock),
            ) => {
                if let Some(net) = self.net_play()
                    && !net.team(&request)
                {
                    warn!("net: {request:?} sent nothing");
                }
            }
            Request::Net(NetRequest::Loaded) => {
                if let Some(net) = self.net_play() {
                    net.map_loaded();
                }
            }
            Request::Net(NetRequest::Standings) => {
                let report = self
                    .app
                    .as_ref()
                    .map(crate::app::ClientApp::standings)
                    .unwrap_or_default();
                info!(
                    "net: the loaded map's standings for endi: {} rows",
                    report.pages.as_ref().map_or(0, |p| p.rank.len())
                );
                self.net_events(
                    shell,
                    vec![NetEvent::Standings(Box::new(report))],
                    event_loop,
                );
            }
            Request::Net(NetRequest::MapOver) => {
                if let Some(net) = self.net_play() {
                    net.map_over();
                }
            }
            Request::Net(NetRequest::Leave) => {
                self.connecting = None;
                #[cfg(not(target_arch = "wasm32"))]
                self.pending_proxy_peers.clear();
                self.recording_stream.set_active(false);
                self.active_metaserver_game_id = 0;
                if let Some(menu) = self.menu.as_mut() {
                    menu.score_reported_for_match = false;
                }
                let net = match self.app.as_mut().and_then(|app| app.net.take()) {
                    Some(net) => Some(net),
                    None => self.pending_net.take(),
                };
                if let Some(net) = net {
                    info!("net: leaving the game");
                    net.leave();
                }
            }
            #[cfg(target_arch = "wasm32")]
            Request::Net(NetRequest::Host { .. }) => {
                self.connecting = None;
                if let Some(old) = self.pending_net.take() {
                    old.leave();
                }
                let reason = Text(
                    b"Hosting directly is not supported in the browser; join a dedicated server."
                        .to_vec(),
                );
                self.net_events(shell, vec![NetEvent::HostFailed(reason)], event_loop);
            }
            #[cfg(not(target_arch = "wasm32"))]
            Request::Net(NetRequest::Host {
                port,
                password,
                player,
                description,
            }) => {
                self.connecting = None;
                self.pending_proxy_peers.clear();
                if let Some(old) = self.pending_net.take() {
                    old.leave();
                }
                let on_metaserver = self
                    .menu
                    .as_ref()
                    .is_some_and(|m| m.active_game_is_metaserver());
                let mode = if on_metaserver {
                    HostMode::METASERVER
                } else {
                    HostMode::LAN
                };
                let options =
                    crate::net_menu_common::build_host_options(*player, password.0, *description);
                self.net_clock = Instant::now();
                match Endpoint::host_with_mode(port, options.clone(), mode, 0) {
                    Ok(mut endpoint) => {
                        info!("net: hosting on {:?}", endpoint.listen_addr());
                        crate::port_forward::attach(&mut endpoint, shell.args.upnp_enabled());
                        if let Some(menu) = self.menu.as_ref() {
                            sync_host_peer_plugins_with(
                                &shell.args,
                                menu.game_dir(),
                                &self.peer_hash_cache,
                                &endpoint,
                                Some(&options.description),
                            );
                        }
                        let mut net = NetPlay::new(endpoint, self.net_clock, true);
                        net.set_internal_messages(self.internal_messages());
                        self.pending_net = Some(net);
                        self.net_events(shell, vec![NetEvent::Listening], event_loop);
                    }
                    Err(e) => {
                        warn!("net: listening on port {port}: {e}");
                        let reason = Text(e.to_string().into_bytes());
                        self.net_events(shell, vec![NetEvent::HostFailed(reason)], event_loop);
                    }
                }
            }
            Request::Net(NetRequest::Description(description)) => {
                let desc = *description;
                if let Some(host) = self.net_play().and_then(NetPlay::host_mut) {
                    host.set_description(desc.clone());
                }
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(menu) = self.menu.as_ref() {
                    let game_dir = menu.game_dir().to_path_buf();
                    let cache = &self.peer_hash_cache;
                    if let Some(net) = self
                        .app
                        .as_ref()
                        .and_then(|app| app.net.as_ref())
                        .or(self.pending_net.as_ref())
                    {
                        sync_host_peer_plugins_with(
                            &shell.args,
                            &game_dir,
                            cache,
                            &net.endpoint,
                            Some(&desc),
                        );
                    }
                }
            }
            Request::Net(NetRequest::Options(description)) => {
                let desc = *description;
                if let Some(host) = self.net_play().and_then(NetPlay::host_mut) {
                    info!("net: host: the new game options; every Ready cleared");
                    host.set_options(desc.clone());
                }
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(menu) = self.menu.as_ref() {
                    let game_dir = menu.game_dir().to_path_buf();
                    let cache = &self.peer_hash_cache;
                    if let Some(net) = self
                        .app
                        .as_ref()
                        .and_then(|app| app.net.as_ref())
                        .or(self.pending_net.as_ref())
                    {
                        sync_host_peer_plugins_with(
                            &shell.args,
                            &game_dir,
                            cache,
                            &net.endpoint,
                            Some(&desc),
                        );
                    }
                }
            }
            Request::Net(NetRequest::NetSave(path)) => {
                if let Some(net) = self.net_play()
                    && net.is_host()
                {
                    let loaded = match &path {
                        Some(path) => match crate::net_game::save::load_save(path) {
                            Ok(loaded) => {
                                info!(
                                    "net: the lobby plays the network save {}: its end tick {}",
                                    path.display(),
                                    loaded.0.ticks
                                );
                                Some(loaded)
                            }
                            Err(e) => {
                                warn!("net: the network save doesn't read: {e}");
                                None
                            }
                        },
                        None => None,
                    };
                    let (saved, restore) = loaded.unzip();
                    if path.is_none() {
                        info!("net: the lobby plays no network save");
                    }
                    net.host_save = restore;
                    if let Some(host) = net.host_mut() {
                        host.set_saved_game(saved);
                    }
                }
            }
            Request::Net(NetRequest::Start { vets }) => {
                if let Some(host) = self.net_play().and_then(NetPlay::host_mut) {
                    info!(
                        "net: host: Start (after a game: {}, vets {} bytes)",
                        vets.is_some(),
                        vets.as_ref().map_or(0, Vec::len)
                    );
                    host.set_after_game(vets.is_some());
                    host.set_vets(vets);
                    host.start(crate::net_game::machine_ticks());
                }
            }
            Request::Net(NetRequest::ForceEnd(kind)) => {
                if let Some(app) = self.app.as_mut() {
                    app.force_network_endgame(kind);
                } else if !self
                    .pending_net
                    .as_mut()
                    .is_some_and(|net| net.force_postgame_end(kind))
                {
                    warn!("net: the forced end, kind {kind}, with no map and no postgame");
                }
            }
            Request::Net(NetRequest::Restart) => {
                if let Some(host) = self.net_play().and_then(NetPlay::host_mut) {
                    info!("net: host: Restart Game");
                    host.restart_game();
                }
            }
            Request::Net(NetRequest::Kick(id)) => {
                if let Some(host) = self.net_play().and_then(NetPlay::host_mut)
                    && let Ok(id) = u8::try_from(id)
                {
                    info!("net: host: boot player {id}");
                    host.boot(id);
                }
            }
            Request::Net(NetRequest::Lock(locked)) => {
                if let Some(host) = self.net_play().and_then(NetPlay::host_mut) {
                    host.set_accepting(!locked);
                }
            }
            Request::Net(NetRequest::Chat(text)) => {
                if let Some(net) = self.net_play()
                    && !net.chat(mandrake_net::lobby::ChatTo::All, &text.0)
                {
                    warn!("net: the chat line wasn't sent");
                }
            }
            Request::NetChatTo(to, text) => {
                if let Some(net) = self.net_play()
                    && !net.chat(to, &text.0)
                {
                    warn!("net: the chat line to {to:?} wasn't sent");
                }
            }
            Request::Net(NetRequest::Password(password)) => {
                if let Some(host) = self.net_play().and_then(NetPlay::host_mut) {
                    host.set_password(password.0);
                }
            }
            Request::Net(NetRequest::TradeUnits(counts)) => {
                if let Some(app) = self.app.as_mut() {
                    info!("net: untr: the trade {counts:?}");
                    app.sim.queue_unit_adjustment(&counts);
                }
            }
            Request::Net(NetRequest::DownloadPlugins { url, plugins }) => {
                let settings = crate::settings::download_settings();
                let m3_ctx = self.menu.as_ref().and_then(|m| m.m3_download_context());
                #[cfg(target_arch = "wasm32")]
                let dir = self.menu.as_ref().map(|m| m.game_dir().join("plugins"));
                #[cfg(not(target_arch = "wasm32"))]
                let dir = {
                    let all_m3 = !plugins.is_empty()
                        && plugins
                            .iter()
                            .all(mandrake_session::m3_in_m2::is_m3_virtual_net_plugin);
                    mandrake_tag::tag_files::downloads_dir().or_else(|| {
                        all_m3
                            .then(|| m3_ctx.as_ref().map(|c| c.m3_maps_dir.clone()))
                            .flatten()
                    })
                };
                match (self.pending_net.as_mut(), dir) {
                    (Some(net), Some(dir)) => {
                        let base = String::from_utf8_lossy(&url.0).into_owned();
                        info!(
                            "download: {} plugins from {base} ({{host}} {}) into {}",
                            plugins.len(),
                            net.joined_host,
                            dir.display()
                        );
                        #[cfg(not(target_arch = "wasm32"))]
                        let peer_addr = net.peer_addr;
                        #[cfg(target_arch = "wasm32")]
                        let peer_addr = None;
                        net.download =
                            Some(crate::net_game::download::Download::start_with_m3_and_peer(
                                &base,
                                &net.joined_host,
                                peer_addr,
                                plugins,
                                dir,
                                settings.max_bytes,
                                m3_ctx,
                            ));
                    }
                    _ => {
                        warn!("download: no game or no downloads folder");
                        let done =
                            NetEvent::DownloadDone(Some(Text(b"no downloads folder".to_vec())));
                        self.net_events(shell, vec![done], event_loop);
                    }
                }
            }
            Request::Net(NetRequest::CancelDownload) => {
                if let Some(net) = self.pending_net.as_mut()
                    && let Some(d) = net.download.take()
                {
                    info!("download: cancelled");
                    d.cancel();
                }
            }
            Request::Net(NetRequest::ReloadPlugins) => {
                if let Some(menu) = self.menu.as_mut() {
                    info!("Reloading plugins from disk...");
                    let plugins = menu.refresh_plugins(&shell.args);
                    self.net_events(shell, vec![NetEvent::Plugins(plugins)], event_loop);
                }
            }
            Request::ResolveMissingPlugins {
                source,
                explicit,
                plugins,
            } => {
                let peer_target = match &source {
                    mandrake_session::plugin_fetch::PluginFetchSource::NetLobby => {
                        #[cfg(not(target_arch = "wasm32"))]
                        {
                            self.pending_net
                                .as_ref()
                                .and_then(|n| n.peer_addr)
                                .map(crate::plugin_fetch::PeerQueryTarget::Socket)
                        }
                        #[cfg(target_arch = "wasm32")]
                        {
                            None
                        }
                    }
                    mandrake_session::plugin_fetch::PluginFetchSource::MetaserverRoom {
                        game_id,
                    } => {
                        #[cfg(not(target_arch = "wasm32"))]
                        {
                            let allow_private = self.metaserver.allows_private_proxy_connect();
                            self.menu
                                .as_ref()
                                .and_then(|m| m.metaserver_game_host_port(*game_id))
                                .filter(|(host, _)| {
                                    host.trim()
                                        .parse::<std::net::IpAddr>()
                                        .ok()
                                        .is_none_or(|ip| {
                                            crate::net_game::proxy_target_allowed(ip, allow_private)
                                        })
                                })
                                .map(|(host, port)| {
                                    crate::plugin_fetch::PeerQueryTarget::HostPort {
                                        host,
                                        port,
                                        allow_private,
                                    }
                                })
                        }
                        #[cfg(target_arch = "wasm32")]
                        {
                            let _ = game_id;
                            None
                        }
                    }
                    mandrake_session::plugin_fetch::PluginFetchSource::Film { .. } => None,
                };
                self.plugin_fetch.start_resolve(
                    &shell.args,
                    source,
                    explicit,
                    plugins,
                    peer_target,
                );
            }
            Request::StartPluginFetch { source, items } => {
                if let Some(menu) = self.menu.as_ref() {
                    self.plugin_fetch
                        .start_download(&shell.args, menu.game_dir(), source, items);
                }
            }
            Request::CancelPluginFetch => {
                self.plugin_fetch.cancel();
            }
            Request::Net(NetRequest::SaveVeterans { name, table }) => {
                if let Some(menu) = self.menu.as_ref() {
                    let saved = mandrake_session::chat_commands::save_veterans(
                        menu.game_dir(),
                        &name.0,
                        &table,
                    );
                    info!("net: .savevets {}: {saved:?}", name.to_plain_utf8());
                    self.net_events(
                        shell,
                        vec![NetEvent::VeteransSaved { name, saved }],
                        event_loop,
                    );
                }
            }
            Request::Net(NetRequest::LoadVeterans { name }) => {
                if let Some(menu) = self.menu.as_ref() {
                    let table =
                        mandrake_session::chat_commands::load_veterans(menu.game_dir(), &name.0);
                    info!(
                        "net: .loadvets {}: {:?} veterans",
                        name.to_plain_utf8(),
                        table.as_ref().map(Vec::len)
                    );
                    self.net_events(
                        shell,
                        vec![NetEvent::VeteransLoaded { name, table }],
                        event_loop,
                    );
                }
            }
            Request::DescribeNetGame(mut game) => {
                if let Some(menu) = self.menu.as_ref() {
                    menu.describe_net_game(&mut game);
                }
                self.net_events(shell, vec![NetEvent::GameDescribed(game)], event_loop);
            }
            _ => {}
        }
    }

    fn internal_messages(&self) -> Vec<Vec<u8>> {
        self.menu
            .as_ref()
            .map(|m| {
                crate::net_game::string_list_with_metaserver(
                    m.game_dir(),
                    crate::net_game::INTERNAL_STRINGS,
                    m.metaserver_plugin(),
                )
            })
            .unwrap_or_default()
    }

    fn net_events(
        &mut self,
        shell: &mut ShellHost,
        events: Vec<NetEvent>,
        event_loop: &ActiveEventLoop,
    ) {
        for event in events {
            let Some(menu) = self.menu.as_mut() else {
                return;
            };
            let requests = menu.game_event(GameEvent::Net(event));
            self.perform(shell, requests, event_loop);
        }
    }

    pub(super) fn net_step(&mut self, shell: &mut ShellHost, event_loop: &ActiveEventLoop) {
        if !self.net_announced
            && let Some(menu) = self.menu.as_mut()
        {
            self.net_announced = true;
            let game_dir = menu.game_dir().to_path_buf();
            let active_ms_plugin = menu.metaserver_plugin().map(str::to_owned);
            let downloads = crate::settings::download_settings();
            #[cfg(not(target_arch = "wasm32"))]
            if downloads.allow {
                mandrake_tag::tag_files::set_downloads_dir(crate::settings::downloads_dir());
            }
            #[allow(unused_mut)]
            let mut settings = crate::settings::load_user_net_settings(Some(&game_dir))
                .unwrap_or_else(|e| {
                    warn!("settings: net profile was not loaded: {e}");
                    crate::settings::net_defaults()
                });
            #[cfg(target_arch = "wasm32")]
            if let Some(room) = shell.args.room.as_deref() {
                settings.address = Text(format!("/?room={room}").into_bytes());
            } else if settings.address.0.is_empty() {
                settings.address = Text(crate::web::site_address().into_bytes());
            }
            menu.set_metaserver_host_port(settings.port);
            menu.set_metaserver_game_name(crate::metaserver::default_metaserver_game_name(
                &settings,
            ));
            self.last_net_settings = Some(settings.clone());
            self.foundation_checksum = crate::metaserver::compute_foundation_checksum(
                &game_dir,
                active_ms_plugin.as_deref(),
            );
            let available = Networking {
                settings,
                plugins: installed_plugins(&game_dir),
                foundation_checksum: self.foundation_checksum,
                allow_downloads: downloads.allow,
                #[cfg(target_arch = "wasm32")]
                server: if shell.args.metaserver_startup_requested() {
                    None
                } else {
                    crate::metaserver::web_direct_server_for_room(
                        shell.args.metaserver_host.as_deref(),
                        &crate::web::site_address(),
                        shell.args.room.as_deref(),
                    )
                },
                #[cfg(not(target_arch = "wasm32"))]
                server: None,
            };
            self.net_events(
                shell,
                vec![NetEvent::Available(Box::new(available))],
                event_loop,
            );
            if shell.args.room.is_some()
                && cfg!(target_arch = "wasm32")
                && let Some(menu) = self.menu.as_mut()
            {
                let reqs = menu.act(mandrake_session::Action::Multiplayer);
                self.perform(shell, reqs, event_loop);
            } else if let Some(addr) = shell.args.resolved_invite_address.clone()
                && let Some(menu) = self.menu.as_mut()
            {
                let reqs = menu.act(mandrake_session::Action::JoinByAddress {
                    address: Text(addr.into_bytes()),
                    password: Text::default(),
                });
                self.perform(shell, reqs, event_loop);
            } else if shell.args.metaserver_startup_requested() {
                let default_net = self
                    .last_net_settings
                    .clone()
                    .unwrap_or_else(crate::settings::net_defaults);
                let default_name = crate::metaserver::default_metaserver_game_name(&default_net);
                let default_port = default_net.port;
                let target = crate::metaserver::build_metaserver_startup_target(
                    &shell.args,
                    default_name,
                    default_port,
                );
                let connect_action = self.menu.as_mut().and_then(|menu| {
                    menu.set_metaserver_startup_target(target);
                    let active_ms = menu.metaserver_settings().cloned().unwrap_or_default();
                    let active_host = menu.metaserver_active_host();
                    crate::metaserver::resolve_startup_connect_action(
                        &shell.args,
                        &active_ms,
                        &active_host,
                        None,
                    )
                });
                if let Some(menu) = self.menu.as_mut() {
                    let reqs = menu.act(mandrake_session::Action::Multiplayer);
                    self.perform(shell, reqs, event_loop);
                }
                if let Some(action) = connect_action
                    && let Some(menu) = self.menu.as_mut()
                {
                    let reqs = menu.metaserver_action(action);
                    self.perform(shell, reqs, event_loop);
                }
            }
        }
        if let Some(answer) = self.connecting.as_mut().and_then(|c| c.poll()) {
            #[cfg(not(target_arch = "wasm32"))]
            let host_name = self
                .connecting
                .take()
                .map(|c| c.host_name)
                .unwrap_or_default();
            #[cfg(target_arch = "wasm32")]
            let host_name = String::new();
            self.connecting = None;
            match answer {
                Ok(endpoint) => {
                    info!(
                        "net: connected in {} ms",
                        self.net_clock.elapsed().as_millis()
                    );
                    let mut net = NetPlay::new(endpoint, self.net_clock, true);
                    net.set_internal_messages(self.internal_messages());
                    net.joined_host = host_name;
                    self.pending_net = Some(net);
                }
                Err(e) => {
                    warn!("net: the connect: {e}");
                    self.net_events(shell, vec![NetEvent::TimedOut], event_loop);
                }
            }
        }
        self.wire_net_waker(shell);
        let occluded = shell.window_facts.occluded;
        let in_map = self.app.as_ref().is_some_and(|app| app.net.is_some());
        if !in_map && let Some(net) = self.pending_net.as_mut() {
            net.window_occluded = Some(occluded);
            net.poll_lobby();
        }
        let mut events = self
            .net_play()
            .map(NetPlay::take_session_events)
            .unwrap_or_default();
        events.extend(self.download_step(&shell.args));
        if !events.is_empty() {
            self.net_events(shell, events, event_loop);
        }
        self.plugin_fetch_step(shell, event_loop);
        #[cfg(not(target_arch = "wasm32"))]
        self.invite_join_step(shell, event_loop);
        self.metaserver_step(shell, event_loop);
        self.trade_step(shell, event_loop);
    }

    pub(super) fn metaserver_step(&mut self, shell: &mut ShellHost, event_loop: &ActiveEventLoop) {
        let incoming = self.metaserver.poll();
        for event in incoming {
            crate::metaserver::update_metaserver_user_id(&mut self.metaserver_user_id, &event);
            if let Some(menu) = self.menu.as_mut() {
                let requests = menu.metaserver_event(event);
                self.perform(shell, requests, event_loop);
            }
        }

        if let Some(menu) = self.menu.as_mut() {
            menu.metaserver_tick();
            for url in menu.drain_clicked_urls() {
                if let Err(err) = crate::metaserver::open_url(&url) {
                    warn!("metaserver: {err}");
                }
            }
        }

        if self.recording_stream.is_active() {
            let chunks = self
                .app
                .as_ref()
                .and_then(|app| app.sim.recorded_commands.as_deref())
                .map(|cmds| self.recording_stream.drain_command_chunks(cmds))
                .unwrap_or_default();
            for chunk in chunks {
                if let Some(menu) = self.menu.as_mut() {
                    let requests =
                        menu.metaserver_event(MetaserverSessionEvent::RecordingCommandChunk(chunk));
                    self.perform(shell, requests, event_loop);
                }
            }
        }

        self.drain_metaserver_requests(shell, event_loop);
        self.poll_proxy_peers();
    }

    pub(super) fn drain_metaserver_requests(
        &mut self,
        shell: &mut ShellHost,
        event_loop: &ActiveEventLoop,
    ) {
        use crate::metaserver::{
            MetaserverDrainState, ShellMetaserverRequest, dispatch_common_metaserver_request,
            normalize_cli_host_override, resolve_metaserver_settings_for_disk_save,
        };
        for _ in 0..8 {
            let Some(requests) = self.menu.as_mut().map(|m| m.drain_metaserver_requests()) else {
                break;
            };
            if requests.is_empty() {
                break;
            }
            for req in requests {
                let mut fallback_reported = false;
                let score_reported = match self.menu.as_mut() {
                    Some(menu) => &mut menu.score_reported_for_match,
                    None => &mut fallback_reported,
                };
                let special = dispatch_common_metaserver_request(
                    MetaserverDrainState {
                        conn: &mut self.metaserver,
                        active_game_id: &mut self.active_metaserver_game_id,
                        user_id: &mut self.metaserver_user_id,
                        score_reported_for_match: score_reported,
                        recording_stream: Some(&mut self.recording_stream),
                        log_prefix: "metaserver",
                    },
                    req,
                );
                match special {
                    None => {}
                    Some(ShellMetaserverRequest::SwitchPlugin(chosen)) => {
                        self.handle_metaserver_switch_plugin(shell, chosen, event_loop);
                    }
                    Some(ShellMetaserverRequest::SaveSettings(ms)) => {
                        let mut fallback_cli =
                            normalize_cli_host_override(shell.args.metaserver_host.as_deref());
                        let cli_slot = match self.menu.as_mut() {
                            Some(menu) => &mut menu.cli_metaserver_host,
                            None => &mut fallback_cli,
                        };
                        let to_save = resolve_metaserver_settings_for_disk_save(
                            ms,
                            &mut self.disk_host_override,
                            cli_slot,
                        );
                        let game_dir = self.menu.as_ref().map(|m| m.game_dir());
                        if let Err(err) =
                            crate::settings::save_user_metaserver_settings(&to_save, game_dir)
                        {
                            warn!("settings: metaserver settings were not saved: {err}");
                        }
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    Some(ShellMetaserverRequest::ProxyConnect {
                        host,
                        port,
                        allow_private,
                    }) => {
                        if !self.can_accept_proxy_peer() {
                            warn!(
                                "net: ignoring reverse-connect to {host}:{port}: host lobby not accepting"
                            );
                        } else if !host.is_empty() && port != 0 {
                            match crate::net_game::PendingProxyPeer::start(
                                host,
                                port,
                                allow_private,
                                self.metaserver.proxy_dial_counter(),
                                crate::net_game::MAX_PENDING_PROXY_PEERS,
                                shell.net_waker.clone(),
                            ) {
                                Ok(peer) => self.pending_proxy_peers.push(peer),
                                Err(err) => warn!("net: reverse-connect rejected: {err}"),
                            }
                        }
                    }
                }
            }
        }
    }

    fn handle_metaserver_switch_plugin(
        &mut self,
        shell: &mut ShellHost,
        chosen: Option<String>,
        event_loop: &ActiveEventLoop,
    ) {
        let Some(game_dir) = self.menu.as_ref().map(|m| m.game_dir().to_path_buf()) else {
            return;
        };
        if let Some(menu) = self.menu.as_mut()
            && let Err(err) = menu.reload_metaserver_plugin(chosen.clone())
        {
            warn!("metaserver: plugin reload failed: {err}");
        }
        shell.args.metaserver_plugin = chosen.clone();
        self.foundation_checksum =
            crate::metaserver::compute_foundation_checksum(&game_dir, chosen.as_deref());
        let downloads = crate::settings::download_settings();
        let settings = self.last_net_settings.clone().unwrap_or_else(|| {
            crate::settings::load_user_net_settings(Some(&game_dir))
                .unwrap_or_else(|_| crate::settings::net_defaults())
        });
        if let Some(menu) = self.menu.as_mut() {
            menu.set_metaserver_host_port(settings.port);
            menu.set_metaserver_game_name(crate::metaserver::default_metaserver_game_name(
                &settings,
            ));
        }
        let available = Networking {
            settings,
            plugins: installed_plugins(&game_dir),
            foundation_checksum: self.foundation_checksum,
            allow_downloads: downloads.allow,
            #[cfg(target_arch = "wasm32")]
            server: crate::metaserver::web_direct_server_for_room(
                shell.args.metaserver_host.as_deref(),
                &crate::web::site_address(),
                shell.args.room.as_deref(),
            ),
            #[cfg(not(target_arch = "wasm32"))]
            server: None,
        };
        self.net_events(
            shell,
            vec![NetEvent::Available(Box::new(available))],
            event_loop,
        );
        let installed = crate::metaserver::discover_installed_plugins(&game_dir);
        let lines = crate::metaserver::read_inms_strings(&game_dir, chosen.as_deref());
        let room_names = crate::metaserver::extract_inms_room_names(&lines);
        if let Some(menu) = self.menu.as_mut() {
            let requests = menu.metaserver_event(MetaserverSessionEvent::PluginReloaded {
                active_plugin: chosen,
                installed_plugins: installed,
                room_names,
            });
            self.perform(shell, requests, event_loop);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn can_accept_proxy_peer(&self) -> bool {
        self.app.is_none()
            && self
                .pending_net
                .as_ref()
                .is_some_and(NetPlay::is_host_accepting)
    }

    fn poll_proxy_peers(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !self.can_accept_proxy_peer() {
                self.pending_proxy_peers.clear();
                return;
            }
            if self.pending_proxy_peers.is_empty() {
                return;
            }
            let mut still_pending = Vec::new();
            let mut ready = Vec::new();
            for peer in self.pending_proxy_peers.drain(..) {
                match peer.poll() {
                    Some(Ok(conn)) => ready.push((peer.target, conn)),
                    Some(Err(err)) => {
                        warn!("net: reverse-connect to {} failed: {err}", peer.target);
                    }
                    None => still_pending.push(peer),
                }
            }
            self.pending_proxy_peers = still_pending;
            for (target, conn) in ready {
                if self.app.is_none()
                    && let Some(net) = self.pending_net.as_mut()
                    && net.is_host_accepting()
                {
                    if let Some(id) = net.accept_outbound_peer(conn) {
                        info!("net: accepted reverse-connect peer {target} as id {id}");
                    } else {
                        warn!("net: host rejected reverse-connect peer {target}");
                    }
                }
            }
        }
    }

    pub(super) fn on_metaserver_map_loaded(
        &mut self,
        shell: &mut ShellHost,
        event_loop: &ActiveEventLoop,
    ) {
        if let Some(menu) = self.menu.as_mut() {
            menu.score_reported_for_match = false;
        }
        let is_meta_host = self
            .menu
            .as_ref()
            .is_some_and(|m| m.active_game_is_metaserver())
            && self
                .app
                .as_ref()
                .and_then(|a| a.net.as_ref())
                .is_some_and(|n| n.is_host());
        if !is_meta_host {
            return;
        }
        let Some(app) = self.app.as_ref() else {
            return;
        };
        let game = app.net.as_ref().and_then(|n| n.game.as_ref());
        let teams = crate::metaserver::metaserver_game_player_teams_from_sim(
            self.active_metaserver_game_id,
            &app.sim,
            game,
        );
        let header_chunks = if self.recording_stream.is_active()
            && let Some(game) = game
            && let Some(menu) = self.menu.as_ref()
        {
            self.recording_stream.build_header_chunks(
                game,
                &app.sim.carried_initializers,
                &menu.last_recording_name(),
            )
        } else {
            Vec::new()
        };
        if let Some(menu) = self.menu.as_mut() {
            let reqs = menu.metaserver_event(MetaserverSessionEvent::GamePlayerTeamsReady(teams));
            self.perform(shell, reqs, event_loop);
        }
        for chunk in header_chunks {
            if let Some(menu) = self.menu.as_mut() {
                let reqs =
                    menu.metaserver_event(MetaserverSessionEvent::RecordingHeaderChunk(chunk));
                self.perform(shell, reqs, event_loop);
            }
        }
        self.drain_metaserver_requests(shell, event_loop);
    }

    pub(super) fn queue_metaserver_map_over_events(
        menu: &mut crate::app::shell_menu::Menu,
        app: Option<&crate::app::ClientApp>,
        recording_stream: &mut crate::metaserver::MetaserverRecordingStream,
        game_id: u32,
        user_id: u32,
    ) -> bool {
        let Some(app) = app else {
            return false;
        };
        let is_host = app.net.as_ref().is_some_and(|n| n.is_host());
        let game = app.net.as_ref().and_then(|n| n.game.as_ref());
        let (session, score_reported) = menu.session_and_score_flag_mut();
        let reported = crate::metaserver::report_myth2_metaserver_map_over(
            session,
            score_reported,
            recording_stream,
            is_host,
            game_id,
            user_id,
            &app.sim,
            game,
        );
        if reported {
            menu.mark_front_end_dirty();
        }
        reported
    }

    pub(super) fn on_metaserver_map_over(
        &mut self,
        shell: &mut ShellHost,
        event_loop: &ActiveEventLoop,
    ) {
        let reported = if let Some(menu) = self.menu.as_mut() {
            Self::queue_metaserver_map_over_events(
                menu,
                self.app.as_ref(),
                &mut self.recording_stream,
                self.active_metaserver_game_id,
                self.metaserver_user_id,
            )
        } else {
            false
        };
        if reported {
            self.drain_metaserver_requests(shell, event_loop);
        }
    }

    pub(super) fn finish_metaserver_recording_on_drop(&mut self, app: &crate::app::ClientApp) {
        if !self.recording_stream.is_active() || !app.net.as_ref().is_some_and(|n| n.is_host()) {
            return;
        }
        let cmds = app.sim.recorded_commands.as_deref().unwrap_or_default();
        let (final_chunks, ended_tick) = self.recording_stream.finish(cmds, app.sim.current_tick);
        for chunk in final_chunks {
            let _ = self
                .metaserver
                .send_request(MetaserverRequest::SendRecordingCommand(chunk));
        }
        if let Some(final_tick) = ended_tick {
            let _ = self
                .metaserver
                .send_request(MetaserverRequest::SendRecordingEnd { final_tick });
            let _ = self
                .metaserver
                .send_request(MetaserverRequest::SetRecordingStream(false));
        }
    }

    fn download_step(&mut self, args: &crate::args::Args) -> Vec<NetEvent> {
        let Some(polled) = self
            .pending_net
            .as_mut()
            .and_then(|n| n.download.as_mut())
            .map(|d| d.poll())
        else {
            return Vec::new();
        };
        let mut events: Vec<NetEvent> = polled
            .progress
            .map(NetEvent::DownloadProgress)
            .into_iter()
            .collect();
        if let Some(done) = polled.done {
            if let Some(net) = self.pending_net.as_mut() {
                net.download = None;
            }
            match &done {
                Ok(()) => info!("download: done; reloading plugins from disk..."),
                Err(e) => warn!("download: failed: {e}"),
            }
            if let Some(menu) = self.menu.as_mut() {
                let plugins = menu.refresh_plugins(args);
                events.push(NetEvent::Plugins(plugins));
            }
            events.push(NetEvent::DownloadDone(
                done.err()
                    .map(|e| Text(mandrake_common::mac_roman::encode(&e))),
            ));
        }
        events
    }

    fn plugin_fetch_step(&mut self, shell: &mut ShellHost, event_loop: &ActiveEventLoop) {
        if let Some(res) = self.plugin_fetch.poll_registry_refresh()
            && let Some(menu) = self.menu.as_mut()
        {
            match res {
                Ok(msg) => menu
                    .menu_console
                    .log(crate::dev_console::ConsoleSeverity::Success, msg),
                Err(err) => menu
                    .menu_console
                    .log(crate::dev_console::ConsoleSeverity::Error, err),
            }
        }
        let events = self.plugin_fetch.poll();
        for ev in events {
            if let mandrake_session::plugin_fetch::PluginFetchEvent::Done {
                ref installed_plugins,
                ..
            } = ev
                && !installed_plugins.is_empty()
                && let Some(menu) = self.menu.as_mut()
            {
                menu.refresh_plugins(&shell.args);
            }
            if let Some(menu) = self.menu.as_mut() {
                let requests = menu.game_event(GameEvent::PluginFetch(ev));
                self.perform(shell, requests, event_loop);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn invite_join_step(&mut self, shell: &mut ShellHost, event_loop: &ActiveEventLoop) {
        if let Some(res) = self
            .pending_invite_join
            .as_ref()
            .and_then(crate::invite::PendingInviteJoin::poll)
        {
            self.pending_invite_join = None;
            match res {
                Ok(addr) => self.pending_invite_address = Some(addr),
                Err(err) => {
                    if let Some(menu) = self.menu.as_mut() {
                        menu.menu_console
                            .log(crate::dev_console::ConsoleSeverity::Error, err);
                    }
                }
            }
        }
        if let Some(addr) = self.pending_invite_address.take()
            && let Some(menu) = self.menu.as_mut()
        {
            let reqs = menu.act(mandrake_session::Action::JoinByAddress {
                address: Text(addr.into_bytes()),
                password: Text::default(),
            });
            self.perform(shell, reqs, event_loop);
        }
    }

    pub(super) fn execute_menu_console_line(
        &mut self,
        shell: &mut ShellHost,
        event_loop: &ActiveEventLoop,
        line: &str,
    ) {
        let Some(mut menu) = self.menu.take() else {
            return;
        };
        let mut console = std::mem::take(&mut menu.menu_console);
        {
            let mut host = MenuConsoleHost {
                scene: self,
                menu: &mut menu,
                shell,
            };
            console.execute(line, &mut host);
        }
        menu.menu_console = console;
        self.menu = Some(menu);
        let _ = event_loop;
    }

    fn trade_step(&mut self, shell: &mut ShellHost, event_loop: &ActiveEventLoop) {
        let may_open = self
            .menu
            .as_ref()
            .is_some_and(|m| m.over_the_game() && !m.overlay_open());
        let rect = self.menu.as_ref().and_then(|m| m.modeless_rect());
        let Some(app) = self.app.as_mut() else {
            return;
        };
        let (dialog_y, ui_y) = (app.dialog_ui().axis_factors().1, app.ui.axis_factors().1);
        let drop = rect.map_or(0, |r| (f64::from(r[3]) * dialog_y / ui_y).ceil() as i32);
        app.set_view_drop(drop);
        let Some((offered, over)) = app.net.as_ref().map(|n| n.trading) else {
            return;
        };
        if offered && over {
            return;
        }
        if !offered
            && (app.sim.engine.game_options & mandrake_common::game_options::UNIT_TRADING == 0
                || !app.sim.trading_time())
        {
            if let Some(net) = app.net.as_mut() {
                net.trading = (true, true);
            }
            return;
        }
        let mut events = Vec::new();
        if !offered
            && may_open
            && let Some(rows) = app.sim.unit_trading()
        {
            let tags = app
                .map_end
                .as_ref()
                .and_then(crate::carnage_report::MapEnd::open_tags);
            let name = |unit: mandrake_common::FourCC| -> Vec<u8> {
                let Some(tags) = tags.as_ref() else {
                    return Vec::new();
                };
                let source = |g: [u8; 4], id| tags.get(mandrake_common::FourCC(g), id);
                let Some(mons) = tags
                    .get(mandrake_common::FourCC(*b"unit"), unit)
                    .filter(|u| u.len() >= 4)
                    .map(|u| u32::from_be_bytes([u[0], u[1], u[2], u[3]]))
                else {
                    return Vec::new();
                };
                mandrake_sim::statistics::monster_spelling(&source, mons, 2).unwrap_or_default()
            };
            let trading = mandrake_session::screen::UnitTrading {
                rows: rows
                    .iter()
                    .map(|r| mandrake_session::screen::TradeOffer {
                        name: Text(name(r.unit)),
                        adjustable: r.adjustable,
                        minimum: r.minimum,
                        maximum: r.maximum,
                        placed: r.placed,
                        cost: r.cost,
                    })
                    .collect(),
                counts: rows.iter().map(|r| r.placed).collect(),
                top: app.hud.as_ref().map_or(0, |h| {
                    if h.status_bar_shown() {
                        h.status.rect.bottom
                    } else {
                        h.status.rect.top
                    }
                }),
            };
            info!(
                "net: untr opens at tick {} (local time {}): {:?}",
                app.sim.current_tick,
                app.game_speed.polls(),
                rows.iter()
                    .map(|r| (
                        r.unit.to_string(),
                        r.adjustable,
                        r.placed,
                        r.minimum,
                        r.maximum,
                        r.cost
                    ))
                    .collect::<Vec<_>>()
            );
            events.push(NetEvent::UnitTrading(Box::new(trading)));
        }
        let opened = offered || !events.is_empty();
        let ended = opened && !over && !app.sim.trading_time();
        if ended {
            info!(
                "net: untr: the planning time ended at tick {}",
                app.sim.current_tick
            );
            events.push(NetEvent::TradingOver);
        }
        if let Some(net) = app.net.as_mut() {
            net.trading = (opened, over || ended);
        }
        if !events.is_empty() {
            self.net_events(shell, events, event_loop);
        }
    }
}

struct MenuConsoleHost<'a> {
    scene: &'a mut Myth2Scene,
    menu: &'a mut crate::app::shell_menu::Menu,
    shell: &'a mut ShellHost,
}

impl crate::dev_console::DevConsoleHost for MenuConsoleHost<'_> {
    fn apply_cvar(
        &mut self,
        name: &str,
        value: &crate::dev_console::CvarValue,
    ) -> Result<Option<String>, String> {
        use crate::dev_console::host_common::{
            CommonConsoleContext, apply_hrtf_cvar, compute_snapped_ui_zoom, parse_reverb_cvar,
            parse_sampling_cvar, parse_sprite_filter_cvar, parse_water_mode_cvar,
        };

        let link = self
            .shell
            .audio
            .as_ref()
            .map(crate::audio_out::AudioOutput::link);
        let mut fps_override = None;
        {
            let mut common = CommonConsoleContext {
                fps_cap_override: &mut fps_override,
                resolution_scale: &mut self.shell.view.resolution_scale,
                ao_config: &mut self.shell.view.ao_config,
                audio_link: link.as_ref(),
                control_options: &mut self.shell.controls.options,
            };
            if let Some(res) = common.try_apply(name, value) {
                let note = res?;
                if let Some(cap) = fps_override {
                    self.shell.set_fps_cap_override(cap);
                }
                self.shell.args.resolution_scale = self.shell.view.resolution_scale;
                return Ok(note);
            }
        }
        match name {
            "display.night_brightness" => {
                let pct = value
                    .as_int()
                    .ok_or_else(|| "expected integer".to_owned())? as i16;
                let clamped = mandrake_conf::clamp_night_brightness(pct);
                self.shell.args.night_brightness = Some(clamped);
                Ok(None)
            }
            "display.ui_zoom" => {
                let (level, note) = compute_snapped_ui_zoom(value, self.shell.map_size())?;
                self.shell.apply_ui_zoom_level(level);
                Ok(note)
            }
            "display.frame_budget" => Ok(Some("takes effect when a map is loaded".to_owned())),
            "render.sampling" => {
                let s = parse_sampling_cvar(
                    value.as_str().ok_or_else(|| "expected string".to_owned())?,
                )?;
                self.shell.view.sampling = s;
                self.shell.args.sampling = s;
                Ok(None)
            }
            "render.sprites" => {
                let f = parse_sprite_filter_cvar(
                    value.as_str().ok_or_else(|| "expected string".to_owned())?,
                )?;
                self.shell.view.sprite_filter = Some(f);
                self.shell.args.sprite_filter = Some(f);
                Ok(None)
            }
            "render.lighting" => {
                let on = value.as_bool().ok_or_else(|| "expected bool".to_owned())?;
                self.shell.view.extras.lighting = on;
                self.shell.args.lighting = Some(if on {
                    crate::args::Lighting::On
                } else {
                    crate::args::Lighting::Off
                });
                Ok(None)
            }
            "render.fog" => {
                let on = value.as_bool().ok_or_else(|| "expected bool".to_owned())?;
                self.shell.view.extras.fog = on;
                self.shell.args.fog = Some(if on {
                    crate::args::Fog::On
                } else {
                    crate::args::Fog::Off
                });
                Ok(None)
            }
            "render.water" => {
                let mode = value.as_str().ok_or_else(|| "expected string".to_owned())?;
                let (water, maps) = parse_water_mode_cvar(mode, &self.shell.view.water_maps)?;
                self.shell.view.water = water;
                self.shell.view.water_maps = maps.clone();
                self.shell.args.water = water;
                self.shell.args.water_maps = maps;
                Ok(None)
            }
            "render.fire" => {
                let mode = value.as_str().ok_or_else(|| "expected string".to_owned())?;
                let fire = match mode {
                    "enhanced" => crate::args::Fire::Enhanced,
                    "off" => crate::args::Fire::Off,
                    _ => return Err(format!("invalid fire mode '{mode}'")),
                };
                self.shell.view.fire = fire;
                self.shell.args.fire = Some(fire);
                Ok(None)
            }
            "audio.sound_3d" => {
                let on = value.as_bool().ok_or_else(|| "expected bool".to_owned())?;
                self.shell.args.sound_3d = Some(if on {
                    crate::args::Sound3d::On
                } else {
                    crate::args::Sound3d::Off
                });
                Ok(None)
            }
            "audio.hrtf" => apply_hrtf_cvar(
                value,
                link.as_ref(),
                self.shell.args.sound_3d_enabled(),
                Some(&mut self.shell.args.hrtf),
            ),
            "audio.reverb" => {
                let mode =
                    parse_reverb_cvar(value.as_str().ok_or_else(|| "expected string".to_owned())?)?;
                self.shell.args.reverb = Some(mode);
                Ok(None)
            }
            "stream.enabled" => {
                let on = value.as_bool().ok_or_else(|| "expected bool".to_owned())?;
                self.shell.view.async_streaming = on;
                self.shell.args.async_streaming = Some(if on {
                    crate::args::AsyncStreaming::On
                } else {
                    crate::args::AsyncStreaming::Off
                });
                Ok(None)
            }
            "stream.budget_mb" => {
                let mb = value
                    .as_float()
                    .ok_or_else(|| "expected number".to_owned())?
                    .clamp(
                        crate::args::MIN_STREAM_BUDGET_MB,
                        crate::args::MAX_STREAM_BUDGET_MB,
                    );
                self.shell.view.stream_budget_mb = mb;
                self.shell.args.stream_budget_mb = Some(mb);
                Ok(None)
            }
            "render.sun_shadows"
            | "lighting.sun_azimuth"
            | "lighting.sun_elevation"
            | "lighting.sun_intensity"
            | "lighting.sun_shadow_strength"
            | "lighting.sun_softness"
            | "fog.density"
            | "fog.height" => Ok(Some(
                "per-map tuning cvar (load a map to preview live)".to_owned(),
            )),
            _ => Ok(None),
        }
    }

    fn stats(&self) -> crate::dev_console::ConsoleStats {
        crate::dev_console::ConsoleStats {
            game: "Myth II",
            map_id: "menu".to_owned(),
            map_name: "Main Menu".to_owned(),
            ..crate::dev_console::ConsoleStats::default()
        }
    }

    fn plugins(&self) -> Vec<crate::dev_console::PluginInfo> {
        installed_plugins(self.menu.game_dir())
            .into_iter()
            .map(|p| crate::dev_console::PluginInfo {
                name: mandrake_common::mac_roman::decode(mandrake_net::player_data::until_nul(
                    &p.name,
                )),
                checksum: p.checksum,
            })
            .collect()
    }

    fn sync_status(&self) -> crate::dev_console::SyncHealth {
        crate::dev_console::SyncHealth::NotApplicable
    }

    fn preset_dump_data(&self) -> crate::dev_console::PresetDumpData {
        crate::dev_console::PresetDumpData {
            game: mandrake_tag::tfl::Game::Myth2,
            mesh_id: "none".to_owned(),
            lighting: None,
            fog: None,
            fog_enabled: false,
            water_enhanced: false,
            water: None,
        }
    }

    fn save_path(&self) -> Option<std::path::PathBuf> {
        self.shell.args.conf.clone().or_else(crate::conf::in_use)
    }

    fn reload_plugins(&mut self) -> Result<String, String> {
        let count = self.menu.refresh_plugins(&self.shell.args).len();
        Ok(format!(
            "reloaded plugins from plugins/ ({count} installed plugins)"
        ))
    }

    fn plugin_registry_command(&mut self, args: &[String]) -> Result<String, String> {
        let target = crate::conf::plugins_settings_path(self.save_path().as_deref());
        match crate::plugin_fetch::apply_plugins_registry_args(
            &mut self.shell.args.plugins_settings,
            target.as_deref(),
            args,
            true,
        )? {
            crate::plugin_fetch::RegistryCommandOutcome::Status(msg) => Ok(msg),
            crate::plugin_fetch::RegistryCommandOutcome::Updated(msg) => {
                self.menu
                    .set_plugin_auto_fetch(self.shell.args.plugins_settings.auto_fetch);
                Ok(msg)
            }
            crate::plugin_fetch::RegistryCommandOutcome::RefreshRequested => {
                if self
                    .shell
                    .args
                    .plugins_settings
                    .registry_url
                    .trim()
                    .is_empty()
                {
                    return Err(
                        "no plugin registry URL configured ([plugins] registry_url is empty)"
                            .to_owned(),
                    );
                }
                self.scene
                    .plugin_fetch
                    .start_registry_refresh(&self.shell.args);
                Ok(format!(
                    "refreshing plugin registry from {}...",
                    self.shell.args.plugins_settings.registry_url.trim()
                ))
            }
        }
    }

    fn plugin_peer_uploads_command(&mut self, args: &[String]) -> Result<String, String> {
        let target = crate::conf::plugins_settings_path(self.save_path().as_deref());
        let (changed, msg) = crate::plugin_fetch::apply_plugins_peer_uploads_args(
            &mut self.shell.args.plugins_settings,
            target.as_deref(),
            args,
        )?;
        #[cfg(not(target_arch = "wasm32"))]
        if changed {
            let game_dir = self.menu.game_dir().to_path_buf();
            if let Some(net) = self
                .scene
                .app
                .as_ref()
                .and_then(|app| app.net.as_ref())
                .or(self.scene.pending_net.as_ref())
            {
                sync_host_peer_plugins_with(
                    &self.shell.args,
                    &game_dir,
                    &self.scene.peer_hash_cache,
                    &net.endpoint,
                    None,
                );
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = changed;
        Ok(msg)
    }

    fn invite_join(&mut self, target: &mandrake_conf::InviteTarget) -> Result<String, String> {
        #[cfg(target_arch = "wasm32")]
        {
            Ok(format!(
                "validated invite target ({}); open /join/<room> in the browser or pass --open-url on desktop",
                target.display_summary()
            ))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            match target {
                mandrake_conf::InviteTarget::DirectTcp { host, port } => {
                    let addr = mandrake_conf::format_host_port(host, *port);
                    self.scene.pending_invite_address = Some(addr.clone());
                    Ok(format!("joining {addr}..."))
                }
                mandrake_conf::InviteTarget::Room { .. } => {
                    let summary = target.display_summary();
                    self.scene.pending_invite_join = Some(crate::invite::PendingInviteJoin::start(
                        target.clone(),
                        self.shell.args.allow_insecure_invite_http,
                    ));
                    Ok(format!("resolving {summary}..."))
                }
            }
        }
    }
}

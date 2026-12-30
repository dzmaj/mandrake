use mandrake_common::game_options::HOST_OBSERVER;
use mandrake_net::endpoint::Host;
use mandrake_net::game_kind::GameKind;
use mandrake_net::m3::M3_HOST_OBSERVER;
use mandrake_rec::writer::NewGameData;
use mandrake_sim::Simulation;
use tracing::{info, warn};

use super::unready_players;
use crate::control::{AliasSpec, Command, Control};
use crate::owner::{Owner, boot_player_or_bot};
use crate::server::{PASSWORD_MAX, Server, say};

pub(super) struct LobbyControlCtx<'a> {
    pub(super) host: &'a mut Host,
    pub(super) owner: &'a mut Owner,
    pub(super) vets: &'a Option<Vec<u8>>,
    pub(super) now_ms: u64,
    pub(super) started: &'a mut bool,
    pub(super) preloaded: &'a mut Option<(NewGameData, Box<Simulation>)>,
    pub(super) meta_dirty: &'a mut bool,
    pub(super) plugins_dirty: &'a mut bool,
}

impl Server {
    pub(super) fn dispatch_lobby_control_requests(&mut self, ctx: LobbyControlCtx<'_>) -> bool {
        let LobbyControlCtx {
            host,
            owner,
            vets,
            now_ms,
            started,
            preloaded,
            meta_dirty,
            plugins_dirty,
        } = ctx;
        while let Some(request) = self.control.as_mut().and_then(Control::next_request) {
            let result = match &request.command {
                Command::Start { drop_unready } if !*started => {
                    match unready_players(host, self.config.kind) {
                        ids if !ids.is_empty() && !drop_unready => {
                            Err(format!("players {ids:?} aren't ready"))
                        }
                        ids => {
                            for id in ids {
                                info!("lobby: player {id} isn't ready: removed");
                                host.kick(id);
                            }
                            match self.start_loaded(host, vets) {
                                Ok(loaded) => {
                                    info!("lobby: the controller's Start");
                                    *preloaded = loaded;
                                    *started = true;
                                    Ok(serde_json::Value::Null)
                                }
                                Err(why) => {
                                    warn!("lobby: the controller's Start refused: {why}");
                                    Err(why)
                                }
                            }
                        }
                    }
                }
                Command::Trades {
                    auto,
                    templates,
                    splits,
                } => {
                    self.trades.auto = *auto;
                    self.trades.templates = templates.clone();
                    self.trades.splits = splits.clone();
                    Ok(serde_json::Value::Null)
                }
                Command::Bots { player, arg } if !*started => {
                    match self.handle_lobby_bot_command(
                        host,
                        &Owner::default(),
                        *player,
                        arg,
                        now_ms,
                    ) {
                        Ok(changed) => {
                            if changed {
                                *meta_dirty = true;
                            }
                            Ok(serde_json::Value::Null)
                        }
                        Err(why) => Err(why),
                    }
                }
                Command::Close if !*started => {
                    if let Some(control) = &mut self.control {
                        control.closed = true;
                        control.reply(&request, Ok(serde_json::Value::Null));
                    }
                    return true;
                }
                _ if *started => Err("the game is starting".to_owned()),
                command => {
                    let changed = matches!(
                        command,
                        Command::Game(_) | Command::Lock { .. } | Command::Password { .. }
                    );
                    let result = self.lobby_command(host, owner, command);
                    if changed && result.is_ok() {
                        *meta_dirty = true;
                        *plugins_dirty = true;
                    }
                    result
                }
            };
            if let Some(control) = &self.control {
                control.reply(&request, result);
            }
        }
        false
    }

    pub(crate) fn lobby_command(
        &mut self,
        host: &mut Host,
        owner: &mut Owner,
        command: &Command,
    ) -> Result<serde_json::Value, String> {
        match command {
            Command::State => {
                if let Some(control) = &mut self.control {
                    control.resend();
                }
            }
            Command::Game(change) => {
                let mut d = change.apply(host.lobby().description(), &self.game_dir)?;
                match self.config.kind {
                    GameKind::Myth2 => d.parameters.options |= HOST_OBSERVER,
                    GameKind::Myth3 => {
                        d.parameters.options &= !HOST_OBSERVER;
                        d.parameters.options |= M3_HOST_OBSERVER;
                    }
                    GameKind::Tfl => d.parameters.options &= !HOST_OBSERVER,
                }
                if change.map.is_some() && change.plugins.is_none() {
                    self.resolve_plugins_for_target_map(None, &mut d)?;
                }
                d.map_name = self.check_lobby_description(&d)?;
                info!(
                    "lobby: the controller's game: map {:?}, type {}, time limit {}",
                    String::from_utf8_lossy(&d.parameters.mesh),
                    d.parameters.game_type,
                    d.parameters.time_limit
                );
                self.description = d;
                self.set_password_flag();
                host.set_options(self.description.clone());
                let policy = self.policy();
                crate::owner::reconcile_bots_for_description_with_fill(
                    host,
                    &self.game_dir,
                    &self.description,
                    &policy,
                    &mut self.bot_fill_max,
                    0,
                    true,
                );
            }
            Command::Boot { player } => {
                if !boot_player_or_bot(host, *player, &mut self.bot_fill_max) {
                    return Err(format!("no player {player}"));
                }
                info!("the controller boots player {player}");
            }
            Command::Lock { locked } => host.set_accepting(!locked),
            Command::Password { password } => {
                if !password.is_ascii() || password.len() > PASSWORD_MAX {
                    return Err(format!(
                        "password: at most {PASSWORD_MAX} characters, ASCII only"
                    ));
                }
                self.config.game.password.clone_from(password);
                self.set_password_flag();
                owner.set_password(host, password.clone().into_bytes());
            }
            Command::Say { text, player, name } => {
                say(host, text, *player, name.as_deref())?;
            }
            Command::Anonymous { aliases } => {
                let aliases = AliasSpec::to_aliases(aliases)?;
                info!(
                    "lobby: the controller's anonymous: {}",
                    aliases.as_ref().map_or(0, Vec::len)
                );
                host.set_aliases(aliases);
            }
            Command::End | Command::Lobby => return Err("no game is running".to_owned()),
            Command::Maps
            | Command::Start { .. }
            | Command::Close
            | Command::Bots { .. }
            | Command::Trades { .. } => {
                return Err("not now".to_owned());
            }
        }
        Ok(serde_json::Value::Null)
    }
}

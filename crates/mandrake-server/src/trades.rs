//! Unit trades the server makes for a team's captain. The simulation takes a trade only from the
//! team's captain, once, during planning time, so the server sends it under the captain's player
//! index, as the host relays their own commands.

use mandrake_bot::{
    BotDifficulty, BotRng, BotWorldView, Myth2WorldView, RoleCache, plan_unit_trade,
    verify_trade_invariants,
};
use mandrake_sim::Simulation;
use mandrake_sim::net_game::TradeRow;
use serde::Deserialize;
use std::collections::BTreeSet;

/// What a captain who asks in the lobby is told.
pub const ASKED_IN_LOBBY: &str =
    "If you captain a team, its trade is made for you when the game starts.";

/// Trades to make for captains when a game starts.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Trades {
    /// For every team a person captains (the controller's `trades` command).
    pub auto: bool,
    /// Network ids of players who asked with `/autotrade` in the lobby, for this game.
    pub asked: BTreeSet<u8>,
    /// Trades to make in place of the bots' plan, for teams whose army they fit, the first that
    /// fits winning.
    pub templates: Vec<Template>,
    /// How teams share units out, for each army and team size: after a trade the server made, the
    /// captain's units are handed out the same way.
    pub splits: Vec<crate::detach::Split>,
}

/// A trade for one army, such as the one most teams make on a map.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Template {
    /// The army it is for: [`army`] of the team's trade rows.
    pub army: String,
    /// One count per trade row.
    pub counts: Vec<i16>,
    /// The fewest players a team needs for this trade to be its own (large team games trade
    /// differently).
    #[serde(default)]
    pub min_size: usize,
}

/// A team's army, as the website's trade templates name it: for each trade row in order, its unit
/// tag, count, minimum, maximum and whether it is tradable (1 or 0), `:` between them and `,`
/// between rows.
pub fn army(rows: &[TradeRow]) -> String {
    rows.iter()
        .map(|r| {
            format!(
                "{}:{}:{}:{}:{}",
                r.unit,
                r.placed,
                r.minimum,
                r.maximum,
                u8::from(r.adjustable)
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The template trade for a team of `size` players with these rows: the first that fits its army
/// and size, and that the trade dialog would allow.
fn template_counts(
    templates: &[Template],
    rows: &[TradeRow],
    size: usize,
    view: &mandrake_bot::UnitTradingView,
) -> Option<Vec<i16>> {
    if templates.is_empty() {
        return None;
    }
    let army = army(rows);
    let spent: i64 = view
        .rows
        .iter()
        .map(|r| i64::from(r.initial_count.max(0)) * i64::from(r.cost.max(0)))
        .sum();
    let budget = spent + i64::from(view.available_points.max(0));
    templates
        .iter()
        .filter(|t| t.army == army && size >= t.min_size)
        .find(|t| verify_trade_invariants(view, &t.counts, budget))
        .map(|t| t.counts.clone())
}

impl Trades {
    /// The network ids of the captains to trade for as planning begins: teams that haven't traded,
    /// whose captain asked, or a person (no bot: bots trade for themselves) with `auto`.
    pub fn due(&self, sim: &Simulation, is_bot: impl Fn(u8) -> bool) -> Vec<u8> {
        let players = &sim.engine.players;
        players
            .teams
            .iter()
            .filter(|t| t.flags & 4 == 0)
            .filter_map(|t| players.players.get(usize::try_from(t.player).ok()?))
            .filter_map(|p| u8::try_from(p.id).ok())
            .filter(|&id| self.asked.contains(&id) || (self.auto && !is_bot(id)))
            .collect()
    }
}

/// Whether a chat line asks for an automatic trade: `/autotrade` or `.autotrade`.
pub fn asks_autotrade(text: &[u8]) -> bool {
    let text = mandrake_net::player_data::until_nul(text);
    let text = String::from_utf8_lossy(text);
    let word = text.split_whitespace().next().unwrap_or("");
    matches!(
        word.to_ascii_lowercase().as_str(),
        "/autotrade" | ".autotrade"
    )
}

/// The trade the server makes for the team of `player` (a network id) when its captain asks: a
/// template that fits the team's army, or else as the server's own bots trade. Also whether it was
/// a template. The error is what to tell them.
pub fn autotrade(sim: &mut Simulation, player: u8, templates: &[Template]) -> Result<Made, String> {
    if !sim.trading_time() {
        return Err("Trades are made during planning time.".into());
    }
    // `player` is the network id, which commands carry; the engine's player table is in another
    // order, and keeps the network id in each player's `id`.
    let world = Myth2WorldView::new(sim);
    let who = world
        .resolve_player(player)
        .filter(|p| p.team >= 0)
        .ok_or("You aren't on a team.")?;
    let team = who.team;
    if !world.is_team_captain(who.player_index, team) {
        return Err("Only the team's captain can trade.".into());
    }
    let view = world
        .unit_trading_view(team)
        .ok_or("This game has no unit trading.")?;
    if view.already_applied {
        return Err("Your team has traded already.".into());
    }
    let size = sim
        .engine
        .players
        .players
        .iter()
        .filter(|p| i16::from(p.team) == team)
        .count();
    // Only the captain's own game builds the trade dialog's rows, so building them changes nothing
    // that has to stay in sync.
    let rows = sim.team_unit_trading(team).unwrap_or_default();
    let army = army(&rows);
    if let Some(counts) = template_counts(templates, &rows, size, &view) {
        return Ok(Made {
            team,
            counts,
            template: true,
            army,
        });
    }
    let world = Myth2WorldView::new(sim);
    let mut rng = BotRng::new(sim.current_tick, player);
    let counts = plan_unit_trade(
        &world,
        &mut RoleCache::default(),
        &view,
        BotDifficulty::Normal,
        &mut rng,
    )
    .ok_or("There's no trade to make.")?;
    Ok(Made {
        team,
        counts,
        template: false,
        army,
    })
}

/// A trade the server makes for a captain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Made {
    pub team: i16,
    /// One count per trade row.
    pub counts: Vec<i16>,
    /// Whether it is a template, not the bots' plan.
    pub template: bool,
    /// The team's army before the trade, as [`army`] names it.
    pub army: String,
}

/// A `UNIT_ADJUSTMENT` payload: two zero bytes, the count, and a count for each trade row.
pub fn unit_adjustment_payload(counts: &[i16]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(4 + 2 * counts.len());
    raw.extend_from_slice(&0u16.to_be_bytes());
    raw.extend_from_slice(&(counts.len() as i16).to_be_bytes());
    for &c in counts {
        raw.extend_from_slice(&c.to_be_bytes());
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autotrade_is_asked_with_a_slash_or_a_dot() {
        for yes in [
            &b"/autotrade"[..],
            b".AutoTrade",
            b"  /autotrade please\0junk",
        ] {
            assert!(asks_autotrade(yes), "{yes:?}");
        }
        for no in [&b"autotrade"[..], b"/autotrader", b"/trade", b""] {
            assert!(!asks_autotrade(no), "{no:?}");
        }
    }

    /// Commands carry network ids; the engine's player table is in another order. Here the human
    /// (network id 1) is at index 0 and not its team's captain, and the bot (network id 2) is at
    /// index 1 and captains its own team.
    #[test]
    fn players_are_found_by_network_id() {
        use mandrake_sim::players::{Player, Team};
        let mut sim = Simulation::new(0);
        sim.engine.game.state = 0;
        let player = |id, team| Player {
            flags: 0,
            field_09: 0,
            team,
            field_0b: team,
            id,
        };
        sim.engine.players.players = vec![player(1, 0), player(2, 1), player(3, 0)];
        sim.engine.players.teams = vec![
            Team {
                flags: 0,
                players: 2,
                player: 2,
            },
            Team {
                flags: 4,
                players: 1,
                player: 1,
            },
        ];
        assert_eq!(
            autotrade(&mut sim, 1, &[]),
            Err("Only the team's captain can trade.".into())
        );
        assert_eq!(
            autotrade(&mut sim, 2, &[]),
            Err("This game has no unit trading.".into())
        );
        assert_eq!(
            autotrade(&mut sim, 9, &[]),
            Err("You aren't on a team.".into())
        );
        sim.engine.game.state = 1;
        assert_eq!(
            autotrade(&mut sim, 3, &[]),
            Err("Trades are made during planning time.".into())
        );
    }

    /// Who gets a trade as planning begins: a captain who asked, or with `auto` every captain who
    /// isn't a bot; never a team that has traded.
    #[test]
    fn trades_are_due_for_captains_who_asked_or_all_people_with_auto() {
        use mandrake_sim::players::{Player, Team};
        let mut sim = Simulation::new(0);
        let player = |id, team| Player {
            flags: 0,
            field_09: 0,
            team,
            field_0b: team,
            id,
        };
        let team = |player, flags| Team {
            flags,
            players: 1,
            player,
        };
        // Captains: network id 4 (a person), 5 (a bot), 6 (a person whose team traded already).
        sim.engine.players.players = vec![player(4, 0), player(5, 1), player(6, 2), player(7, 0)];
        sim.engine.players.teams = vec![team(0, 0), team(1, 0), team(2, 4)];
        let is_bot = |id| id == 5;

        let none = Trades::default();
        assert!(none.due(&sim, is_bot).is_empty());
        let asked = Trades {
            auto: false,
            asked: [4, 7, 6].into(),
            ..Trades::default()
        };
        assert_eq!(
            asked.due(&sim, is_bot),
            vec![4],
            "7 isn't a captain; 6's team traded"
        );
        let auto = Trades {
            auto: true,
            ..Trades::default()
        };
        assert_eq!(auto.due(&sim, is_bot), vec![4]);
        let bot_asked = Trades {
            auto: true,
            asked: [5].into(),
            ..Trades::default()
        };
        assert_eq!(bot_asked.due(&sim, is_bot), vec![4, 5]);
    }

    fn row(unit: &[u8; 4], placed: i16, maximum: i16, cost: i16) -> TradeRow {
        TradeRow {
            adjustable: true,
            unit: mandrake_common::FourCC(*unit),
            placed,
            minimum: 0,
            maximum,
            cost,
        }
    }

    fn view(rows: &[TradeRow]) -> mandrake_bot::UnitTradingView {
        mandrake_bot::UnitTradingView {
            available_points: 0,
            rows: rows
                .iter()
                .map(|r| mandrake_bot::UnitTradeRowView {
                    monster_def_index: 0,
                    cost: i32::from(r.cost),
                    initial_count: r.placed,
                    min_count: r.minimum,
                    max_count: r.maximum,
                    tradable: r.adjustable,
                })
                .collect(),
            already_applied: false,
        }
    }

    #[test]
    fn the_army_is_named_as_the_website_names_it() {
        let rows = [row(b"dwar", 2, 4, 6), row(b"wam1", 8, 16, 2)];
        assert_eq!(army(&rows), "dwar:2:0:4:1,wam1:8:0:16:1");
    }

    /// The first template for the army that the team is large enough for, and that keeps to the
    /// rows' limits and the budget (2 dwarves and 8 warriors: 28 points).
    #[test]
    fn a_template_must_fit_the_army_the_team_and_the_budget() {
        let rows = [row(b"dwar", 2, 4, 6), row(b"wam1", 8, 16, 2)];
        let t = |army: &str, counts: Vec<i16>, min_size| Template {
            army: army.into(),
            counts,
            min_size,
        };
        let ours = "dwar:2:0:4:1,wam1:8:0:16:1";
        let templates = [
            t("dwar:2:0:4:1", vec![3], 0),
            t(ours, vec![4, 2], 3),
            t(ours, vec![5, 0], 0),
            t(ours, vec![3, 6], 0),
            t(ours, vec![1, 11], 0),
        ];
        let v = view(&rows);
        assert_eq!(
            template_counts(&templates, &rows, 3, &v),
            Some(vec![4, 2]),
            "large teams get theirs"
        );
        assert_eq!(
            template_counts(&templates, &rows, 1, &v),
            Some(vec![1, 11]),
            "5 dwarves is past the row's most, 3 and 6 over budget"
        );
        assert_eq!(template_counts(&[], &rows, 1, &v), None);
    }

    #[test]
    fn the_payload_is_the_one_the_bots_send() {
        let counts = [3, 0, -2, 7];
        let bot = mandrake_bot::encode_unit_adjustment(5, &counts).expect("a packet");
        assert_eq!(unit_adjustment_payload(&counts), bot.raw_payload);
        assert_eq!(
            bot.command_type.to_u8(),
            mandrake_rec::CommandType::UnitAdjustment.to_u8()
        );
    }
}

//! Units the server hands out for a team's captain once the trade it made for the team has gone
//! through, as teams with the same army shared them out in recorded games (the website's unit splits, mined from films).
//! Sent as the captain's own DETACH commands, as the host relays them.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use mandrake_common::FourCC;
use mandrake_sim::Simulation;
use serde::Deserialize;

/// How teams with one army, of one size, shared their units out in recorded games.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Split {
    /// The army: [`crate::trades::army`] of the team's trade rows before the trade.
    pub army: String,
    /// Players on the team.
    pub size: usize,
    /// The captain first, then teammates from most units to fewest: unit name to the average count
    /// each had a minute into the game.
    pub roles: Vec<BTreeMap<String, f64>>,
}

/// A unit one of a team's players has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// The monster's identifier, as commands name it.
    pub id: i16,
    /// The engine index of the player who has it.
    pub owner: i16,
    /// The monster's name, as the website's splits name it.
    pub name: String,
}

/// A team as the server shares its units out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Team {
    /// Engine player indexes.
    pub captain: i16,
    /// Teammates who can be given units, in the engine's player order.
    pub mates: Vec<i16>,
    /// Every player on the team, those who left included.
    pub size: usize,
    pub units: Vec<Unit>,
}

/// Monster names as the website's splits have them (film-trades names monsters the same way):
/// the singular spelling, or the tag when there is none. Read from the game's tag files, for every
/// monster the map loaded.
pub fn unit_names(
    game_dir: &Path,
    plugins: &[String],
    sim: &Simulation,
) -> anyhow::Result<HashMap<FourCC, String>> {
    let plugins: Vec<&str> = plugins.iter().map(String::as_str).collect();
    let files = mandrake_tag::engine_tag_files(game_dir, &plugins);
    if !files.missing_plugins.is_empty() {
        anyhow::bail!("missing plugins {:?}", files.missing_plugins);
    }
    let vfs = mandrake_common::game_vfs();
    let archives = files
        .paths
        .iter()
        .map(|p| mandrake_tag::TagArchive::open_lazy(vfs, &p.to_string_lossy()))
        .collect::<Result<Vec<_>, _>>()?;
    let tags = |group: [u8; 4], id: FourCC| {
        archives.iter().rev().find_map(|a| {
            a.find_tag_by_id(FourCC::new(group), id)
                .and_then(|e| a.get_tag_data(e).ok())
        })
    };
    Ok(sim
        .engine
        .monster_definitions
        .iter()
        .map(|d| {
            let name =
                mandrake_sim::statistics::monster_spelling(&tags, u32::from_be_bytes(d.tag.0), 1)
                    .map(|b| mandrake_common::mac_roman::decode(&b))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| d.tag.to_string());
            (d.tag, name)
        })
        .collect())
}

/// The team's players and the units they have now, left out as film-trades leaves them out: the
/// dead, and villagers and the like (unit classes 5 and 6).
pub fn team(sim: &Simulation, team: i16, names: &HashMap<FourCC, String>) -> Option<Team> {
    let w = &sim.engine;
    let captain = w.players.teams.get(usize::try_from(team).ok()?)?.player;
    let on_team: Vec<(i16, u8)> = w
        .players
        .players
        .iter()
        .enumerate()
        .filter(|(_, p)| i16::from(p.team) == team)
        .map(|(i, p)| (i as i16, p.flags))
        .collect();
    // The engine gives nothing to a player with these flags (`detach_monster_with`).
    let mates: Vec<i16> = on_team
        .iter()
        .filter(|&&(i, flags)| i != captain && flags & 0x44 == 0)
        .map(|&(i, _)| i)
        .collect();
    let mut units = Vec::new();
    for (slot, m) in w.monsters.iter().enumerate() {
        if m.unit_key().is_none()
            || m.object.vitality <= 0
            || !on_team.iter().any(|&(i, _)| i == m.owner)
        {
            continue;
        }
        let class = usize::try_from(w.statistics.monster_unit(slot))
            .ok()
            .and_then(|u| w.statistics.units.get(u))
            .and_then(|r| r.costs)
            .map(|c| c.class);
        if matches!(class, Some(5 | 6)) {
            continue;
        }
        let Some(def) = w.monster_definitions.get(m.definition) else {
            continue;
        };
        units.push(Unit {
            id: m.identifier,
            owner: m.owner,
            name: names
                .get(&def.tag)
                .cloned()
                .unwrap_or_else(|| def.tag.to_string()),
        });
    }
    Some(Team {
        captain,
        mates,
        size: on_team.len(),
        units,
    })
}

/// The split for this army and team size, if teams like it were recorded.
pub fn split_for<'a>(splits: &'a [Split], army: &str, size: usize) -> Option<&'a Split> {
    splits
        .iter()
        .find(|s| s.army == army && s.size == size && s.roles.len() == size)
}

/// What the captain gives each teammate: for every unit name, the team's units of it shared in the
/// proportions the split's roles had (largest remainder, the captain first on ties), less what the
/// teammate has already. Teammates take the split's roles after the captain's in the engine's
/// player order. Units the split has no share for stay with the captain, and only units the captain
/// still has are given.
pub fn plan(split: &Split, team: &Team) -> Vec<(i16, Vec<i16>)> {
    let mut names: BTreeMap<&str, Vec<&Unit>> = BTreeMap::new();
    for u in &team.units {
        names.entry(&u.name).or_default().push(u);
    }
    let roles = team.mates.len() + 1;
    let mut give: BTreeMap<i16, Vec<i16>> = BTreeMap::new();
    for (name, units) in names {
        let shares: Vec<f64> = (0..roles)
            .map(|r| {
                split
                    .roles
                    .get(r)
                    .and_then(|m| m.get(name))
                    .copied()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(0.0)
            })
            .collect();
        let sum: f64 = shares.iter().sum();
        if sum <= 0.0 {
            continue;
        }
        let quotas = largest_remainder(units.len(), &shares, sum);
        let mut from_captain = units
            .iter()
            .filter(|u| u.owner == team.captain)
            .map(|u| u.id)
            .collect::<Vec<_>>()
            .into_iter();
        for (j, &mate) in team.mates.iter().enumerate() {
            let has = units.iter().filter(|u| u.owner == mate).count();
            for id in from_captain
                .by_ref()
                .take(quotas[j + 1].saturating_sub(has))
            {
                give.entry(mate).or_default().push(id);
            }
        }
    }
    team.mates
        .iter()
        .filter_map(|m| give.remove(m).map(|ids| (*m, ids)))
        .collect()
}

/// `total` shared out in proportion to `shares` (which sum to `sum`), whole numbers that add up to
/// `total`: each gets the whole part of its share, then the largest remainders one more, the
/// earliest first on ties.
fn largest_remainder(total: usize, shares: &[f64], sum: f64) -> Vec<usize> {
    let exact: Vec<f64> = shares.iter().map(|s| total as f64 * s / sum).collect();
    let mut out: Vec<usize> = exact.iter().map(|e| e.floor() as usize).collect();
    let mut left = total.saturating_sub(out.iter().sum());
    let mut order: Vec<usize> = (0..shares.len()).collect();
    order.sort_by(|&a, &b| {
        let (ra, rb) = (exact[a] - exact[a].floor(), exact[b] - exact[b].floor());
        rb.total_cmp(&ra).then(a.cmp(&b))
    });
    for i in order {
        if left == 0 {
            break;
        }
        out[i] += 1;
        left -= 1;
    }
    out
}

/// DETACH payloads giving these units to `target` (an engine player index): two zero bytes, the
/// target, the count and the identifiers, at most `max` a command (the engine takes no more).
pub fn detach_payloads(target: i16, ids: &[i16], max: usize) -> Vec<Vec<u8>> {
    ids.chunks(max.max(1))
        .map(|chunk| {
            let mut raw = Vec::with_capacity(6 + 2 * chunk.len());
            raw.extend_from_slice(&0u16.to_be_bytes());
            raw.extend_from_slice(&target.to_be_bytes());
            raw.extend_from_slice(&(chunk.len() as i16).to_be_bytes());
            for id in chunk {
                raw.extend_from_slice(&id.to_be_bytes());
            }
            raw
        })
        .collect()
}

/// The most units one DETACH can carry in this game.
pub fn detach_max(sim: &Simulation) -> usize {
    if sim.engine.formation_globals.gameplay_version > mandrake_common::game_options::GAMEPLAY_1_3 {
        0x7e
    } else {
        0x1e
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(id: i16, owner: i16, name: &str) -> Unit {
        Unit {
            id,
            owner,
            name: name.into(),
        }
    }

    fn roles(r: &[&[(&str, f64)]]) -> Vec<BTreeMap<String, f64>> {
        r.iter()
            .map(|m| m.iter().map(|(n, v)| ((*n).to_owned(), *v)).collect())
            .collect()
    }

    #[test]
    fn units_are_shared_as_the_split_has_them() {
        // Proving Grounds style: the first teammate gets about 4 Mauls, 1-2 Warriors and a Heron
        // Guard, the second 2 Mauls and a Heron Guard; the captain keeps the archers.
        let split = Split {
            army: "a".into(),
            size: 3,
            roles: roles(&[
                &[("Archer", 6.0), ("Maul", 1.0)],
                &[("Maul", 4.0), ("Warrior", 1.5), ("Heron Guard", 1.0)],
                &[("Maul", 2.0), ("Heron Guard", 1.0)],
            ]),
        };
        let mut units = Vec::new();
        let mut id = 100;
        for (name, n) in [
            ("Archer", 6),
            ("Maul", 7),
            ("Warrior", 2),
            ("Heron Guard", 2),
            ("Dwarf", 1),
        ] {
            for _ in 0..n {
                units.push(unit(id, 0, name));
                id += 1;
            }
        }
        let team = Team {
            captain: 0,
            mates: vec![3, 5],
            size: 3,
            units,
        };
        let given = plan(&split, &team);
        let count = |who: i16, name: &str| {
            given
                .iter()
                .filter(|(m, _)| *m == who)
                .flat_map(|(_, ids)| ids)
                .filter(|id| team.units.iter().any(|u| u.id == **id && u.name == name))
                .count()
        };
        assert_eq!(count(3, "Maul"), 4);
        assert_eq!(count(5, "Maul"), 2);
        assert_eq!(count(3, "Warrior"), 2);
        assert_eq!(count(3, "Heron Guard"), 1);
        assert_eq!(count(5, "Heron Guard"), 1);
        assert_eq!(count(3, "Archer") + count(5, "Archer"), 0);
        // No share for Dwarves: the captain keeps it.
        assert_eq!(count(3, "Dwarf") + count(5, "Dwarf"), 0);
        // Nobody is given a unit twice.
        let mut all: Vec<i16> = given.iter().flat_map(|(_, ids)| ids.clone()).collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 4 + 2 + 2 + 1 + 1);
    }

    #[test]
    fn what_a_teammate_has_already_counts() {
        let split = Split {
            army: "a".into(),
            size: 2,
            roles: roles(&[&[("Thrall", 2.0)], &[("Thrall", 2.0)]]),
        };
        let team = Team {
            captain: 1,
            mates: vec![0],
            size: 2,
            units: vec![
                unit(1, 1, "Thrall"),
                unit(2, 1, "Thrall"),
                unit(3, 0, "Thrall"),
                unit(4, 1, "Thrall"),
            ],
        };
        assert_eq!(plan(&split, &team), vec![(0, vec![1])]);
        // Given already: nothing more.
        let mut done = team.clone();
        done.units[0].owner = 0;
        assert!(plan(&split, &done).is_empty());
    }

    #[test]
    fn the_split_must_fit_army_and_size() {
        let s = |army: &str, size| Split {
            army: army.into(),
            size,
            roles: vec![BTreeMap::new(); size],
        };
        let splits = [s("a", 2), s("a", 3), s("b", 3)];
        assert_eq!(split_for(&splits, "a", 3), Some(&splits[1]));
        assert_eq!(split_for(&splits, "b", 2), None);
        assert_eq!(split_for(&splits, "c", 3), None);
    }

    #[test]
    fn remainders_go_to_the_largest_then_the_earliest() {
        assert_eq!(largest_remainder(7, &[1.0, 4.0, 2.0], 7.0), vec![1, 4, 2]);
        assert_eq!(largest_remainder(2, &[1.0, 1.0, 1.0], 3.0), vec![1, 1, 0]);
        assert_eq!(largest_remainder(1, &[1.5, 1.0], 2.5), vec![1, 0]);
    }

    #[test]
    fn detaches_carry_target_count_and_ids_in_commands_the_engine_takes() {
        let p = detach_payloads(2, &[7, 8, 9], 2);
        assert_eq!(
            p,
            vec![
                vec![0, 0, 0, 2, 0, 2, 0, 7, 0, 8],
                vec![0, 0, 0, 2, 0, 1, 0, 9]
            ]
        );
    }

    /// Proving Grounds with network ids 1 and 2 on a team (led by 1: a team is its leader's id) and
    /// 3 on its own, stepped into planning. `MANDRAKE_MYTH2_DIR` is a Myth II folder.
    fn proving_grounds() -> (std::path::PathBuf, Simulation, i16, u8) {
        use mandrake_net::game_description::new_game_data;
        use mandrake_net::player_data::PlayerData;

        let dir = std::path::PathBuf::from(std::env::var("MANDRAKE_MYTH2_DIR").unwrap());
        let base = mandrake_session::net::host_description(
            &mandrake_session::Text(b"Detach test".to_vec()),
            &mandrake_session::Text::default(),
            0,
        );
        let change = crate::control::GameChange {
            map: Some("83ta".to_owned()),
            teams: Some(true),
            unit_trading: Some(true),
            planning_time: Some(60),
            ..crate::control::GameChange::default()
        };
        let mut d = change.apply(&base, &dir).unwrap();
        d.plugins.remove_gameplay_versions();
        d.parameters.plugin_count = d.plugins.0.len() as u16;
        let players: Vec<PlayerData> = [1, 1, 3]
            .iter()
            .enumerate()
            .map(|(i, &team)| {
                let mut p = PlayerData::new(format!("P{i}").as_bytes(), b"", [0; 8]);
                p.team = team;
                p.net_id = i as i32 + 1;
                p
            })
            .collect();
        let game = new_game_data(&d, &players, 0).unwrap();
        let film = mandrake_net::client::film(game, &[], 0, b"Detach test");
        let mut sim = crate::game::start_sim(&film, &dir).unwrap();
        while sim.current_tick < 2 {
            sim.step();
        }
        let p = &sim.engine.players.players;
        let t = i16::from(p.iter().find(|p| p.id == 1).unwrap().team);
        assert_eq!(i16::from(p.iter().find(|p| p.id == 2).unwrap().team), t);
        let captain = sim.engine.players.teams[t as usize].player;
        let net = sim.engine.players.players[captain as usize].id as u8;
        (dir, sim, t, net)
    }

    /// On a real map: the server's trade goes through, the units get the names the website's
    /// splits use, and the captain's detaches move them.
    #[test]
    #[ignore = "needs Myth II in MANDRAKE_MYTH2_DIR"]
    fn units_are_shared_out_on_proving_grounds() {
        use mandrake_rec::{CommandPacket, CommandType};

        let (dir, mut sim, t, net) = proving_grounds();
        assert!(sim.trading_time());
        let trade = crate::trades::autotrade(&mut sim, net, &[]).unwrap();
        assert_eq!(trade.team, t);
        // The website's standard army for this map.
        assert_eq!(
            trade.army,
            "trow:0:0:1:1,dwmo:4:0:6:1,wane:0:0:2:1,ogre:8:0:12:1,joun:1:0:3:1,wam1:14:0:18:1,ghol:4:0:6:1"
        );
        let at = sim.current_tick + 1;
        sim.commands_by_tick
            .entry(at)
            .or_default()
            .push(CommandPacket::parse(
                at,
                net,
                CommandType::UnitAdjustment.to_u8(),
                &crate::trades::unit_adjustment_payload(&trade.counts),
            ));
        // As the server looks: on the first tick the team shows as traded, the traded units are
        // there to share out.
        let mut ticks = 0;
        while sim.engine.players.teams[t as usize].flags & 4 == 0 {
            sim.step();
            ticks += 1;
            assert!(ticks < 10, "the trade didn't go through");
        }
        // Names read now: the trade can bring monsters the map hadn't loaded (here Trow and
        // Wights), which the server's names must cover too.
        let names = unit_names(&dir, &[], &sim).unwrap();
        let team = team(&sim, t, &names).unwrap();
        let tags: Vec<String> = sim
            .engine
            .monster_definitions
            .iter()
            .map(|d| d.tag.to_string())
            .collect();
        assert!(
            team.units.iter().all(|u| !tags.contains(&u.name)),
            "a unit without a name: {:?}",
            team.units
        );
        // Every traded unit is there (and the map's one Wight outside the trade).
        let traded: i16 = trade.counts.iter().sum();
        assert_eq!(team.units.len(), traded as usize + 1, "{:?}", trade.counts);
        assert_eq!(team.size, 2);
        assert_eq!(team.mates.len(), 1);
        let kinds: std::collections::BTreeSet<&str> =
            team.units.iter().map(|u| u.name.as_str()).collect();
        assert!(
            kinds.contains("Maul") && kinds.contains("Ghôl"),
            "{kinds:?}"
        );
        // The website's split for this army, 2 players.
        let split = Split {
            army: trade.army.clone(),
            size: 2,
            roles: roles(&[
                &[
                    ("Maul", 5.0),
                    ("Warrior", 1.5),
                    ("Heron Guard", 1.5),
                    ("Ghôl", 1.1),
                ],
                &[
                    ("Maul", 3.8),
                    ("Heron Guard", 1.3),
                    ("Warrior", 1.3),
                    ("Ghôl", 1.1),
                ],
            ]),
        };
        let given = plan(&split, &team);
        assert_eq!(given.len(), 1);
        let (mate, ids) = &given[0];
        assert!(!ids.is_empty());
        let at = sim.current_tick + 1;
        for payload in detach_payloads(*mate, ids, detach_max(&sim)) {
            sim.commands_by_tick
                .entry(at)
                .or_default()
                .push(CommandPacket::parse(
                    at,
                    net,
                    CommandType::Detach.to_u8(),
                    &payload,
                ));
        }
        for _ in 0..4 {
            sim.step();
        }
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        for id in ids {
            let m = sim.engine.monster_index_by_identifier(*id as u16).unwrap();
            assert_eq!(sim.engine.monsters[m].owner, *mate, "unit {id}");
        }
        // Shared already: nothing more to give.
        let team = super::team(&sim, t, &names).unwrap();
        assert!(plan(&split, &team).is_empty());
    }
}

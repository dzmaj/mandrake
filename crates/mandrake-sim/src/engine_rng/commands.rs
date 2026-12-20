use super::*;

pub fn monsters_are_allied(
    alliances: &crate::ally::AllianceView,
    a: (i16, u32, i16),
    b: (i16, u32, i16),
) -> bool {
    if a.0 == 5 || b.0 == 5 {
        return false;
    }
    if a.1 & 0x4000 != 0 || b.1 & 0x4000 != 0 {
        return false;
    }
    if a.2 == b.2 {
        return true;
    }
    if a.2 < 0 || b.2 < 0 {
        return false;
    }
    alliances.teams_are_allied(a.2, b.2)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetreatSource {
    pub position: (i32, i32),
    pub allied: bool,
}

pub fn point_of_retreat(
    me: (i32, i32),
    from: Option<(i32, i32)>,
    sources: &[RetreatSource],
    mesh_cells: (i32, i32),
) -> Result<(bool, (i32, i32), u16), Unmodelled> {
    let (x, y) = me;
    let (w, h) = mesh_cells;
    if w < 21 || h < 21 {
        return Err(Unmodelled::new(
            draw_site::RETREAT_SMALL_MAP,
            "generate_point_of_retreat on a map under 21 cells",
        ));
    }
    let corner = |d: i32, size: i32| if d < 0 { 0 } else { (size - 0x15).min(d) };
    let cx = corner((x >> 9) - 10, w);
    let cy = corner((y >> 9) - 10, h);
    let length = |dx: i32, dy: i32| {
        crate::projectiles::isqrt(dx.wrapping_mul(dx).wrapping_add(dy.wrapping_mul(dy)) as u32)
    };
    let (mut found, mut sx, mut sy) = (false, 0i32, 0i32);
    if let Some(p) = from {
        let (dx, dy) = (x.wrapping_sub(p.0), y.wrapping_sub(p.1));
        let len = length(dx, dy);
        if len != 0 {
            found = true;
            sx = dx.wrapping_shl(10) / len;
            sy = dy.wrapping_shl(10) / len;
        }
    }
    for s in sources {
        let (ox, oy) = s.position;
        if !(cx..cx + 21).contains(&(ox >> 9)) || !(cy..cy + 21).contains(&(oy >> 9)) {
            continue;
        }
        let (dx, dy) = (x.wrapping_sub(ox), y.wrapping_sub(oy));
        let d = length(dx, dy);
        if d == 0 {
            continue;
        }
        let shift = if s.allied { 8 } else { 10 };
        found = true;
        sx = sx.wrapping_add(dx.wrapping_shl(shift) / d);
        sy = sy.wrapping_add(dy.wrapping_shl(shift) / d);
    }
    let mut facing = crate::engine_move::arctangent(if sx | sy != 0 { sx } else { 1 }, sy);
    if let Some(p) = from {
        let away = crate::engine_move::arctangent(x.wrapping_sub(p.0), y.wrapping_sub(p.1));
        let mut d = i32::from(facing) - i32::from(away);
        if d > 0x7fff {
            d = 0x10000 - d;
        }
        if d <= -0x8000 {
            d += 0x10000;
        }
        if d < -0x2aaa {
            facing = away.wrapping_sub(0x2aaa);
        } else if d > 0x2aaa {
            facing = away.wrapping_add(0x2aaa);
        }
    }
    let t = crate::engine_move::trig_tables();
    let i = (facing.wrapping_add(0x20) >> 6) as usize;
    let px = (i32::from(t.cosine[i]) >> 2) + x;
    let py = (i32::from(t.sine[i]) >> 2) + y;
    let clamp = |v: i32, size: i32| if v < 0 { 0 } else { ((size - 1) << 9).min(v) };
    Ok((found, (clamp(px, w), clamp(py, h)), facing))
}

pub fn angular_difference(a: u16, b: u16) -> i32 {
    let d = i32::from(a.wrapping_sub(b));
    if d > 0x7fff { 0x10000 - d } else { d }
}

impl EngineWorld {
    pub fn next_formation_identifier(&mut self) -> i16 {
        let c = &mut self.formation_counter.0;
        *c = if *c == 0x7fff { 0 } else { *c + 1 };
        *c
    }

    pub fn renamed_unit(&self, unit: u32) -> u32 {
        self.renamed_unit_since(0, unit)
    }

    pub fn renamed_unit_since(&self, start: usize, unit: u32) -> u32 {
        let start = start.min(self.renamed_monsters.len());
        self.renamed_monsters[start..]
            .iter()
            .fold(unit, |u, &(old, new)| {
                if unit_key(old) == Some(u) {
                    unit_key(new).unwrap_or(u)
                } else {
                    u
                }
            })
    }

    pub fn monster_index_by_identifier(&self, id: u16) -> Option<usize> {
        if id == 0 {
            return None;
        }
        self.monsters.iter().position(|m| m.identifier as u16 == id)
    }

    pub fn monster_flags_by_identifier(&self, id: u16) -> u32 {
        self.monster_index_by_identifier(id)
            .map_or(0, |i| self.monsters[i].flags)
    }

    pub(super) fn monsters_in_cells(
        &self,
        me: usize,
        xs: (i32, i32),
        ys: (i32, i32),
    ) -> Vec<usize> {
        let mut v: Vec<(i32, i32, std::cmp::Reverse<u64>, usize)> = self
            .monsters
            .iter()
            .enumerate()
            .filter(|(i, m)| *i != me && m.identifier != 0 && !m.object.no_shape)
            .map(|(i, m)| {
                let r = std::cmp::Reverse(m.cell_link);
                (m.position.1 >> 9, m.position.0 >> 9, r, i)
            })
            .filter(|&(cy, cx, _, _)| (ys.0..=ys.1).contains(&cy) && (xs.0..=xs.1).contains(&cx))
            .collect();
        v.sort();
        v.into_iter().map(|(_, _, _, i)| i).collect()
    }

    pub fn nearest_monster(
        &self,
        me: usize,
        xs: (i32, i32),
        ys: (i32, i32),
        keep: impl Fn(&EngineMonster) -> bool,
    ) -> Option<usize> {
        let (x, y) = self.monsters[me].position;
        let mut best: Option<(i32, usize)> = None;
        for i in self.monsters_in_cells(me, xs, ys) {
            let o = &self.monsters[i];
            if !keep(o) {
                continue;
            }
            let d = crate::engine_move::distance2d(x - o.position.0, y - o.position.1);
            if best.is_none_or(|(b, _)| d < b) {
                best = Some((d, i));
            }
        }
        best.map(|(_, i)| i)
    }

    pub fn first_monster(
        &self,
        me: usize,
        xs: (i32, i32),
        ys: (i32, i32),
        keep: impl Fn(&EngineMonster) -> bool,
    ) -> Option<usize> {
        self.monsters_in_cells(me, xs, ys)
            .into_iter()
            .find(|&i| keep(&self.monsters[i]))
    }

    pub fn order_movement(
        &mut self,
        monsters: &[usize],
        point: (i32, i32),
        flags: u16,
        action: i32,
    ) -> Result<(), Unmodelled> {
        self.order_waypoints(monsters, &[point], flags, action)
    }

    pub fn order_waypoints(
        &mut self,
        monsters: &[usize],
        points: &[(i32, i32)],
        flags: u16,
        action: i32,
    ) -> Result<(), Unmodelled> {
        self.movement_command(
            monsters,
            points,
            MovementHeader {
                flags,
                formation: 0,
                facing: 0,
            },
            action,
        )
    }

    pub fn local_team(&self) -> i16 {
        self.players
            .players
            .get(usize::try_from(self.local_player).unwrap_or(usize::MAX))
            .map_or(-i16::from(self.mode != 0), |p| i16::from(p.team))
    }

    pub fn evaluate_local_team_monster_for_selection(&self, i: usize) -> Result<u32, Unmodelled> {
        let m = &self.monsters[i];
        let def = &self.monster_definitions[m.definition];
        let local = u32::from(m.owner == self.local_player);
        let mut e = if self.players.local_without_team(self.local_player) {
            4 * local + 1
        } else {
            5 * local
        };
        if m.flags & 0x1000_0000 != 0 || self.mode == 0 {
            e &= !1;
        }
        e |= 2;
        if m.flags_8 & 0x1000 != 0 || def.field_1b6 == 5 {
            e &= if def.flags & 0x0200_0000 != 0 { !3 } else { !1 };
        }
        Ok(e)
    }

    pub fn local_movement_header(
        &self,
        selection: &[usize],
        facing: Option<u16>,
    ) -> Result<MovementHeader, Unmodelled> {
        let mut header = MovementHeader::default();
        if let Some(f) = facing {
            header.flags = 0x10;
            header.facing = f;
        }
        self.selection_formation(selection, &mut header)?;
        Ok(header)
    }

    pub fn assign_formation(
        &mut self,
        selection: &[usize],
        formation: i16,
    ) -> Result<i16, Unmodelled> {
        let team = self.local_team();
        let (mut best, mut most, mut counts) = (formation, 0u32, [0u32; 10]);
        for &i in selection {
            if self.monsters[i].team != team
                || self.evaluate_local_team_monster_for_selection(i)? & 1 == 0
            {
                continue;
            }
            let old = self.monsters[i].formation.preferred;
            if let Some(c) = usize::try_from(old).ok().and_then(|k| counts.get_mut(k)) {
                *c += 1;
                if *c > most {
                    (best, most) = (old, *c);
                }
            }
            self.monsters[i].formation.preferred = formation;
        }
        Ok(best)
    }

    pub fn selection_formation(
        &self,
        selection: &[usize],
        header: &mut MovementHeader,
    ) -> Result<(), Unmodelled> {
        let team = self.local_team();
        let (mut n, mut counts) = (0i32, [0i32; 10]);
        for &i in selection {
            if self.evaluate_local_team_monster_for_selection(i)? & 1 == 0
                || self.monsters[i].team != team
            {
                continue;
            }
            n += 1;
            if let Some(c) = usize::try_from(self.monsters[i].formation.preferred)
                .ok()
                .and_then(|k| counts.get_mut(k))
            {
                *c += 1;
            }
        }
        if let Some(k) = (0..10).rev().find(|&k| counts[k] == n) {
            header.flags |= 8;
            header.formation = k as i16;
            return Ok(());
        }
        let Some(&first) = selection.first() else {
            return Ok(());
        };
        let max = if self.formation_globals.gameplay_version > game_options::GAMEPLAY_1_3 {
            0x7e
        } else {
            0x1e
        };
        let mut taken = vec![false; selection.len()];
        let mut list = vec![first];
        let mut r = 0;
        while r < list.len() {
            let p = self.monsters[list[r]].position;
            for (c, &m) in selection.iter().enumerate() {
                if taken[c] {
                    continue;
                }
                let q = self.monsters[m].position;
                let (dx, dy) = (p.0.wrapping_sub(q.0), p.1.wrapping_sub(q.1));
                let d2 = dx.wrapping_mul(dx).wrapping_add(dy.wrapping_mul(dy));
                if d2 <= 0x18f_ffff && list.len() < max {
                    taken[c] = true;
                    list.push(m);
                }
            }
            r += 1;
        }
        if list.len() < selection.len() {
            header.flags |= 8;
            header.formation = 0;
        }
        Ok(())
    }

    pub fn local_move_click(
        &self,
        waypoints: &mut Vec<(i32, i32)>,
        selection: &[usize],
        click: MoveClick,
        facing: Option<u16>,
        add_waypoint: bool,
    ) -> Result<Option<LocalCommand>, Unmodelled> {
        if selection.is_empty() {
            return Ok(None);
        }
        let mut header = MovementHeader::default();
        if let Some(f) = facing {
            header.flags = 0x10;
            header.facing = f;
        }
        let point = match click {
            MoveClick::LocalSprite => {
                if facing.is_some() {
                    waypoints.clear();
                    return Ok(Some((header, Vec::new())));
                }
                if waypoints.is_empty() {
                    return Ok(None);
                }
                header.flags = 0x41;
                return Ok(Some((header, std::mem::take(waypoints))));
            }
            MoveClick::Ground(x, y) => (x, y),
        };
        let near = waypoints.iter().position(|w| {
            crate::engine_move::distance2d(w.0.wrapping_sub(point.0), w.1.wrapping_sub(point.1))
                <= 0x1ff
        });
        let send = match near {
            Some(k) => {
                header.flags |= if k != 0 { 3 } else { 1 };
                true
            }
            None => {
                if waypoints.len() <= 3 {
                    waypoints.push(point);
                }
                !add_waypoint
            }
        };
        self.selection_formation(selection, &mut header)?;
        if !send {
            return Ok(None);
        }
        Ok(Some((header, std::mem::take(waypoints))))
    }

    #[allow(clippy::type_complexity)]
    pub fn pair_local_movement(
        &self,
        selection: &[usize],
        points: &[(i32, i32)],
        header: MovementHeader,
    ) -> Result<Option<(Vec<usize>, (i32, i32))>, Unmodelled> {
        let list: Vec<usize> = selection.iter().take(0x7e).copied().collect();
        let centre = self.centerpoint(&list);
        let places: Vec<Option<usize>> = list.iter().map(|&m| Some(m)).collect();
        let (dest, _) =
            self.destinations_about(&places, points, header, centre, self.local_player)?;
        let from: Vec<(i32, i32)> = list.iter().map(|&m| self.monsters[m].position).collect();
        Ok(
            crate::monster_matching::match_with_destinations(&from, &dest[0])
                .map(|order| (order.iter().map(|&k| list[k]).collect(), centre)),
        )
    }

    pub fn pair_local_targets(&self, attackers: &[usize], targets: &[usize]) -> Option<Vec<usize>> {
        let (a, t): (Vec<usize>, Vec<usize>) = (
            attackers.iter().take(0x7e).copied().collect(),
            targets.iter().take(0x7e).copied().collect(),
        );
        let from: Vec<(i32, i32)> = a.iter().map(|&m| self.monsters[m].position).collect();
        let to: Vec<(i32, i32)> = t.iter().map(|&m| self.monsters[m].position).collect();
        crate::monster_matching::match_with_targets(&from, &to)
            .map(|pairs| pairs.iter().map(|&k| t[k]).collect())
    }

    pub fn monsters_are_allied(&self, a: usize, b: usize) -> bool {
        let (ma, mb) = (&self.monsters[a], &self.monsters[b]);
        let defs = &self.monster_definitions;
        monsters_are_allied(
            &self.alliance_view(),
            (defs[ma.definition].field_1b6, ma.flags_8, ma.team),
            (defs[mb.definition].field_1b6, mb.flags_8, mb.team),
        )
    }

    pub fn teams_are_allied(&self, a: i16, b: i16) -> bool {
        self.alliances
            .teams_are_allied(a, b, self.players.teams.len())
    }

    pub fn alliance_view(&self) -> crate::ally::AllianceView {
        crate::ally::AllianceView {
            alliances: self.alliances,
            teams: self.players.teams.len(),
        }
    }

    pub fn ally_with_team(&mut self, a: i16, b: i16, allied: bool) {
        let teams = self.players.teams.len();
        let Some(c) = self
            .alliances
            .ally_with_team(a, b, allied, teams, self.game_options)
        else {
            return;
        };
        if a == self.local_team() {
            self.game.game_sound_requests.push(if allied {
                crate::ally::GAME_SOUND_ALLIED
            } else {
                crate::ally::GAME_SOUND_ALLIANCE_BROKEN
            });
        }
        self.alliance_changes.push(c);
    }

    pub fn break_all_alliances(&mut self) {
        if self.alliances.break_all(self.players.teams.len())
            && self.game_options & mandrake_common::game_options::ALLIANCES != 0
        {
            self.game
                .game_sound_requests
                .push(crate::ally::GAME_SOUND_ALLIANCE_BROKEN);
        }
    }

    pub fn generate_point_of_retreat(
        &self,
        m: usize,
        from: Option<(i32, i32)>,
    ) -> Result<(bool, (i32, i32), u16), Unmodelled> {
        let sources: Vec<RetreatSource> = self
            .monsters
            .iter()
            .enumerate()
            .filter(|(_, o)| !o.object.no_shape && o.object.flags & 0x400 != 0)
            .map(|(o, other)| RetreatSource {
                position: other.position,
                allied: self.monsters_are_allied(m, o),
            })
            .collect();
        point_of_retreat(self.monsters[m].position, from, &sources, self.mesh_cells)
    }

    pub fn retreat_command(&mut self, monsters: &[usize], player: i16) -> Result<(), Unmodelled> {
        for &m in monsters {
            if self.monsters[m].flags_8 & 0x4100 != 0 {
                continue;
            }
            let (found, point, facing) = self.generate_point_of_retreat(m, None)?;
            if found {
                self.pending_orders.push(MovementOrder {
                    monster: m,
                    waypoints: vec![point],
                    flags: 0,
                    facing,
                    action: player,
                });
            }
        }
        Ok(())
    }

    pub fn general_command(
        &mut self,
        monsters: &[usize],
        kind: u16,
        player: i16,
        rng: &mut EngineRng,
        time: i32,
    ) -> Result<(), Unmodelled> {
        self.apply_pending_orders()?;
        let local = self.local_player;
        self.execute_general_command(monsters, kind, i32::from(player), local, rng, time)
    }

    pub fn execute_general_command(
        &mut self,
        monsters: &[usize],
        kind: u16,
        source: i32,
        player: i16,
        rng: &mut EngineRng,
        time: i32,
    ) -> Result<(), Unmodelled> {
        let monsters: Vec<usize> = monsters.iter().take(0x7e).copied().collect();
        let kept = self.filter_command_monsters(&monsters, source, player);
        let source = source as i16;
        match kind {
            0 => self.command_flags(&kept, true, false, false),
            1 => self.scatter_command(&kept, source),
            2 => self.retreat_command(&kept, source),
            3 => self.command_flags(&kept, false, false, true),
            4 => self.command_flags(&kept, false, true, false),
            5 => kept
                .iter()
                .try_for_each(|&m| self.make_monster_taunt(m, rng, time)),
            6 => kept
                .iter()
                .try_for_each(|&m| self.make_monster_celebrate(m, rng, time)),
            _ => Ok(()),
        }
    }

    pub fn set_monster_magical_invisibility(&mut self, i: usize, on: bool) {
        let local_team = self.local_team();
        let m = &mut self.monsters[i];
        if on {
            m.object.flags = (m.object.flags & 0xcfff_ffff) | 0x20_0000;
            m.flags_8 |= 0x1c;
            m.object.flags |= if m.team == local_team {
                0x1000_0000
            } else {
                0x2000_0000
            };
        } else {
            m.object.flags &= 0xcfdf_ffff;
            m.flags_8 &= 0xffff_ffe3;
        }
    }

    pub fn make_monster_taunt(
        &mut self,
        i: usize,
        rng: &mut EngineRng,
        time: i32,
    ) -> Result<(), Unmodelled> {
        let m = &self.monsters[i];
        if self.formation_globals.gameplay_version > game_options::GAMEPLAY_1_5
            && (m.identifier == 0 || m.flags & 0x4000_0000 != 0)
        {
            return Ok(());
        }
        let id = m.identifier;
        self.combat_mut(i).pending = -1;
        if !(11..=14).contains(&self.monsters[i].mode) {
            let r = u32::from(rng.draw(draw_site::PANIC));
            let state = 3 + ((r * 3) >> 16) as i8;
            if self.movers.get(i).is_none_or(Option::is_none) {
                self.ensure_mover(i)?;
            }
            let seq_before = self.monster_creation_seq(i);
            let Some(mut mv) = self.movers.get_mut(i).and_then(Option::take) else {
                return Err(Unmodelled::new(
                    draw_site::PANIC_NO_MOVER,
                    format!("monster {id} taunts without a movement model"),
                ));
            };
            let prev_active = self.active_mover_monster;
            self.active_mover_monster = Some(i);
            let mut actions = self.map_actions.take();
            let mut host = crate::engine_attack::NoHost;
            let mut hooks = WorldHooks {
                world: self,
                actions: &mut actions,
                rng,
                monster: i,
                time,
                host: &mut host,
            };
            let done = mv.set_mode(MoveMode::Taunting, ModeState::Value(state), &mut hooks);
            self.active_mover_monster = prev_active;
            self.restore_map_actions(actions);
            if self.monsters.get(i).is_some_and(|m| m.identifier != 0)
                && self.monster_creation_seq(i) == seq_before
            {
                self.movers[i] = Some(mv);
            }
            done?;
        }
        let m = &mut self.monsters[i];
        if m.flags_8 & 0x4_0000 != 0 && self.game.winner == -1 {
            m.flags_8 &= !0x4_0000;
        }
        Ok(())
    }

    pub fn make_monster_celebrate(
        &mut self,
        i: usize,
        rng: &mut EngineRng,
        time: i32,
    ) -> Result<(), Unmodelled> {
        if (11..=14).contains(&self.monsters[i].mode) {
            return Ok(());
        }
        let id = self.monsters[i].identifier;
        let r = rng.draw(draw_site::CELEBRATE);
        let state = celebration_runs(r);
        if self.movers.get(i).is_none_or(Option::is_none) {
            self.ensure_mover(i)?;
        }
        let seq_before = self.monster_creation_seq(i);
        let Some(mut mv) = self.movers.get_mut(i).and_then(Option::take) else {
            return Err(Unmodelled::new(
                draw_site::CELEBRATE_NO_MOVER,
                format!("monster {id} celebrates without a movement model"),
            ));
        };
        let prev_active = self.active_mover_monster;
        self.active_mover_monster = Some(i);
        let mut actions = self.map_actions.take();
        let mut host = crate::engine_attack::NoHost;
        let mut hooks = WorldHooks {
            world: self,
            actions: &mut actions,
            rng,
            monster: i,
            time,
            host: &mut host,
        };
        let done = mv.set_mode(
            MoveMode::Celebrating,
            ModeState::Value(state as _),
            &mut hooks,
        );
        self.active_mover_monster = prev_active;
        self.restore_map_actions(actions);
        if self.monsters.get(i).is_some_and(|m| m.identifier != 0)
            && self.monster_creation_seq(i) == seq_before
        {
            self.movers[i] = Some(mv);
        }
        done
    }

    pub(crate) fn set_monster_holding_mode(
        &mut self,
        i: usize,
        rng: &mut EngineRng,
        time: i32,
    ) -> Result<(), Unmodelled> {
        let Some(mut mv) = self.movers.get_mut(i).and_then(Option::take) else {
            self.monsters[i].mode = 6;
            return Ok(());
        };
        let mut actions = self.map_actions.take();
        let mut host = crate::engine_attack::NoHost;
        let mut hooks = WorldHooks {
            world: self,
            actions: &mut actions,
            rng,
            monster: i,
            time,
            host: &mut host,
        };
        let done = mv.set_mode(MoveMode::Holding, ModeState::Value(0), &mut hooks);
        self.restore_map_actions(actions);
        self.movers[i] = Some(mv);
        done
    }

    pub(crate) fn set_monster_action_holding_for_attack(
        &mut self,
        i: usize,
        rng: &mut EngineRng,
        time: i32,
    ) -> Result<(), Unmodelled> {
        if self.formation_globals.gameplay_version > 0x6ad {
            self.set_monster_holding_mode(i, rng, time)
        } else {
            self.monsters[i].mode = 6;
            if let Some(Some(mv)) = self.movers.get_mut(i) {
                mv.mode = MoveMode::Holding;
            }
            Ok(())
        }
    }

    pub fn execute_inventory_command(
        &mut self,
        unit_ids: &[u16],
        projectile_definition: i16,
        slot: i16,
        player: i16,
        rng: &mut EngineRng,
        time: i32,
    ) -> Result<(), Unmodelled> {
        let max = if self.formation_globals.gameplay_version > game_options::GAMEPLAY_1_3 {
            0x7e
        } else {
            0x1e
        };
        let monsters: Vec<usize> = unit_ids
            .iter()
            .take(max)
            .filter_map(|&id| self.monster_index_by_identifier(id))
            .collect();
        let filtered = self.filter_command_monsters(&monsters, -1, player);
        if filtered.is_empty() {
            return Ok(());
        }
        let target_proj = if slot == -1 {
            None
        } else {
            let Some(tag) = self.projectile_definition_by_index(projectile_definition) else {
                return Ok(());
            };
            Some(tag)
        };
        for m in filtered {
            self.switch_inventory_slot(m, target_proj, slot, rng, time)?;
        }
        Ok(())
    }

    pub fn execute_inventory_drop_command(
        &mut self,
        unit_ids: &[u16],
        projectile_definition: i16,
        slot: i16,
        player: i16,
        rng: &mut EngineRng,
        time: i32,
    ) -> Result<(), Unmodelled> {
        let max = if self.formation_globals.gameplay_version > game_options::GAMEPLAY_1_3 {
            0x7e
        } else {
            0x1e
        };
        let monsters: Vec<usize> = unit_ids
            .iter()
            .take(max)
            .filter_map(|&id| self.monster_index_by_identifier(id))
            .collect();
        let filtered = self.filter_command_monsters(&monsters, -1, player);
        if filtered.is_empty() {
            return Ok(());
        }
        let target_proj = if slot == -1 {
            None
        } else {
            let Some(tag) = self.projectile_definition_by_index(projectile_definition) else {
                return Ok(());
            };
            Some(tag)
        };
        for m in filtered {
            self.drop_inventory_matching(m, target_proj, slot, rng, time)?;
        }
        Ok(())
    }

    pub fn command_flags(
        &mut self,
        monsters: &[usize],
        a: bool,
        b: bool,
        c: bool,
    ) -> Result<(), Unmodelled> {
        let version = self.formation_globals.gameplay_version;
        for &m in monsters {
            let (mode, state) = (self.monsters[m].mode, self.monsters[m].anim_state as i8);
            if mode == 8
                && state != -1
                && self
                    .attack_definition(m, i16::from(state))?
                    .is_some_and(|a| a.flags_3c & 4 != 0)
            {
                self.monsters[m].mode = 6;
                if let Some(Some(mv)) = self.movers.get_mut(m) {
                    mv.mode = MoveMode::Holding;
                }
            }
            if version > game_options::GAMEPLAY_1_3 {
                self.monsters[m].flags_8 &= !0x40000;
                self.combat_mut(m).pending = -1;
            }
            let class = self.monster_definitions[self.monsters[m].definition].field_1b6;
            let mon = &mut self.monsters[m];
            let mut f = if a {
                mon.flags | 0x0040_0040
            } else {
                (mon.flags & !0x0040_0000) | 0x40
            };
            if class == 0 || version > game_options::GAMEPLAY_1_7_2 {
                f = if b { f | 0x8000_0000 } else { f & !0x8000_0000 };
            }
            mon.flags = if c { f | 0x0080_0000 } else { f & !0x0080_0000 };
        }
        Ok(())
    }

    pub fn scatter_command(&mut self, monsters: &[usize], player: i16) -> Result<(), Unmodelled> {
        let c = self.centerpoint(monsters);
        let t = crate::engine_move::trig_tables();
        let (cw, ch) = self.mesh_cells;
        for &m in monsters {
            let (x, y) = self.monsters[m].position;
            let angle = crate::engine_move::arctangent(x.wrapping_sub(c.0), y.wrapping_sub(c.1));
            let k = (angle.wrapping_add(0x20) >> 6) as usize;
            let px = x + (i32::from(t.cosine[k]) >> 3);
            let py = y + (i32::from(t.sine[k]) >> 3);
            let clamp = |v: i32, cells: i32| if v < 0 { 0 } else { v.min((cells - 1) << 9) };
            self.pending_orders.push(MovementOrder {
                monster: m,
                waypoints: vec![(clamp(px, cw), clamp(py, ch))],
                flags: 0,
                facing: angle,
                action: player,
            });
        }
        Ok(())
    }

    pub fn centerpoint(&self, monsters: &[usize]) -> (i32, i32) {
        if monsters.is_empty() {
            return (-1, -1);
        }
        let n = monsters.len() as i32;
        let (sx, sy) = monsters.iter().fold((0i32, 0i32), |(x, y), &m| {
            let p = self.monsters[m].position;
            (x.wrapping_add(p.0), y.wrapping_add(p.1))
        });
        (sx / n, sy / n)
    }

    pub fn movement_command(
        &mut self,
        monsters: &[usize],
        points: &[(i32, i32)],
        header: MovementHeader,
        action: i32,
    ) -> Result<(), Unmodelled> {
        // The original makes these orders with player byte -1, so they take the default formation
        // definition and not the one the local player's SYNC_FORMATION gave.
        self.execute_movement_command(monsters, points, header, action, -1)
    }

    pub fn execute_movement_command(
        &mut self,
        monsters: &[usize],
        points: &[(i32, i32)],
        header: MovementHeader,
        source: i32,
        player: i16,
    ) -> Result<(), Unmodelled> {
        let monsters: Vec<usize> = monsters.iter().take(0x7e).copied().collect();
        let monsters = self.filter_command_monsters(&monsters, source, player);
        let mut points: Vec<(i32, i32)> = points.iter().take(4).copied().collect();
        if header.flags & 0x40 != 0 {
            let c = self.centerpoint(&monsters);
            if points.len() == 4 {
                points[3] = c;
            } else {
                points.push(c);
            }
        }
        let c = self.centerpoint(&monsters);
        let places: Vec<Option<usize>> = monsters.iter().map(|&m| Some(m)).collect();
        let (dest, facings) = self.destinations_about(&places, &points, header, c, player)?;
        let n = monsters.len();
        let mut by_slot: Vec<Option<usize>> = monsters.iter().map(|&m| Some(m)).collect();
        if header.flags & 8 != 0 && n > 0 {
            let first = self.monsters[monsters[0]].formation.identifier;
            let mut turn = 0i32;
            let mut keep = true;
            for (k, &m) in monsters.iter().enumerate() {
                let f = self.monsters[m].formation;
                turn += angular_difference(f.facing, facings[k]) / n as i32;
                if f.identifier != first
                    || f.formation != header.formation
                    || f.slot < 0
                    || n as i32 <= i32::from(f.slot)
                    || turn > 0x4000
                {
                    keep = false;
                    break;
                }
            }
            by_slot = vec![None; n];
            if keep {
                for &m in &monsters {
                    by_slot[self.monsters[m].formation.slot as usize] = Some(m);
                }
            } else {
                let def = self.player_formation(player);
                let line = crate::formations::formation_is_line(&def, header.formation, n as i32);
                let identifier = self.next_formation_identifier();
                let c = self.centerpoint(&monsters);
                let keys: Vec<i32> = (0..n)
                    .map(|k| {
                        let (dx, dy) = (
                            dest[0][k].0.wrapping_sub(c.0),
                            dest[0][k].1.wrapping_sub(c.1),
                        );
                        let d = dx.wrapping_mul(dx).wrapping_add(dy.wrapping_mul(dy));
                        if line { d.wrapping_neg() } else { d }
                    })
                    .collect();
                let mut order: Vec<usize> = (0..n).collect();
                crate::formations::heap_sort(&mut order, |&a, &b| keys[b].wrapping_sub(keys[a]));
                let mut taken = vec![false; n];
                for &slot in &order {
                    let (sx, sy) = dest[0][slot];
                    let mut best: Option<(i32, usize)> = None;
                    for (j, &m) in monsters.iter().enumerate() {
                        if taken[j] {
                            continue;
                        }
                        let (mx, my) = self.monsters[m].position;
                        let (dx, dy) = (sx.wrapping_sub(mx), sy.wrapping_sub(my));
                        let d = dx.wrapping_mul(dx).wrapping_add(dy.wrapping_mul(dy));
                        if best.is_none_or(|(b, _)| b > d) {
                            best = Some((d, j));
                        }
                    }
                    if let Some((_, j)) = best {
                        taken[j] = true;
                        by_slot[slot] = Some(monsters[j]);
                        self.monsters[monsters[j]].formation.slot = slot as i16;
                    }
                }
                for (k, &m) in monsters.iter().enumerate() {
                    let f = &mut self.monsters[m].formation;
                    f.identifier = identifier;
                    f.facing = facings[k];
                    f.formation = header.formation;
                }
            }
        }
        for (k, m) in by_slot.into_iter().enumerate() {
            let Some(m) = m else { continue };
            self.pending_orders.push(MovementOrder {
                monster: m,
                waypoints: dest.iter().take(points.len()).map(|d| d[k]).collect(),
                flags: header.flags,
                facing: facings[k],
                action: source as i16,
            });
        }
        Ok(())
    }

    pub fn execute_matched_movement_command(
        &mut self,
        list: &[Option<usize>],
        points: &[(i32, i32)],
        header: MovementHeader,
        centre: (i32, i32),
        source: i32,
        player: i16,
    ) -> Result<(), Unmodelled> {
        let list: Vec<Option<usize>> = list.iter().take(0x7e).copied().collect();
        let list = self.filter_command_list(&list, source, player);
        let points: Vec<(i32, i32)> = points.iter().take(4).copied().collect();
        let (dest, facings) = self.destinations_about(&list, &points, header, centre, player)?;
        for (k, m) in list.iter().enumerate() {
            let Some(m) = *m else { continue };
            self.pending_orders.push(MovementOrder {
                monster: m,
                waypoints: dest.iter().take(points.len()).map(|d| d[k]).collect(),
                flags: header.flags,
                facing: facings[k],
                action: source as i16,
            });
        }
        Ok(())
    }

    pub fn set_formation_definition_for_player(
        &mut self,
        player: i16,
        definition: crate::formations::FormationDefinition,
    ) {
        match self
            .player_formations
            .iter_mut()
            .find(|(p, _)| *p == player)
        {
            Some(r) => r.1 = definition,
            None => self.player_formations.push((player, definition)),
        }
    }

    /// The formations `player` sent, else the engine's built-in ones. The `form` tag only holds
    /// what a player broadcasts: scripted orders never use it, whatever tag a plugin brings.
    pub(crate) fn player_formation(&self, player: i16) -> crate::formations::FormationDefinition {
        self.player_formations
            .iter()
            .find(|(p, _)| *p == player && player != -1)
            .map_or(
                crate::formations::FormationDefinition::STATIC_DEFAULT,
                |(_, d)| *d,
            )
    }

    pub fn attack_location_command(
        &mut self,
        monsters: &[usize],
        flags: u16,
        point: (i32, i32, i32),
        player: i16,
    ) -> Result<(), Unmodelled> {
        self.execute_attack_location(monsters, flags, point, -1, player)
    }

    pub fn handle_attack_location_command(
        &mut self,
        source: i32,
        monsters: &[usize],
        flags: u16,
        point: (i32, i32, i32),
    ) -> Result<(), Unmodelled> {
        if source == -1 {
            return Err(Unmodelled::new(
                draw_site::ATTACK_LOCATION_COMMAND_QUEUE,
                "handle_attack_location_command: queue_outgoing_command",
            ));
        }
        let player = self.local_player;
        self.execute_attack_location(monsters, flags, point, source, player)
    }

    pub(super) fn execute_attack_location(
        &mut self,
        monsters: &[usize],
        flags: u16,
        point: (i32, i32, i32),
        source: i32,
        player: i16,
    ) -> Result<(), Unmodelled> {
        let version = self.formation_globals.gameplay_version;
        let max = if version > game_options::GAMEPLAY_1_3 {
            0x7e
        } else {
            0x1e
        };
        let monsters: Vec<usize> = monsters.iter().take(max).copied().collect();
        let monsters = self.filter_command_monsters(&monsters, source, player);
        for m in monsters {
            self.monsters[m].flags_8 &= !0x4_0000;
            self.drop_waypoints(m)?;
            self.combat_mut(m).pending = -1;
            if matches!(self.monsters[m].mode, 7 | 8) {
                continue;
            }
            self.set_target_location(m, flags, point);
        }
        Ok(())
    }

    pub(crate) fn set_target_location(&mut self, m: usize, flags: u16, point: (i32, i32, i32)) {
        let version = self.formation_globals.gameplay_version;
        let f = self.monsters[m].flags;
        if f & 0x11 == 0x11
            && self.combat(m).location == (point.0, point.1)
            && (f & 0x200 != 0) == (flags & 2 != 0)
            && (f & 0x80_0000 != 0) == (flags & 1 != 0)
        {
            return;
        }
        let c = self.combat_mut(m);
        c.location = (point.0, point.1);
        c.location_z = point.2 as i16;
        c.target = -1;
        let mon = &mut self.monsters[m];
        mon.object.flags &= !crate::collide::OBJECT_POSED;
        mon.flags = (f & 0x7f06_bf77) | if flags & 1 != 0 { 0x80_8037 } else { 0x8037 };
        let mut f8 = mon.flags_8;
        if flags & 2 != 0 {
            f8 |= 0x200;
        } else {
            f8 &= !0x200;
        }
        if version > game_options::GAMEPLAY_1_7_1 && flags & 4 != 0 {
            f8 |= 0x800_0000;
        } else {
            f8 &= !0x800_0000;
        }
        mon.flags_8 = f8 & 0xffdf_fbff;
    }

    pub fn make_monster_invisible(
        &mut self,
        m: usize,
        rng: &mut EngineRng,
        time: i32,
    ) -> Result<(), Unmodelled> {
        self.turn_off_monster_local_group(m);
        let mon = &mut self.monsters[m];
        mon.flags = (mon.flags & !0x19) | 0x4000_0000;
        mon.object.no_shape = true;
        let c = self.combat_mut(m);
        c.target = -1;
        c.attacker = -1;
        c.pending = -1;
        c.held_unit = -1;
        let mut hooks = WorldHooks {
            world: self,
            actions: &mut None,
            rng,
            monster: m,
            time,
            host: &mut crate::engine_attack::NoHost,
        };
        hooks.call_monster_died_procs(0)
    }

    pub(crate) fn start_monster_ambient_local_group(&mut self, m: usize) {
        let Some(mon) = self.monsters.get(m) else {
            return;
        };
        if mon.identifier == 0 || mon.flags & 0x4000_0000 != 0 {
            return;
        }
        let Some(local_group) = self
            .monster_definitions
            .get(mon.definition)
            .and_then(|d| d.local_projectile_group)
        else {
            return;
        };
        self.ambient_local_groups.insert(m, local_group);
        self.group_events
            .push(crate::CombatEvent::MonsterAmbientLocalGroup {
                tick: 0,
                monster: m as u32,
                local_group,
                object: mon.object.index,
                identifier: mon.object.identifier,
                point: [mon.position.0, mon.position.1, mon.object.z],
                facing: mon.facing,
                collection: mon.object.collection,
                permutation: mon.object.permutation,
            });
    }

    pub(crate) fn turn_off_monster_confusion_local_group(&mut self, m: usize) {
        if self.combat_mut(m).local_group.take().is_some() {
            self.group_events
                .push(crate::CombatEvent::MonsterLocalGroupOff {
                    tick: 0,
                    monster: m as u32,
                });
        }
    }

    pub(crate) fn turn_off_monster_ambient_local_group(&mut self, m: usize) {
        if self.ambient_local_groups.remove(&m).is_some() {
            self.group_events
                .push(crate::CombatEvent::MonsterAmbientLocalGroupOff {
                    tick: 0,
                    monster: m as u32,
                });
        }
    }

    pub(crate) fn turn_off_monster_local_group(&mut self, m: usize) {
        self.turn_off_monster_confusion_local_group(m);
        self.turn_off_monster_ambient_local_group(m);
    }

    pub fn set_monster_uncontrollable(&mut self, m: usize, on: bool) -> Result<(), Unmodelled> {
        let mon = &mut self.monsters[m];
        let was = mon.flags & 0x1000_0000 != 0;
        if was == on {
            return Ok(());
        }
        if !on {
            mon.flags &= !0x1000_0000;
            self.control_regained_statistics(m);
            return Ok(());
        }
        mon.flags |= 0x1000_0000;
        mon.flags_8 |= 0x2000_0000;
        self.control_lost_statistics(m);
        Ok(())
    }

    pub(crate) fn monster_player_control_changed(&mut self, m: usize) {
        if self.monsters[m].flags & 0x1000_0000 == 0 {
            self.control_regained_statistics(m);
            return;
        }
        if self.formation_globals.gameplay_version > game_options::GAMEPLAY_1_7_2 {
            self.monsters[m].flags_8 |= 0x2000_0000;
        }
        self.control_lost_statistics(m);
    }

    #[allow(clippy::type_complexity)]
    pub fn movement_command_destinations(
        &self,
        monsters: &[usize],
        points: &[(i32, i32)],
        header: MovementHeader,
    ) -> Result<(Vec<Vec<(i32, i32)>>, Vec<u16>), Unmodelled> {
        let c = self.centerpoint(monsters);
        let list: Vec<Option<usize>> = monsters.iter().map(|&m| Some(m)).collect();
        self.destinations_about(&list, points, header, c, self.local_player)
    }

    #[allow(clippy::type_complexity)]
    pub fn formation_destinations(
        &self,
        places: usize,
        points: &[(i32, i32)],
        header: MovementHeader,
        centre: (i32, i32),
    ) -> Result<(Vec<Vec<(i32, i32)>>, Vec<u16>), Unmodelled> {
        self.destinations_about(
            &vec![None; places],
            points,
            header,
            centre,
            self.local_player,
        )
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn destinations_about(
        &self,
        monsters: &[Option<usize>],
        points: &[(i32, i32)],
        header: MovementHeader,
        c: (i32, i32),
        player: i16,
    ) -> Result<(Vec<Vec<(i32, i32)>>, Vec<u16>), Unmodelled> {
        let n = monsters.len();
        let mut points = points.to_vec();
        if points.is_empty() {
            points.push(c);
        } else if header.flags & 0x40 != 0 {
            if points.len() == 4 {
                points[3] = c;
            } else {
                points.push(c);
            }
        }
        let last = *points.last().expect("a point");
        let facing = if header.flags & 0x10 != 0 {
            header.facing
        } else {
            crate::engine_move::arctangent(last.0.wrapping_sub(c.0), last.1.wrapping_sub(c.1))
        };
        let mut facings = vec![facing; n];
        let mut dest: Vec<Vec<(i32, i32)>> = Vec::with_capacity(points.len());
        if header.flags & 8 == 0 {
            for p in &points {
                dest.push(
                    monsters
                        .iter()
                        .map(|&m| {
                            let (x, y) = m.map_or(c, |m| self.monsters[m].position);
                            (
                                x.wrapping_sub(c.0).wrapping_add(p.0),
                                y.wrapping_sub(c.1).wrapping_add(p.1),
                            )
                        })
                        .collect(),
                );
            }
        } else {
            let k = points.len();
            for w in 0..k {
                let f = if k == 1 {
                    facing
                } else if header.flags & 1 != 0 {
                    let (a, b) = if w == 0 { (k - 1, 0) } else { (w, w - 1) };
                    crate::engine_move::arctangent(
                        points[a].0.wrapping_sub(points[b].0),
                        points[a].1.wrapping_sub(points[b].1),
                    )
                } else if w == k - 1 {
                    facing
                } else {
                    crate::engine_move::arctangent(
                        points[w + 1].0.wrapping_sub(points[w].0),
                        points[w + 1].1.wrapping_sub(points[w].1),
                    )
                };
                let mut slots = crate::formations::build_formation(
                    &self.player_formation(player),
                    self.formation_globals,
                    header.formation,
                    points[w],
                    f,
                    n as i32,
                )?;
                if slots.len() < n {
                    slots.resize(n, (points[w], f));
                }
                for (j, s) in slots.iter().enumerate().take(n) {
                    facings[j] = s.1;
                }
                dest.push(slots.into_iter().take(n).map(|s| s.0).collect());
            }
        }
        let (cw, ch) = self.mesh_cells;
        for d in &mut dest {
            for p in d.iter_mut() {
                *p = (p.0.clamp(0, (cw << 9) - 1), p.1.clamp(0, (ch << 9) - 1));
            }
        }
        Ok((dest, facings))
    }
}

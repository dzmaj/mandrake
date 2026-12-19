use super::*;

#[derive(Debug, Clone)]
pub struct MarkerCreation {
    pub mesh: MeshTag,
    unit_markers_by_id: HashMap<i16, usize>,
    tags: HashMap<([u8; 4], FourCC), Vec<u8>>,
    params: GameParameters,
    game_type: i16,
    game_options: u32,
    mode: i16,
    replay: Option<ReplayGame>,
    unit_palettes: Vec<UnitPalette>,
}

impl TagSource for MarkerCreation {
    fn tag(&self, group: [u8; 4], id: FourCC) -> Option<Vec<u8>> {
        self.tags.get(&(group, id)).cloned()
    }
}

impl MarkerCreation {
    pub fn unit_marker(&self, id: i16) -> Option<&MarkerEntry> {
        self.unit_markers_by_id
            .get(&id)
            .and_then(|&i| self.mesh.markers.get(i))
    }

    pub fn unit_marker_mut(&mut self, id: i16) -> Option<&mut MarkerEntry> {
        let &i = self.unit_markers_by_id.get(&id)?;
        self.mesh.markers.get_mut(i)
    }

    pub fn set_tag(&mut self, group: [u8; 4], id: FourCC, data: Vec<u8>) {
        self.tags.insert((group, id), data);
    }

    pub(super) fn capture(
        ctx: &MarkerContext<'_>,
        catalog: &crate::projectile_groups::ProjectileCatalog,
    ) -> Self {
        let mut tags: HashMap<([u8; 4], FourCC), Vec<u8>> = HashMap::new();
        let mut keep = |group: [u8; 4], id: FourCC| -> Option<Vec<u8>> {
            if let Some(d) = tags.get(&(group, id)) {
                return Some(d.clone());
            }
            let d = ctx.tags.tag(group, id)?;
            tags.insert((group, id), d.clone());
            Some(d)
        };
        let keep_mons = |keep: &mut dyn FnMut([u8; 4], FourCC) -> Option<Vec<u8>>,
                         mons_id: FourCC| {
            let Some(mons) = keep(*b"mons", mons_id) else {
                return;
            };
            if mons.len() >= 8 {
                keep(*b".256", fourcc(&mons, 4));
            }
            if mons.len() >= 0x88 {
                keep(*b"obje", fourcc(&mons, 0x84));
            }
            if let Some(n) = tag_ref(&mons, 0x1ac) {
                keep(*b"stli", n);
            }
        };
        let keep_unit = |keep: &mut dyn FnMut([u8; 4], FourCC) -> Option<Vec<u8>>,
                         unit_id: FourCC| {
            let Some(unit) = keep(*b"unit", unit_id).filter(|u| u.len() >= 8) else {
                return;
            };
            if let Some(core) = keep(*b"core", fourcc(&unit, 4))
                && let Ok(c) = CollectionReference::from_bytes(&core)
            {
                keep(*b".256", c.collection_tag);
            }
            keep_mons(keep, fourcc(&unit, 0));
        };
        for p in ctx.mesh.palettes.iter().filter(|p| p.marker_type == 3) {
            keep_unit(&mut keep, p.tag_id);
        }
        for p in ctx.mesh.palettes.iter().filter(|p| p.marker_type == 1) {
            let Some(scen) = ctx.tags.tag(*b"scen", p.tag_id).filter(|s| s.len() >= 0x2a) else {
                continue;
            };
            if be_i32(&scen, 0) as u32 & 8 == 0 {
                continue;
            }
            keep(*b"scen", p.tag_id);
            if let Some(core) = keep(*b"core", fourcc(&scen, 4))
                && let Ok(c) = CollectionReference::from_bytes(&core)
            {
                keep(*b".256", c.collection_tag);
            }
            keep(*b"obje", fourcc(&scen, 8));
            if let Some(proj) = tag_ref(&scen, 0x0c) {
                keep(*b"proj", proj);
            }
        }
        for p in catalog.projectiles.values() {
            if p.raw.len() >= 0x94
                && let Some(unit_id) = tag_ref(&p.raw, 0x90)
            {
                keep_unit(&mut keep, unit_id);
            }
        }
        for (_, a) in &catalog.artifacts {
            if a.len() < 0x9c {
                continue;
            }
            let flags = be_i32(a, 0) as u32;
            if flags & 4 != 0
                && let Some(target) = tag_ref(a, 0x98)
            {
                if flags & 0x8_0000 != 0 {
                    keep_unit(&mut keep, target);
                } else {
                    keep_mons(&mut keep, target);
                }
            }
        }
        let mut unit_markers_by_id = HashMap::new();
        for (i, m) in ctx.mesh.markers.iter().enumerate() {
            if m.marker_type == 3 {
                unit_markers_by_id.entry(m.marker_id).or_insert(i);
            }
        }
        Self {
            mesh: ctx.mesh.clone(),
            unit_markers_by_id,
            tags,
            params: ctx.params,
            game_type: ctx.game_type,
            game_options: ctx.game_options,
            mode: ctx.mode,
            replay: ctx.replay,
            unit_palettes: ctx.unit_palettes.clone(),
        }
    }
}

impl EngineWorld {
    pub(crate) fn initialize_monster_placements(&mut self) {
        if self.game_options & mandrake_common::game_options::UNIT_TRADING == 0
            || self.game.state != 0
        {
            return;
        }
        let Some(creation) = self.marker_creation.clone() else {
            return;
        };
        for m in creation.mesh.markers.iter().filter(|m| m.marker_type == 3) {
            if engine_palette(&creation.mesh, m).is_some_and(|p| p.flags as u16 & 8 == 0)
                && let Some(i) = self.monster_index_by_identifier(m.marker_id as u16)
            {
                self.monsters[i].flags |= 0x40_0040;
                self.monsters[i].flags_8 |= 0x80_0000;
            }
        }
    }

    pub(crate) fn new_monster_from_marker(
        &mut self,
        creation: &MarkerCreation,
        marker: &MarkerEntry,
        r: &mut EngineRng,
    ) -> Result<Option<usize>, Unmodelled> {
        self.marker_unplaced
            .insert(marker.marker_id, marker.flags & 1 != 0);
        let mut marker = marker.clone();
        if let Some(p) = self.marker_places.get(&marker.marker_id) {
            (marker.x, marker.y, marker.z, marker.yaw, marker.pitch) =
                (p.x, p.y, p.z, p.yaw, p.pitch);
        }
        let marker = &marker;
        let mut ctx = self.marker_context(creation);
        let result = ctx.new_monster(self, marker, r);
        self.monster_def_index = ctx.monster_def_index;
        result?;
        if let Some(stop) = ctx.stops.into_iter().next() {
            return Err(stop);
        }
        let made = self.monster_index_by_identifier(marker.marker_id as u16);
        if let Some(i) = made {
            self.bump_monster_creation_seq(i);
            if let Some(slot) = self.movers.get_mut(i) {
                *slot = None;
            }
            self.recreated_monsters.push(i);
            if !self.movers.is_empty() {
                self.ensure_mover(i)?;
            }
        }
        Ok(made)
    }

    pub(crate) fn new_monster_at_location(
        &mut self,
        unit: FourCC,
        player: i16,
        flags: (u32, u32),
        at: MonsterLocation,
        r: &mut EngineRng,
    ) -> Result<Option<usize>, Unmodelled> {
        let Some(row) = self
            .unit_rows
            .get(&(u32::from_be_bytes(unit.0), player))
            .copied()
        else {
            return Ok(None);
        };
        let Some(creation) = self.marker_creation.clone() else {
            return Err(Unmodelled::new(
                draw_site::NEW_MONSTER_AT_LOCATION_NO_TAGS,
                "new_monster_at_location without the load's tags",
            ));
        };
        let mut ctx = self.marker_context(&creation);
        let result = ctx.new_monster_at_location(self, unit, row, player, flags, at, r);
        self.monster_def_index = ctx.monster_def_index;
        let made = result?;
        if let Some(stop) = ctx.stops.into_iter().next() {
            return Err(stop);
        }
        if let Some(i) = made {
            self.bump_monster_creation_seq(i);
            if let Some(slot) = self.movers.get_mut(i) {
                *slot = None;
            }
            self.recreated_monsters.push(i);
            self.shown_monsters.push(i);
            if !self.movers.is_empty() {
                self.ensure_mover(i)?;
            }
        }
        Ok(made)
    }

    pub(crate) fn replacement_monster(
        &mut self,
        unit: [u8; 4],
        p: &crate::projectiles::FlightProjectile,
        r: &mut EngineRng,
    ) -> Result<Option<usize>, Unmodelled> {
        let gameplay = self.formation_globals.gameplay_version;
        let player = p.record_36;
        if gameplay <= game_options::GAMEPLAY_1_6
            || matches!(u32::from_be_bytes(unit), 0 | u32::MAX)
            || player == -1
        {
            return Ok(None);
        }
        let rf = p.record_flags;
        let flags_4 = u32::from((rf >> 5) & 1) << 28;
        let flags_8 = (u32::from(rf & 0x40) << 6) | if rf & 0x80 != 0 { 2 } else { 0 };
        let at = MonsterLocation {
            x: p.object.x,
            y: p.object.y,
            z: p.object.z,
            facing: p.facing,
        };
        let Some(n) =
            self.new_monster_at_location(FourCC::new(unit), player, (flags_4, flags_8), at, r)?
        else {
            return Ok(None);
        };
        if gameplay < 0x6a0 {
            self.monsters[n].flags |= flags_4;
            self.monsters[n].flags_8 |= flags_8;
        }
        let own_colours = self
            .players
            .players
            .get(player as usize)
            .is_some_and(|pl| pl.flags & 1 != 0);
        if !own_colours
            && let Some(o) = p.shape.as_ref()
            && self.monsters[n].object.collection == o.collection
        {
            self.monsters[n].object.permutation = o.permutation;
        }
        Ok(Some(n))
    }

    pub(crate) fn new_scenery_from_marker(
        &mut self,
        marker: usize,
        rng: &mut EngineRng,
    ) -> Result<(), Unmodelled> {
        let Some(creation) = self.marker_creation.clone() else {
            return Ok(());
        };
        let Some(m) = creation.mesh.markers.get(marker) else {
            return Ok(());
        };
        let mut ctx = self.marker_context(&creation);
        let r = ctx.new_scenery(self, marker, m, rng);
        self.monster_def_index = ctx.monster_def_index;
        r
    }

    pub(super) fn marker_context<'a>(&mut self, creation: &'a MarkerCreation) -> MarkerContext<'a> {
        MarkerContext {
            stops: Vec::new(),
            mesh: &creation.mesh,
            tags: creation,
            params: creation.params,
            monster_def_index: std::mem::take(&mut self.monster_def_index),
            game_type: creation.game_type,
            game_options: creation.game_options,
            mode: creation.mode,
            replay: creation.replay,
            players: self.players.clone(),
            unit_palettes: creation.unit_palettes.clone(),
            after_load: true,
            row_entry_player: None,
        }
    }

    pub(crate) fn marker_is_unplaced(&self, m: &MarkerEntry) -> bool {
        self.marker_unplaced
            .get(&m.marker_id)
            .copied()
            .unwrap_or(m.flags & 1 != 0)
    }

    pub(super) fn monster_placement_data(
        &mut self,
        ctx: &mut MarkerContext<'_>,
        team: i16,
    ) -> Result<(Vec<MonsterPlacement>, i16), Unmodelled> {
        let version = self.formation_globals.gameplay_version;
        let difficulty = ctx.params.difficulty;
        let palettes: Vec<_> = ctx
            .mesh
            .palettes
            .iter()
            .filter(|p| p.marker_type == 3)
            .collect();
        let mut list = [MonsterPlacement::default(); 16];
        let mut n = 0usize;
        for (index, p) in palettes.iter().enumerate() {
            let entry = ctx.unit_palettes[index];
            if entry.team != team || p.flags as u16 & 8 != 0 {
                continue;
            }
            let row = ctx.placement_row(self, p.tag_id, entry)?;
            let at = match list[..n].iter().position(|e| e.row == row.0) {
                Some(at) => at,
                None if n > 0xf => continue,
                None => {
                    n += 1;
                    list[n - 1] = MonsterPlacement {
                        palette: index as i16,
                        row: row.0,
                        cost: row.1.max(0),
                        ..MonsterPlacement::default()
                    };
                    n - 1
                }
            };
            let compatible = ctx.palette_compatible(p, draw_site::PLACEMENT_PALETTE)?;
            for m in ctx
                .mesh
                .markers
                .iter()
                .filter(|m| m.marker_type == 3 && m.palette_index == index as i16)
            {
                let e = &mut list[at];
                if p.flags as u16 & 2 != 0 {
                    e.adjustable = true;
                }
                if (version < 0x515 || m.difficulty_flags <= difficulty) && compatible {
                    e.maximum += 1;
                    if !self.marker_is_unplaced(m) {
                        e.placed += 1;
                        if p.flags as u16 & 0x12 != 2 {
                            e.minimum += 1;
                        }
                    }
                }
                if e.maximum == e.minimum {
                    e.adjustable = false;
                }
            }
            if version > 0x6ad
                && (list[at].maximum == 0
                    || (version != game_options::GAMEPLAY_1_7_1 && !list[at].adjustable))
            {
                n -= 1;
            }
        }
        let list = &mut list[..n];
        list.sort_by(|a, b| {
            b.adjustable
                .cmp(&a.adjustable)
                .then(b.cost.cmp(&a.cost))
                .then(b.maximum.cmp(&a.maximum))
                .then(if version > game_options::GAMEPLAY_1_6 {
                    b.palette.cmp(&a.palette)
                } else {
                    std::cmp::Ordering::Equal
                })
        });
        Ok((list.to_vec(), n.min(8) as i16))
    }

    pub(crate) fn placement_rows(&mut self, team: i16) -> Option<Vec<MonsterPlacement>> {
        let creation = self.marker_creation.clone()?;
        let (definitions, index) = (
            self.monster_definitions.len(),
            self.monster_def_index.clone(),
        );
        let mut ctx = self.marker_context(&creation);
        let result = self.monster_placement_data(&mut ctx, team);
        drop(ctx);
        self.monster_definitions.truncate(definitions);
        self.monster_def_index = index;
        let (mut list, count) = result.ok()?;
        list.truncate(count.max(0) as usize);
        Some(list)
    }

    pub(crate) fn adjust_unit_placement(
        &mut self,
        team: i16,
        counts: &[i16],
        r: &mut EngineRng,
        time: i32,
    ) -> Result<Vec<i16>, Unmodelled> {
        let Some(creation) = self.marker_creation.clone() else {
            return Err(Unmodelled::new(
                draw_site::ADJUST_PLACEMENT_NO_MARKERS,
                "adjust_unit_placement without the load's markers",
            ));
        };
        let mut ctx = self.marker_context(&creation);
        let result = self.adjust_unit_placement_in(&mut ctx, team, counts, r, time);
        self.monster_def_index = std::mem::take(&mut ctx.monster_def_index);
        let deleted = result?;
        if let Some(stop) = ctx.stops.into_iter().next() {
            return Err(stop);
        }
        Ok(deleted)
    }

    pub(super) fn adjust_unit_placement_in(
        &mut self,
        ctx: &mut MarkerContext<'_>,
        team: i16,
        counts: &[i16],
        r: &mut EngineRng,
        time: i32,
    ) -> Result<Vec<i16>, Unmodelled> {
        let version = self.formation_globals.gameplay_version;
        let difficulty = ctx.params.difficulty;
        let (list, count) = self.monster_placement_data(ctx, team)?;
        let state = self.game.state;
        let early = self.game.game_time.wrapping_sub(self.game.timer) < 0x1c2;
        let n = counts.len();
        if self.game_options & mandrake_common::game_options::UNIT_TRADING == 0
            || n >= 0x10
            || !(state == 0 || (state == 2 && early))
            || count as usize != n
        {
            return Ok(Vec::new());
        }
        let mut left = [0i16; 16];
        left[..n].copy_from_slice(counts);
        let list = &list[..n];
        let mut valid = true;
        let (mut spent, mut points) = (0i32, 0i32);
        for (e, &c) in list.iter().zip(counts) {
            valid &= e.minimum <= c && c <= e.maximum;
            spent += i32::from(c) * i32::from(e.cost);
            points += i32::from(e.placed) * i32::from(e.cost);
        }
        if n > 0 {
            for (e, c) in list.iter().zip(&mut left) {
                let cost = i32::from(e.cost);
                if (cost != 0 || version < 0x6a5) && cost <= points - spent {
                    let mut rest = points - spent - cost;
                    loop {
                        if e.maximum <= *c {
                            break;
                        }
                        spent += cost;
                        *c += 1;
                        let more = cost <= rest;
                        rest -= cost;
                        if !more {
                            break;
                        }
                    }
                }
            }
            if points < spent || !valid {
                return Ok(Vec::new());
            }
        }
        let palettes: Vec<_> = ctx
            .mesh
            .palettes
            .iter()
            .filter(|p| p.marker_type == 3)
            .collect();
        let mut deleted = Vec::new();
        for (index, p) in palettes.iter().enumerate() {
            let entry = ctx.unit_palettes[index];
            let compatible = ctx.palette_compatible(p, draw_site::ADJUST_PLACEMENT_PALETTE)?;
            if entry.team != team || p.flags as u16 & 8 != 0 {
                continue;
            }
            let row = ctx.placement_row(self, p.tag_id, entry)?.0;
            let at = if compatible {
                list.iter().position(|e| e.row == row)
            } else {
                None
            };
            let markers: Vec<&MarkerEntry> = ctx
                .mesh
                .markers
                .iter()
                .filter(|m| m.marker_type == 3 && m.palette_index == index as i16)
                .collect();
            let Some(at) = at else {
                if version > game_options::GAMEPLAY_1_7 {
                    for m in &markers {
                        if self.marker_is_created(m)
                            && let Some(i) = self.monster_index_by_identifier(m.marker_id as u16)
                        {
                            self.monsters[i].flags_8 &= !0x80_0000;
                        }
                    }
                }
                continue;
            };
            let in_difficulty =
                |m: &MarkerEntry| version < 0x515 || m.difficulty_flags <= difficulty;
            for m in &markers {
                if self.marker_is_created(m)
                    && let Some(i) = self.monster_index_by_identifier(m.marker_id as u16)
                {
                    self.monsters[i].flags_8 &= !0x80_0000;
                    let unit = self.statistics.monster_unit(i);
                    let hit_points = i32::from(self.monsters[i].object.vitality as i16);
                    self.statistics
                        .adjust_unit_statistics(unit, -1, -hit_points);
                    let mut actions = self.map_actions.take();
                    let done = WorldHooks {
                        world: &mut *self,
                        actions: &mut actions,
                        rng: &mut *r,
                        monster: i,
                        time,
                        host: &mut crate::engine_attack::NoHost,
                    }
                    .delete_monster();
                    self.restore_map_actions(actions);
                    done?;
                    self.set_marker_created(m, false);
                    deleted.push(m.marker_id);
                }
                if !self.marker_is_unplaced(m) {
                    if in_difficulty(m) && left[at] != 0 {
                        left[at] -= 1;
                    } else {
                        self.marker_unplaced.insert(m.marker_id, true);
                    }
                }
            }
            for m in &markers {
                if self.marker_is_unplaced(m) && in_difficulty(m) && left[at] != 0 {
                    self.marker_unplaced.insert(m.marker_id, false);
                    left[at] -= 1;
                }
            }
            self.monster_initializers.mark_unused();
            for m in &markers {
                let saved = ctx.unit_palettes[index];
                if version > game_options::GAMEPLAY_1_6 {
                    let captain = self
                        .players
                        .teams
                        .get(team as usize)
                        .map_or(-1, |t| t.player);
                    let tag = u32::from_be_bytes(p.tag_id.0);
                    if saved.row.owner != captain
                        && let Some(own) = self.unit_rows.get(&(tag, captain))
                    {
                        ctx.unit_palettes[index].row = *own;
                        ctx.unit_palettes[index].player = captain;
                        ctx.row_entry_player = Some(saved.player);
                    }
                }
                let mut marker = (*m).clone();
                marker.flags = (marker.flags & !1) | u32::from(self.marker_is_unplaced(m));
                self.set_marker_created(m, false);
                let result = ctx.new_monster(self, &marker, r);
                ctx.unit_palettes[index] = saved;
                ctx.row_entry_player = None;
                result?;
                if let Some(i) = self
                    .marker_is_created(m)
                    .then(|| self.monster_index_by_identifier(m.marker_id as u16))
                    .flatten()
                {
                    self.bump_monster_creation_seq(i);
                    let mon = &self.monsters[i];
                    if mon.flags & 0x4000_0000 == 0 && !mon.object.no_shape && m.flags & 4 == 0 {
                        if let Some(slot) = self.movers.get_mut(i) {
                            *slot = None;
                        }
                        self.recreated_monsters.push(i);
                        self.shown_monsters.push(i);
                        if !self.movers.is_empty() {
                            self.ensure_mover(i)?;
                        }
                    }
                }
            }
        }
        Ok(deleted)
    }

    pub(crate) fn detach_command(
        &mut self,
        ids: &[u16],
        target: i16,
        player: i16,
    ) -> Result<Vec<usize>, Unmodelled> {
        let max = if self.formation_globals.gameplay_version > game_options::GAMEPLAY_1_3 {
            0x7e
        } else {
            0x1e
        };
        let monsters: Vec<usize> = ids
            .iter()
            .take(max)
            .filter_map(|&id| self.monster_index_by_identifier(id))
            .collect();
        let monsters = self.filter_command_monsters(&monsters, -1, player);
        for &m in &monsters {
            self.detach_monster(m, target)?;
        }
        Ok(monsters)
    }

    pub(crate) fn detach_monster(&mut self, i: usize, player: i16) -> Result<(), Unmodelled> {
        self.detach_monster_with(i, player, false)
    }

    pub(crate) fn detach_monster_with(
        &mut self,
        i: usize,
        player: i16,
        quiet: bool,
    ) -> Result<(), Unmodelled> {
        if self.monsters[i].owner == player || player == -1 {
            return Ok(());
        }
        let Some(record) = usize::try_from(player)
            .ok()
            .and_then(|p| self.players.players.get(p))
            .copied()
        else {
            return Err(Unmodelled::new(
                draw_site::DETACH_NOT_A_PLAYER,
                format!("detach_monster: player {player} isn't a player"),
            ));
        };
        if record.flags & 0x44 != 0 {
            return Ok(());
        }
        let unit = self.statistics.monster_unit(i);
        let Some(old) = usize::try_from(unit)
            .ok()
            .and_then(|u| self.statistics.units.get(u))
            .copied()
        else {
            return Err(Unmodelled::new(
                draw_site::DETACH_NO_UNIT_ROW,
                format!("detach_monster: monster {i} has no unit row"),
            ));
        };
        let row = if self.monsters[i].flags & 0x1000_0000 != 0 {
            Some(self.statistics.tag_row(old.tag, None) as usize)
        } else {
            let mons = self.monster_definitions[self.own_definition(i)].tag;
            let mons = u32::from_be_bytes(mons.0);
            self.statistics.find_unit(player, old.tag).or_else(|| {
                self.statistics
                    .units
                    .iter()
                    .position(|u| u.owner == player && u.mons_tag == mons)
            })
        };
        let Some(row) = row else {
            return Ok(());
        };
        if row as i16 == unit {
            return Ok(());
        }
        let new = self.statistics.units[row];
        let hit_points = i32::from(self.monsters[i].object.vitality as i16);
        self.statistics.monster_detached(i, row as i16, hit_points);
        let own = self.unit_rows.get(&(new.tag, new.owner)).copied();
        if record.flags & 1 != 0 {
            let custom = own.is_some_and(|r| r.custom_core);
            let count = if custom {
                1
            } else {
                self.marker_creation
                    .as_ref()
                    .and_then(|c| {
                        let unit = c.tag(*b"unit", FourCC(new.tag.to_be_bytes()))?;
                        let core = c.tag(*b"core", fourcc(unit.get(..8)?, 4))?;
                        CollectionReference::from_bytes(&core).ok()
                    })
                    .map_or(1, |c| c.permutation_count)
            };
            if self.formation_globals.gameplay_version > game_options::GAMEPLAY_1_8_4 {
                let last = count - 1;
                let p = &mut self.monsters[i].object.permutation;
                *p = (*p).min(last);
            }
        }
        self.combat_mut(i).unit = (new.tag, new.owner);
        let local = self.local_player;
        let m = &mut self.monsters[i];
        let lost = m.owner == local;
        let gained = player == local;
        m.owner = player;
        m.team = i16::from(record.team);
        if quiet {
            return Ok(());
        }
        if lost {
            self.game
                .game_sound_requests
                .push(crate::game_state::GAME_SOUND_UNIT_LOST);
        } else if gained {
            self.game
                .game_sound_requests
                .push(crate::game_state::GAME_SOUND_UNIT_GAINED);
        }
        Ok(())
    }

    pub(super) fn marker_is_created(&self, m: &MarkerEntry) -> bool {
        self.unit_markers
            .iter()
            .any(|u| u.identifier == m.marker_id && u.created)
    }

    pub(crate) fn set_marker_created(&mut self, m: &MarkerEntry, created: bool) {
        if let Some(u) = self
            .unit_markers
            .iter_mut()
            .find(|u| u.identifier == m.marker_id)
        {
            u.created = created;
        }
    }

    pub(super) fn alloc_monster_index(&mut self) -> Option<(usize, i16)> {
        self.invalidate_monster_index();
        let index = self
            .monsters
            .iter()
            .position(|m| m.identifier == 0)
            .or((self.monsters.len() < MONSTER_CAPACITY).then_some(self.monsters.len()))?;
        let identifier = self.monster_datums | 0x8000;
        self.monster_datums = self.monster_datums.wrapping_add(1) & 0x7fff;
        Some((index, identifier as i16))
    }

    pub fn new_object_datum(&mut self) -> (i32, i16) {
        let index = if let Some(i) = self.free_objects.pop_first() {
            i
        } else {
            let i = self.next_object;
            self.next_object += 1;
            i
        };
        self.object_history.remove(&index);
        let identifier = self.object_datums | 0x8000;
        self.object_datums = self.object_datums.wrapping_add(1) & 0x7fff;
        (index, identifier as i16)
    }

    pub fn monster_counter(&self) -> u16 {
        self.monster_datums | 0x8000
    }

    pub fn object_counter(&self) -> u16 {
        self.object_datums | 0x8000
    }

    pub fn free_object_identifier(&self, index: i32, wanted: i16) -> i16 {
        let mut id = wanted;
        for o in self.filter_objects() {
            if o.index != index && o.identifier != 0 && o.identifier == id {
                id = self.object_counter() as i16;
            }
        }
        id
    }

    pub fn new_object_with(
        &mut self,
        obje: (u16, u16, i16),
        collection: FourCC,
        scale: i32,
        position: (i32, i32, i32),
        r: &mut EngineRng,
    ) -> EngineObject {
        let world = self;
        let (index, identifier) = world.new_object_datum();
        let mut o = EngineObject::new(index, collection);
        o.identifier = identifier.wrapping_neg();
        o.z = position.2;
        let c = world.cells.cell_index(position.0 >> 9, position.1 >> 9);
        let media = world.heights.get(c).map_or(0, |h| i32::from(h.1));
        if media > position.2
            && world.cells.flags[c] & 0x1800 != 0
            && world.media.pixel_is_media(position.0 >> 6, position.1 >> 6)
        {
            o.flags |= 0xc0;
        }
        let delta = i32::from(obje.2);
        let extra = if delta > 0 {
            (i32::from(r.draw(draw_site::NEW_OBJECT_SCALE)) * delta) >> 16
        } else {
            0
        };
        o.vitality = i32::from(obje.1) + extra;
        o.max_vitality = o.vitality;
        o.scale = scale;
        if obje.0 & 0x10 != 0 {
            o.flags |= 0x400;
        }
        o
    }
}

pub(super) fn marker_words(mesh_data: &[u8], mesh: &MeshTag, i: usize) -> [i16; 4] {
    let at = MeshTag::HEADER_SIZE + mesh.marker_offset as usize + i * MarkerEntry::SIZE + 0x18;
    let word = |k: usize| {
        mesh_data
            .get(at + 2 * k..at + 2 * k + 2)
            .map_or(0, |b| i16::from_be_bytes([b[0], b[1]]))
    };
    [word(0), word(1), word(2), word(3)]
}

pub(super) fn load_projectile_catalog(
    world: &mut EngineWorld,
    mesh: &MeshTag,
    mesh_data: &[u8],
    actions: Option<&MeshMapActions>,
    tags: &dyn TagSource,
) {
    let mut roots = CatalogRoots {
        groups: INTERNAL_PROJECTILE_GROUPS
            .iter()
            .map(|t| FourCC::new(*t))
            .collect(),
        projectiles: INTERNAL_PROJECTILES
            .iter()
            .map(|t| FourCC::new(*t))
            .collect(),
        ..CatalogRoots::default()
    };
    for p in actions
        .iter()
        .flat_map(|a| &a.actions)
        .filter(|r| r.tag == u32::from_be_bytes(*b"moef"))
        .flat_map(|r| &r.parameters)
        .filter(|p| p.kind == 7 && p.name == FourCC::new(*b"proj"))
    {
        roots.projectiles.extend(
            p.values
                .iter()
                .map(|&v| v as u32)
                .filter(|&v| v != u32::MAX)
                .map(|v| FourCC::new(v.to_be_bytes())),
        );
    }
    for p in actions
        .iter()
        .flat_map(|a| &a.actions)
        .flat_map(|r| &r.parameters)
    {
        let refs = p
            .values
            .iter()
            .map(|&v| v as u32)
            .filter(|&v| v != u32::MAX);
        let refs = refs.map(|v| FourCC::new(v.to_be_bytes()));
        match p.kind {
            9 => roots.groups.extend(refs),
            12 => roots.projectiles.extend(refs),
            _ => {}
        }
    }
    if let Some(m) = tags
        .tag(*b"medi", mesh.media_tag)
        .and_then(|d| mandrake_tag::media::MediaDefinition::from_bytes(mesh.media_tag, &d).ok())
    {
        roots.groups.extend(
            (0..mandrake_tag::media::MEDIA_PROJECTILE_GROUP_COUNT)
                .filter_map(|t| m.projectile_group(t)),
        );
    }
    for p in &mesh.palettes {
        match p.marker_type {
            1 => {
                let Some(scen) = tags.tag(*b"scen", p.tag_id).filter(|s| s.len() >= 0x20) else {
                    continue;
                };
                roots.projectiles.extend(tag_ref(&scen, 0x0c));
                roots.groups.extend(tag_ref(&scen, 0x18));
                roots.groups.extend(tag_ref(&scen, 0x1c));
            }
            3 => {
                if let Some(unit) = tags.tag(*b"unit", p.tag_id).filter(|u| u.len() >= 8) {
                    catalog_monster(&mut roots, fourcc(&unit, 0), tags);
                }
            }
            9 => roots.projectiles.push(p.tag_id),
            _ => {}
        }
    }
    let gameplay = world.formation_globals.gameplay_version;
    let mut catalog = std::mem::take(&mut world.catalog);
    let mut headers = |c: FourCC| {
        world.load_collection(tags, c).ok()?;
        world.collections.get(&c).cloned()
    };
    let mut read = std::collections::HashSet::new();
    loop {
        for g in std::mem::take(&mut roots.groups) {
            catalog.add_group(tags, &mut headers, g);
        }
        for p in std::mem::take(&mut roots.projectiles) {
            catalog.add_projectile(tags, &mut headers, p);
        }
        let mut new: Vec<FourCC> = catalog
            .projectiles
            .keys()
            .copied()
            .filter(|p| read.insert(*p))
            .collect();
        if new.is_empty() {
            break;
        }
        new.sort_unstable();
        for p in new {
            if let Some(d) = tags.tag(*b"proj", p) {
                if d.len() >= 0x7c
                    && let Some(a) = tag_ref(&d, 0x78)
                {
                    catalog_artifact(&mut roots, a, gameplay, tags);
                }
                if d.len() >= 0x94
                    && let Some(unit_id) = tag_ref(&d, 0x90)
                    && let Some(unit) = tags.tag(*b"unit", unit_id).filter(|u| u.len() >= 8)
                {
                    catalog_monster(&mut roots, fourcc(&unit, 0), tags);
                }
            }
        }
    }
    let teams: Vec<i16> = world
        .players
        .players
        .iter()
        .map(|p| i16::from(p.team))
        .collect();
    let order = crate::artifact_order::definition_load_order(
        mesh,
        actions,
        tags,
        gameplay,
        &teams,
        &INTERNAL_PROJECTILES,
        &INTERNAL_PROJECTILE_GROUPS,
    );
    catalog.artifacts = order.artifacts;
    catalog.order_projectiles(order.projectiles);
    catalog.collection_table0 = collection_table0_load_order(
        mesh,
        mesh_data,
        actions,
        tags,
        gameplay,
        &teams,
        &INTERNAL_PROJECTILES,
        &INTERNAL_PROJECTILE_GROUPS,
    );
    world.collection_table0_cores.clear();
    world.collection_table0_raw.clear();
    for (&collection, &owner) in &catalog.collection_table0 {
        match owner {
            crate::projectile_groups::CollectionTable0::Core(core) => {
                world.collection_table0_cores.insert(collection, core);
            }
            crate::projectile_groups::CollectionTable0::Raw => {
                world.collection_table0_raw.insert(collection);
            }
        }
    }
    roots
        .monster_local_groups
        .sort_unstable_by_key(|i| i.as_u32());
    roots.monster_local_groups.dedup();
    catalog.monster_local_groups = roots.monster_local_groups;
    world.catalog = catalog;
}

pub(super) const INTERNAL_PROJECTILE_GROUPS: [[u8; 4]; 14] = [
    *b"inhs", *b"inhe", *b"inps", *b"inpe", *b"inpd", *b"inss", *b"inse", *b"insi", *b"insd",
    *b"inti", *b"into", *b"inte", *b"inte", *b"in01",
];

pub(super) const INTERNAL_PROJECTILES: [[u8; 4]; 2] = [*b"indc", *b"inst"];

#[derive(Default)]
pub(super) struct CatalogRoots {
    groups: Vec<FourCC>,
    projectiles: Vec<FourCC>,
    monsters: std::collections::HashSet<FourCC>,
    monster_local_groups: Vec<FourCC>,
    artifacts: Vec<(FourCC, Vec<u8>)>,
}

pub(super) fn catalog_monster(roots: &mut CatalogRoots, id: FourCC, tags: &dyn TagSource) {
    if !roots.monsters.insert(id) {
        return;
    }
    let Some(mons) = tags.tag(*b"mons", id).filter(|d| d.len() >= 0x224) else {
        return;
    };
    for at in [0x194, 0x1a4, 0x3c, 0x1a0, 0x1e8, 0x1e4, 0x204, 0x210, 0x220] {
        roots.groups.extend(tag_ref(&mons, at));
    }
    let attacks = be_i16(&mons, 0x88).clamp(0, 4) as usize;
    for k in 0..attacks {
        roots
            .projectiles
            .extend(tag_ref(&mons, 0x8c + 0x40 * k + 4));
    }
    roots.projectiles.extend(tag_ref(&mons, 0x1ec));
    roots.monster_local_groups.extend(tag_ref(&mons, 0x208));
}

pub(super) fn catalog_artifact(
    roots: &mut CatalogRoots,
    id: FourCC,
    gameplay: i32,
    tags: &dyn TagSource,
) {
    if roots.artifacts.iter().any(|(t, _)| *t == id) {
        return;
    }
    let Some(arti) = tags.tag(*b"arti", id).filter(|d| d.len() >= 0xa8) else {
        return;
    };
    roots.artifacts.push((id, arti.to_vec()));
    let flags = be_i32(&arti, 0) as u32;
    if gameplay > game_options::GAMEPLAY_1_7_2 && flags & 0x2_0000 != 0 {
        for at in [0x1c, 0x20, 0x24, 0x28] {
            roots.projectiles.extend(tag_ref(&arti, at));
        }
    }
    if flags & 4 != 0
        && let Some(m) = tag_ref(&arti, 0x98)
    {
        let m = if flags & 0x8_0000 != 0 {
            tags.tag(*b"unit", m)
                .filter(|u| u.len() >= 4)
                .map_or(m, |u| fourcc(&u, 0))
        } else {
            m
        };
        catalog_monster(roots, m, tags);
    }
    if flags & 0x100 != 0
        && gameplay > game_options::GAMEPLAY_1_5_1
        && let Some(m) = tag_ref(&arti, 0x04)
    {
        catalog_monster(roots, m, tags);
    }
    roots.projectiles.extend(tag_ref(&arti, 0x58));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Table0Class {
    Media,
    Group,
    Projectile,
    Artifact,
    Monster,
    Unit,
    Scenery,
    Core,
    LocalGroup,
    MeshEffect,
    Lightning,
    Particle,
    Model,
    Geometry,
    Connector,
}

impl Table0Class {
    fn group(self) -> ([u8; 4], usize) {
        match self {
            Self::Media => (*b"medi", 0x58),
            Self::Group => (
                *b"prgr",
                mandrake_tag::projectile::PROJECTILE_GROUP_DEFINITION_SIZE,
            ),
            Self::Projectile => (
                *b"proj",
                mandrake_tag::projectile::PROJECTILE_DEFINITION_SIZE,
            ),
            Self::Artifact => (*b"arti", 0xa8),
            Self::Monster => (*b"mons", 0x224),
            Self::Unit => (*b"unit", 8),
            Self::Scenery => (*b"scen", 0x20),
            Self::Core => (*b"core", 8),
            Self::LocalGroup => (*b"lpgr", 8),
            Self::MeshEffect => (*b"meef", 0x14),
            Self::Lightning => (*b"ligh", 8),
            Self::Particle => (*b"part", 8),
            Self::Model => (*b"mode", 8),
            Self::Geometry => (*b"geom", 8),
            Self::Connector => (*b"conn", 8),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Table0WalkState {
    Loaded,
    Failed,
}

fn table0_word(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4)
        .map_or(u32::MAX, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn table0_tag(v: u32) -> FourCC {
    FourCC::new(v.to_be_bytes())
}

fn table0_named(v: u32) -> Option<FourCC> {
    (v != u32::MAX).then(|| table0_tag(v))
}

fn table0_named_nonzero(v: u32) -> Option<FourCC> {
    (v != u32::MAX && v != 0).then(|| table0_tag(v))
}

struct Table0Walk<'a> {
    tags: &'a dyn TagSource,
    gameplay: i32,
    state: HashMap<(Table0Class, FourCC), Table0WalkState>,
    table0: crate::entities::TagIdMap<crate::projectile_groups::CollectionTable0>,
}

impl Table0Walk<'_> {
    fn load(&mut self, class: Table0Class, id: FourCC) -> bool {
        match self.state.get(&(class, id)) {
            Some(Table0WalkState::Loaded) => return true,
            Some(Table0WalkState::Failed) => return false,
            None => {}
        }
        let (group, size) = class.group();
        let Some(d) = self.tags.tag(group, id).filter(|d| d.len() >= size) else {
            return false;
        };
        self.state.insert((class, id), Table0WalkState::Loaded);
        let ok = match class {
            Table0Class::Media => self.media(&d),
            Table0Class::Group => self.group(&d),
            Table0Class::Projectile => self.projectile(&d),
            Table0Class::Artifact => self.artifact(&d),
            Table0Class::Monster => self.monster(&d),
            Table0Class::Unit => self.unit(&d),
            Table0Class::Scenery => self.scenery(&d),
            Table0Class::Core => self.core(id, &d),
            Table0Class::LocalGroup => {
                self.optional(Table0Class::Core, table0_named(table0_word(&d, 4)))
            }
            Table0Class::MeshEffect => {
                self.optional(Table0Class::Core, table0_named(table0_word(&d, 0x10)))
            }
            Table0Class::Lightning => {
                self.optional(Table0Class::Core, table0_named(table0_word(&d, 4)))
            }
            Table0Class::Particle => self.particle(&d),
            Table0Class::Model => {
                self.optional(Table0Class::Geometry, table0_named(table0_word(&d, 4)))
            }
            Table0Class::Geometry => {
                self.optional(Table0Class::Core, table0_named(table0_word(&d, 4)))
            }
            Table0Class::Connector => {
                self.optional(Table0Class::Core, table0_named(table0_word(&d, 4)))
            }
        };
        if !ok {
            self.state.insert((class, id), Table0WalkState::Failed);
        }
        ok
    }

    fn optional(&mut self, class: Table0Class, id: Option<FourCC>) -> bool {
        id.is_none_or(|id| self.load(class, id))
    }

    fn present(&self, group: [u8; 4], id: Option<FourCC>) -> bool {
        id.is_none_or(|id| self.tags.tag(group, id).is_some())
    }

    fn core(&mut self, id: FourCC, d: &[u8]) -> bool {
        let coll = table0_tag(table0_word(d, 0));
        let perm_count = d.get(4..6).map_or(0, |b| i16::from_be_bytes([b[0], b[1]]));
        if perm_count <= 0 || self.tags.tag(*b".256", coll).is_none() {
            return false;
        }
        self.table0
            .entry(coll)
            .or_insert(crate::projectile_groups::CollectionTable0::Core(id));
        true
    }

    fn media(&mut self, d: &[u8]) -> bool {
        let Some(core) = table0_named(table0_word(d, 4)) else {
            return false;
        };
        if !self.load(Table0Class::Core, core) {
            return false;
        }
        let mut ok = true;
        for k in 0..mandrake_tag::media::MEDIA_PROJECTILE_GROUP_COUNT {
            ok &= self.optional(
                Table0Class::Group,
                table0_named(table0_word(d, 0x18 + 4 * k)),
            );
        }
        ok & self.optional(
            Table0Class::LocalGroup,
            table0_named_nonzero(table0_word(d, 0x64)),
        )
    }

    fn particle(&mut self, d: &[u8]) -> bool {
        let Some(core) = table0_named(table0_word(d, 4)) else {
            return false;
        };
        if !self.load(Table0Class::Core, core) {
            return false;
        }
        self.optional(
            Table0Class::LocalGroup,
            table0_named_nonzero(table0_word(d, 0x58)),
        )
    }

    fn group(&mut self, d: &[u8]) -> bool {
        let meef_ok = self.optional(
            Table0Class::MeshEffect,
            table0_named_nonzero(table0_word(d, 0x08)),
        );
        let lpgr_ok = self.optional(
            Table0Class::LocalGroup,
            table0_named_nonzero(table0_word(d, 0x10)),
        );
        if !meef_ok || !lpgr_ok {
            return false;
        }
        let count = d
            .get(4..6)
            .map_or(0, |b| i16::from_be_bytes([b[0], b[1]]))
            .max(0) as usize;
        for k in 0..count.min(d.len().saturating_sub(0x20) / 0x20) {
            if !self.load(
                Table0Class::Projectile,
                table0_tag(table0_word(d, 0x20 + 0x20 * k)),
            ) {
                return false;
            }
            self.optional(
                Table0Class::Projectile,
                table0_named_nonzero(table0_word(d, 0x38 + 0x20 * k)),
            );
        }
        true
    }

    fn projectile(&mut self, d: &[u8]) -> bool {
        if !self.present(*b"obje", Some(table0_tag(table0_word(d, 0x1c)))) {
            return false;
        }
        let flags = table0_word(d, 0);
        if let Some(coll) = table0_named(table0_word(d, 4))
            && self.tags.tag(*b".256", coll).is_some()
            && flags & 1 == 0
        {
            self.table0
                .entry(coll)
                .or_insert(crate::projectile_groups::CollectionTable0::Raw);
        }
        let mut ok = true;
        if flags & 0x0100_0000 != 0 {
            ok &= self.optional(Table0Class::Lightning, table0_named(table0_word(d, 0x34)));
        }
        ok &= self.optional(Table0Class::Projectile, table0_named(table0_word(d, 0x14)));
        ok &= self.optional(Table0Class::Group, table0_named(table0_word(d, 0x10)));
        ok &= self.optional(
            Table0Class::Artifact,
            table0_named_nonzero(table0_word(d, 0x78)),
        );
        ok &= self.optional(Table0Class::Projectile, table0_named(table0_word(d, 0x5c)));
        ok &= self.optional(Table0Class::Group, table0_named(table0_word(d, 0x60)));
        ok &= self.optional(
            Table0Class::Group,
            table0_named_nonzero(table0_word(d, 0x7c)),
        );
        ok &= self.optional(
            Table0Class::Group,
            table0_named_nonzero(table0_word(d, 0x80)),
        );
        ok & self.optional(
            Table0Class::LocalGroup,
            table0_named_nonzero(table0_word(d, 0x88)),
        )
    }

    fn artifact(&mut self, d: &[u8]) -> bool {
        let flags = table0_word(d, 0);
        let new = self.gameplay >= 0x6b9;
        if new && flags & 0x2_0000 != 0 {
            for at in [0x1c, 0x20, 0x24, 0x28] {
                if !self.optional(
                    Table0Class::Projectile,
                    table0_named_nonzero(table0_word(d, at)),
                ) {
                    return false;
                }
            }
        }
        if flags & 4 != 0
            && let Some(m) = table0_named(table0_word(d, 0x98))
        {
            let mut monster = m;
            if new && flags & 0x8_0000 != 0 && self.load(Table0Class::Unit, m) {
                let (group, _) = Table0Class::Unit.group();
                if let Some(u) = self.tags.tag(group, m) {
                    monster = table0_tag(table0_word(&u, 0));
                }
            }
            self.load(Table0Class::Monster, monster);
        }
        if flags & 0x100 != 0
            && self.gameplay > game_options::GAMEPLAY_1_5_1
            && let Some(m) = table0_named(table0_word(d, 0x04))
        {
            self.load(Table0Class::Monster, m);
        }
        self.optional(Table0Class::Projectile, table0_named(table0_word(d, 0x58)))
    }

    fn monster(&mut self, d: &[u8]) -> bool {
        let attacks = d
            .get(0x88..0x8a)
            .map_or(0, |b| i16::from_be_bytes([b[0], b[1]]))
            .clamp(0, 4) as usize;
        for k in 0..attacks {
            if !self.optional(
                Table0Class::Projectile,
                table0_named(table0_word(d, 0x8c + 0x40 * k + 4)),
            ) {
                return false;
            }
        }
        let chain = [
            (Table0Class::Group, table0_named(table0_word(d, 0x194))),
            (Table0Class::Group, table0_named(table0_word(d, 0x1a4))),
            (Table0Class::Group, table0_named(table0_word(d, 0x3c))),
            (Table0Class::Group, table0_named(table0_word(d, 0x1a0))),
            (Table0Class::Group, table0_named(table0_word(d, 0x1e8))),
            (Table0Class::Group, table0_named(table0_word(d, 0x1e4))),
            (
                Table0Class::Group,
                table0_named_nonzero(table0_word(d, 0x204)),
            ),
            (
                Table0Class::Group,
                table0_named_nonzero(table0_word(d, 0x210)),
            ),
            (
                Table0Class::Group,
                table0_named_nonzero(table0_word(d, 0x220)),
            ),
            (Table0Class::Projectile, table0_named(table0_word(d, 0x1ec))),
            (
                Table0Class::LocalGroup,
                table0_named_nonzero(table0_word(d, 0x208)),
            ),
        ];
        chain.into_iter().all(|(c, id)| self.optional(c, id))
    }

    fn unit(&mut self, d: &[u8]) -> bool {
        let mons_ok = self.load(Table0Class::Monster, table0_tag(table0_word(d, 0)));
        let core_ok = self.load(Table0Class::Core, table0_tag(table0_word(d, 4)));
        mons_ok && core_ok
    }

    fn scenery(&mut self, d: &[u8]) -> bool {
        let obje_ok = self.present(*b"obje", table0_named(table0_word(d, 8)));
        let core_ok =
            table0_named(table0_word(d, 4)).is_some_and(|c| self.load(Table0Class::Core, c));
        if !obje_ok || !core_ok {
            return false;
        }
        let mut ok = self.optional(Table0Class::Projectile, table0_named(table0_word(d, 0x0c)));
        ok &= self.optional(Table0Class::Group, table0_named(table0_word(d, 0x18)));
        ok & self.optional(Table0Class::Group, table0_named(table0_word(d, 0x1c)))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn collection_table0_load_order(
    mesh: &MeshTag,
    mesh_data: &[u8],
    actions: Option<&MeshMapActions>,
    tags: &dyn TagSource,
    gameplay: i32,
    player_teams: &[i16],
    internal_projectiles: &[[u8; 4]],
    internal_groups: &[[u8; 4]],
) -> crate::entities::TagIdMap<crate::projectile_groups::CollectionTable0> {
    let mut w = Table0Walk {
        tags,
        gameplay,
        state: HashMap::new(),
        table0: Default::default(),
    };
    w.optional(
        Table0Class::Media,
        table0_named(u32::from_be_bytes(mesh.media_tag.0)),
    );
    for &p in internal_projectiles {
        w.optional(Table0Class::Projectile, table0_named(u32::from_be_bytes(p)));
    }
    for &g in internal_groups {
        w.optional(Table0Class::Group, table0_named(u32::from_be_bytes(g)));
    }
    for p in actions
        .iter()
        .flat_map(|a| &a.actions)
        .flat_map(|r| &r.parameters)
    {
        let class = match p.kind {
            9 => Table0Class::Group,
            12 => Table0Class::Projectile,
            _ => continue,
        };
        for &v in &p.values {
            w.optional(class, table0_named(v as u32));
        }
    }
    if mesh_data.get(0x4f).is_some_and(|&b| b & 1 != 0) {
        w.load(Table0Class::LocalGroup, FourCC::new(*b"smff"));
        w.load(Table0Class::LocalGroup, FourCC::new(*b"fire"));
    }
    w.optional(
        Table0Class::Particle,
        table0_named_nonzero(table0_word(mesh_data, 0x50)),
    );
    for kind in [1, 3, 6, 9, 10] {
        for e in mesh.palettes.iter().filter(|e| e.marker_type == kind) {
            match kind {
                1 => {
                    w.load(Table0Class::Scenery, e.tag_id);
                }
                3 => {
                    let team = e.team_index();
                    let loaded = e.flags & 0x10 != 0
                        || (team != -1
                            && (gameplay > game_options::GAMEPLAY_1_7_2
                                || player_teams.contains(&team)));
                    if loaded {
                        w.load(Table0Class::Unit, e.tag_id);
                    }
                }
                6 => {
                    w.load(Table0Class::Model, e.tag_id);
                }
                9 => {
                    w.load(Table0Class::Projectile, e.tag_id);
                }
                _ => {
                    w.load(Table0Class::LocalGroup, e.tag_id);
                }
            }
        }
    }
    w.optional(
        Table0Class::Connector,
        table0_named_nonzero(table0_word(mesh_data, 0x48)),
    );
    w.table0
}

#[cfg(test)]
mod table0_tests {
    use super::*;
    use crate::projectile_groups::CollectionTable0;
    use mandrake_tag::mesh::{LandscapeShading, MarkerPaletteEntry};

    #[derive(Default)]
    struct MemTags(HashMap<([u8; 4], FourCC), Vec<u8>>);

    impl MemTags {
        fn insert(&mut self, group: [u8; 4], id: [u8; 4], data: Vec<u8>) {
            self.0.insert((group, FourCC::new(id)), data);
        }
    }

    impl TagSource for MemTags {
        fn tag(&self, group: [u8; 4], id: FourCC) -> Option<Vec<u8>> {
            self.0.get(&(group, id)).cloned()
        }
    }

    fn write_fourcc(buf: &mut [u8], off: usize, tag: [u8; 4]) {
        buf[off..off + 4].copy_from_slice(&tag);
    }

    fn make_core(coll: [u8; 4], perms: i16) -> Vec<u8> {
        let mut d = vec![0u8; 0x180];
        write_fourcc(&mut d, 0, coll);
        d[4..6].copy_from_slice(&perms.to_be_bytes());
        d
    }

    fn make_lpgr(core: [u8; 4]) -> Vec<u8> {
        let mut d = vec![0u8; 0x80];
        write_fourcc(&mut d, 4, core);
        d
    }

    fn make_proj(flags: u32, coll: [u8; 4], obje: [u8; 4]) -> Vec<u8> {
        let mut d = vec![0xffu8; mandrake_tag::projectile::PROJECTILE_DEFINITION_SIZE];
        d[0..4].copy_from_slice(&flags.to_be_bytes());
        write_fourcc(&mut d, 4, coll);
        write_fourcc(&mut d, 0x1c, obje);
        d
    }

    fn make_prgr(lpgr: Option<[u8; 4]>, parts: &[[u8; 4]]) -> Vec<u8> {
        let mut d = vec![
            0xffu8;
            mandrake_tag::projectile::PROJECTILE_GROUP_DEFINITION_SIZE
                + parts.len() * 0x20
        ];
        d[4..6].copy_from_slice(&(parts.len() as i16).to_be_bytes());
        if let Some(l) = lpgr {
            write_fourcc(&mut d, 0x10, l);
        }
        for (i, &p) in parts.iter().enumerate() {
            write_fourcc(&mut d, 0x20 + i * 0x20, p);
        }
        d
    }

    fn make_scen(core: [u8; 4], obje: [u8; 4], prgr2: Option<[u8; 4]>) -> Vec<u8> {
        let mut d = vec![0xffu8; 0x80];
        d[0..4].copy_from_slice(&0u32.to_be_bytes());
        write_fourcc(&mut d, 4, core);
        write_fourcc(&mut d, 8, obje);
        if let Some(g) = prgr2 {
            write_fourcc(&mut d, 0x1c, g);
        }
        d
    }

    fn make_mons(attacks: &[[u8; 4]], death_group: Option<[u8; 4]>) -> Vec<u8> {
        let mut d = vec![0xffu8; 0x224];
        d[0x88..0x8a].copy_from_slice(&(attacks.len() as i16).to_be_bytes());
        for (k, &proj) in attacks.iter().enumerate() {
            write_fourcc(&mut d, 0x8c + 0x40 * k + 4, proj);
        }
        if let Some(g) = death_group {
            write_fourcc(&mut d, 0x194, g);
        }
        d
    }

    fn make_unit(mons: [u8; 4], core: [u8; 4]) -> Vec<u8> {
        let mut d = vec![0u8; 0x80];
        write_fourcc(&mut d, 0, mons);
        write_fourcc(&mut d, 4, core);
        d
    }

    fn empty_mesh(palettes: Vec<MarkerPaletteEntry>) -> MeshTag {
        MeshTag {
            mesh_id: FourCC::new(*b"test"),
            landscape_tag: FourCC::new(*b"land"),
            media_tag: FourCC::new([0xff; 4]),
            submesh_w: 1,
            submesh_h: 1,
            cell_width: 1,
            cell_height: 1,
            total_cells: 0,
            mesh_offset: 0,
            mesh_size: 0,
            cells: Vec::new(),
            palette_count: palettes.len() as u32,
            palette_offset: 0,
            marker_count: 0,
            marker_offset: 0,
            palettes,
            markers: Vec::new(),
            string_list_tag: None,
            overhead_tag: None,
            pregame_story_tag: None,
            postgame_tag: None,
            next_mesh_id: None,
            landscape_shading: LandscapeShading::default(),
            reverb: None,
        }
    }

    fn palette(
        marker_type: i16,
        flags: i16,
        tag_id: [u8; 4],
        team_index: i16,
    ) -> MarkerPaletteEntry {
        let mut user_data = [0u8; 24];
        user_data[0..2].copy_from_slice(&team_index.to_be_bytes());
        MarkerPaletteEntry {
            marker_type,
            flags,
            tag_id: FourCC::new(tag_id),
            user_data,
        }
    }

    /// INVENTORY commands name a projectile definition by its index in this order.
    #[test]
    fn projectiles_are_indexed_in_the_originals_load_order() {
        let mut tags = MemTags::default();
        tags.insert(*b"obje", *b"obj1", vec![0; 64]);
        // A projectile loads the one at 0x14 before its detonation group's.
        let mut first = make_proj(0, *b"col1", *b"obj1");
        write_fourcc(&mut first, 0x10, *b"grp1");
        write_fourcc(&mut first, 0x14, *b"prjz");
        tags.insert(*b"proj", *b"prja", first);
        for id in [b"prjz", b"prjg", b"scnp"] {
            tags.insert(*b"proj", *id, make_proj(0, *b"col1", *b"obj1"));
        }
        tags.insert(*b"prgr", *b"grp1", make_prgr(None, &[*b"prjg"]));
        let mut scenery = make_scen(*b"cor1", *b"obj1", None);
        write_fourcc(&mut scenery, 0x0c, *b"scnp");
        tags.insert(*b"scen", *b"scn1", scenery);
        let entry = |marker_type, id: &[u8; 4]| MarkerPaletteEntry {
            marker_type,
            flags: 0,
            tag_id: FourCC::new(*id),
            user_data: [0; 24],
        };
        // Scenery comes before the projectiles of the map, wherever the palette has them.
        let mesh = empty_mesh(vec![entry(9, b"prja"), entry(1, b"scn1")]);
        let order = crate::artifact_order::definition_load_order(
            &mesh,
            None,
            &tags,
            crate::gameplay::GAMEPLAY_1_8_5,
            &[],
            &[],
            &[],
        );
        let names = |tags: &[[u8; 4]]| tags.iter().map(|t| FourCC::new(*t)).collect::<Vec<_>>();
        let loaded = names(&[*b"scnp", *b"prja", *b"prjz", *b"prjg"]);
        assert_eq!(order.projectiles, loaded);

        let mut catalog = crate::projectile_groups::ProjectileCatalog {
            projectile_order: names(&[*b"prjg", *b"more", *b"prja"]),
            ..Default::default()
        };
        catalog.order_projectiles(order.projectiles);
        assert_eq!(catalog.projectile_order[..4], loaded);
        assert_eq!(catalog.projectile_order[4..], names(&[*b"more"]));
    }

    #[test]
    fn lpgr_core_owns_table0_for_f1_debris() {
        let mut tags = MemTags::default();
        tags.insert(*b"obje", *b"obj0", vec![0u8; 0x40]);
        tags.insert(*b".256", *b"M&bs", vec![0u8; 8]);
        tags.insert(*b".256", *b"MMTD", vec![0u8; 8]);
        tags.insert(*b"core", *b"m&cb", make_core(*b"M&bs", 5));
        tags.insert(*b"core", *b"mmtd", make_core(*b"MMTD", 4));
        tags.insert(*b"lpgr", *b"mmbt", make_lpgr(*b"mmtd"));
        tags.insert(*b"proj", *b"mmtl", make_proj(0x4a01, *b"MMTD", *b"obj0"));
        tags.insert(*b"proj", *b"mmtb", make_proj(0x4a01, *b"MMTD", *b"obj0"));
        tags.insert(*b"prgr", *b"mmbf", make_prgr(None, &[*b"mmtl"]));
        tags.insert(
            *b"prgr",
            *b"mmtf",
            make_prgr(Some(*b"mmbt"), &[*b"mmtl", *b"mmtb"]),
        );
        tags.insert(
            *b"scen",
            *b"m&b3",
            make_scen(*b"m&cb", *b"obj0", Some(*b"mmbf")),
        );
        tags.insert(
            *b"scen",
            *b"m&t0",
            make_scen(*b"m&cb", *b"obj0", Some(*b"mmtf")),
        );

        let mesh = empty_mesh(vec![palette(1, 0, *b"m&b3", 0), palette(1, 0, *b"m&t0", 0)]);
        let table0 = collection_table0_load_order(
            &mesh,
            &[],
            None,
            &tags,
            game_options::GAMEPLAY_1_8_5,
            &[0],
            &[],
            &[],
        );

        assert_eq!(
            table0.get(&FourCC::new(*b"M&bs")),
            Some(&CollectionTable0::Core(FourCC::new(*b"m&cb")))
        );
        assert_eq!(
            table0.get(&FourCC::new(*b"MMTD")),
            Some(&CollectionTable0::Core(FourCC::new(*b"mmtd")))
        );
    }

    #[test]
    fn proj_f1_clear_before_core_claims_raw_table0() {
        let mut tags = MemTags::default();
        tags.insert(*b"obje", *b"obj0", vec![0u8; 0x40]);
        for c in [*b"ouks", *b"arch", *b"wam2"] {
            tags.insert(*b".256", c, vec![0u8; 8]);
        }
        tags.insert(*b"core", *b"ouks", make_core(*b"ouks", 1));
        tags.insert(*b"core", *b"arch", make_core(*b"arch", 3));
        tags.insert(*b"core", *b"wam1", make_core(*b"wam2", 3));

        tags.insert(*b"proj", *b"04dl", make_proj(0, *b"ouks", *b"obj0"));
        tags.insert(*b"scen", *b"sc01", make_scen(*b"ouks", *b"obj0", None));

        tags.insert(*b"proj", *b"arow", make_proj(0, *b"arch", *b"obj0"));
        tags.insert(*b"mons", *b"arch", make_mons(&[*b"arow"], None));
        tags.insert(*b"unit", *b"arch", make_unit(*b"arch", *b"arch"));

        tags.insert(*b"proj", *b"wbd0", make_proj(1, *b"wam2", *b"obj0"));
        tags.insert(*b"prgr", *b"wdet", make_prgr(None, &[*b"wbd0"]));
        tags.insert(*b"mons", *b"wam1", make_mons(&[], Some(*b"wdet")));
        tags.insert(*b"unit", *b"wam1", make_unit(*b"wam1", *b"wam1"));

        let mesh = empty_mesh(vec![
            palette(1, 0, *b"sc01", 0),
            palette(3, 0, *b"arch", 0),
            palette(3, 0, *b"wam1", 0),
        ]);
        let table0 = collection_table0_load_order(
            &mesh,
            &[],
            None,
            &tags,
            game_options::GAMEPLAY_1_8_5,
            &[0],
            &[*b"04dl"],
            &[],
        );

        assert_eq!(
            table0.get(&FourCC::new(*b"ouks")),
            Some(&CollectionTable0::Raw)
        );
        assert_eq!(
            table0.get(&FourCC::new(*b"arch")),
            Some(&CollectionTable0::Raw)
        );
        assert_eq!(
            table0.get(&FourCC::new(*b"wam2")),
            Some(&CollectionTable0::Core(FourCC::new(*b"wam1")))
        );

        let mut world = EngineWorld::default();
        world.collection_table0_raw.insert(FourCC::new(*b"ouks"));
        world.record_collection_table0_core(FourCC::new(*b"ouks"), FourCC::new(*b"ouks"));
        assert_eq!(world.collection_core(FourCC::new(*b"ouks")), None);
        assert_eq!(
            world.collection_table0(FourCC::new(*b"ouks")),
            Some(CollectionTable0::Raw)
        );
    }
}

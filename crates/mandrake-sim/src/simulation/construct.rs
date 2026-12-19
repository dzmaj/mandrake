use crate::*;

pub(crate) struct MonsterIdSnapshot {
    ids: Vec<i16>,
    renames_start: usize,
}

pub(crate) fn no_engine_map() -> engine_rng::Unmodelled {
    engine_rng::Unmodelled::new(draw_site::NO_ENGINE_MAP, "no engine map load")
}

impl Simulation {
    pub fn new(seed: u32) -> Self {
        Self {
            current_tick: 0,
            rng: BungieRng::new(seed),
            commands_by_tick: std::collections::BTreeMap::new(),
            total_dispatched_commands: 0,
            state_checksum: 0,
            mesh_grid: None,
            units: Default::default(),
            next_unit_id: 1,
            next_projectile_id: 1,
            combat: CombatState::default(),
            engine: engine_rng::EngineWorld::default(),
            engine_stop: Some(no_engine_map()),
            engine_sites: engine_rng::SiteCounts::default(),
            engine_terrain: None,
            engine_attack_launch: false,
            engine_hit: None,
            game_options_high: 0,
            carried_initializers: Vec::new(),
            carried_rankings: Vec::new(),
            game_type: None,
            game_setup: None,
            command_log: None,
            logging_command: false,
            collision_cache: Default::default(),
            sequence_headers_cache: Default::default(),
            replay: None,
            local_commands: Vec::new(),
            local_waypoints: Vec::new(),
            attack_click: attack_ai::AttackClick::default(),
            scripted_input: None,
            halt_on_stop: false,
            command_lead: 0,
            pre_game: false,
            time_limit: 0,
            planning_time: 0,
            late_commands: Vec::new(),
            recorded_commands: None,
            recording_ended: false,
            save_loaded_observer: None,
            sync_snapshot: (seed, 0),
            sync_timer: INITIAL_SYNC_TIMER,
            net: None,
            out_of_sync: Vec::new(),

            first_body: true,
            local_formation_definition: None,
        }
    }

    pub fn command_line_game(seed: u32) -> Self {
        let mut sim = Self::new(seed);
        sim.rng = players::set_random_seed(seed);
        sim.engine.game_options = players::COMMAND_LINE_GAME_OPTIONS;
        sim.game_setup = Some(players::GameSetup::command_line(
            players::COMMAND_LINE_GAME_OPTIONS,
            seed,
        ));
        sim
    }

    pub fn solo_game(game: players::SoloGame) -> Self {
        let mut sim = Self::new(game.seed);
        sim.rng = players::set_random_seed(game.seed);
        sim.engine.game_options = game.options;
        sim.game_options_high = (game.options >> 16) as u16;
        sim.game_type = Some(engine_rng::SOLO_GAME_TYPE);
        sim.game_setup = Some(players::GameSetup::solo(game));
        sim
    }

    pub fn live_game_of_film(
        film: &[u8],
    ) -> Result<(Self, LiveFilmInput), mandrake_common::M2Error> {
        let recording = Recording::from_bytes(film)?;
        let mut sim = Self::from_recording(&recording);
        let by_tick: Vec<(u32, Vec<CommandPacket>)> = std::mem::take(&mut sim.commands_by_tick)
            .into_iter()
            .collect();
        let options = recording.header.game_options_flags;
        sim.replay = None;
        sim.engine.game_options = options;
        sim.game_options_high = (options >> 16) as u16;
        if let Some(setup) = players::GameSetup::from_film(film) {
            sim.game_setup = Some(setup);
        }
        Ok((
            sim,
            LiveFilmInput {
                by_tick,
                next: 0,
                too_early: 0,
            },
        ))
    }

    pub fn give_film_commands(&mut self, input: &mut LiveFilmInput) -> usize {
        let tick = self.current_tick + self.command_lead;
        let mut n = 0;
        while let Some((t, commands)) = input.by_tick.get(input.next) {
            if *t > tick {
                break;
            }
            let own = |c: &&CommandPacket| {
                !matches!(
                    c.command_type,
                    mandrake_rec::CommandType::Sync | mandrake_rec::CommandType::SyncFormation
                )
            };
            for c in commands.iter().filter(own) {
                if *t < tick {
                    input.too_early += 1;
                }
                self.local_commands.push(QueuedCommand::Packet(c.clone()));
                n += 1;
            }
            input.next += 1;
        }
        n
    }

    pub fn from_film(film: &[u8]) -> Result<Self, mandrake_common::M2Error> {
        let recording = Recording::from_bytes(film)?;
        let mut sim = Self::from_recording(&recording);
        if let Some(mut setup) = players::GameSetup::from_film(film) {
            if let Some(r) = sim.replay {
                r.apply_to_setup(&mut setup);
            }
            sim.game_setup = Some(setup);
        }
        Ok(sim)
    }

    pub fn from_recording(recording: &Recording) -> Self {
        let mut commands_by_tick = std::collections::BTreeMap::new();
        for tc in &recording.tick_commands {
            commands_by_tick.insert(tc.tick, tc.commands.clone());
        }
        let replay =
            engine_rng::ReplayGame::new(recording.header.mode, recording.header.game_options_flags);
        let mut game_setup = players::GameSetup::from_header(&recording.header);
        replay.apply_to_setup(&mut game_setup);

        let mut engine = engine_rng::EngineWorld::default();
        engine.game_options = replay.apply_to_options(recording.header.game_options_flags);

        Self {
            current_tick: 0,
            rng: players::set_random_seed(recording.header.seed),
            commands_by_tick,
            total_dispatched_commands: 0,
            state_checksum: 0,
            mesh_grid: None,
            units: Default::default(),
            next_unit_id: 1,
            next_projectile_id: 1,
            combat: CombatState::default(),
            engine,
            engine_stop: Some(no_engine_map()),
            engine_sites: engine_rng::SiteCounts::default(),
            engine_terrain: None,
            engine_attack_launch: false,
            engine_hit: None,
            game_options_high: (recording.header.game_options_flags >> 16) as u16,
            carried_initializers: recording.header.monster_initializers.clone(),
            carried_rankings: Vec::new(),
            game_type: Some(recording.header.game_type),
            game_setup: Some(game_setup),
            command_log: None,
            logging_command: false,
            collision_cache: Default::default(),
            sequence_headers_cache: Default::default(),
            replay: Some(replay),
            local_commands: Vec::new(),
            local_waypoints: Vec::new(),
            attack_click: attack_ai::AttackClick::default(),
            scripted_input: None,
            halt_on_stop: false,
            command_lead: 0,
            pre_game: recording.header.time_limit as i32 > 0
                && recording.header.planning_time as i32 > 0,
            time_limit: recording.header.time_limit as i32,
            planning_time: recording.header.planning_time as i32,
            late_commands: Vec::new(),
            recorded_commands: None,
            recording_ended: false,
            save_loaded_observer: None,
            sync_snapshot: (recording.header.initial_seed, 0),
            sync_timer: INITIAL_SYNC_TIMER,
            net: None,
            out_of_sync: Vec::new(),

            first_body: true,
            local_formation_definition: None,
        }
    }

    pub fn load_engine_map(
        &mut self,
        mesh_data: &[u8],
        tags: &dyn engine_rng::TagSource,
        params: engine_rng::GameParameters,
    ) -> Result<engine_rng::MapLoadDraws, engine_rng::Unmodelled> {
        self.load_engine_map_with_options(
            mesh_data,
            tags,
            params,
            &engine_rng::MapActionOptions::default(),
        )
    }

    pub fn load_engine_map_with_options(
        &mut self,
        mesh_data: &[u8],
        tags: &dyn engine_rng::TagSource,
        params: engine_rng::GameParameters,
        options: &engine_rng::MapActionOptions,
    ) -> Result<engine_rng::MapLoadDraws, engine_rng::Unmodelled> {
        let mut options = options.clone();
        if options.game_options_high == 0 {
            options.game_options_high = self.game_options_high;
        }
        if options.game_type.is_none() {
            options.game_type = self.game_type;
        }
        if let (Some(r), Some(setup)) = (self.replay, self.game_setup.as_mut()) {
            r.apply_to_setup(setup);
        }
        if options.setup.is_none() {
            options.setup = self.game_setup.clone();
        }
        if options.replay.is_none() {
            options.replay = self.replay;
        }
        options.time_limit = self.time_limit;
        options.planning_time = self.planning_time;
        options
            .monster_initializers
            .clone_from(&self.carried_initializers);
        options
            .permanent_rankings
            .clone_from(&self.carried_rankings);
        options.option_flags = self.engine.game_options;
        let load =
            engine_rng::map_load_with_options(&mut self.rng, mesh_data, tags, params, &options)
                .inspect_err(|e| {
                    self.engine_stop = Some(engine_rng::Unmodelled::new(
                        draw_site::NO_ENGINE_MAP,
                        format!("the map load stopped: {e}"),
                    ));
                })?;

        for (site, n) in load.sites.counts() {
            self.engine_sites.add(*site, *n);
        }
        let mut world = load.world;
        world.game_options = options.option_flags;
        for mut p in std::mem::take(&mut world.projectile_records) {
            self.combat.next_projectile_id += 1;
            p.id = self.combat.next_projectile_id;
            self.combat.flight.flights.push(p);
        }
        self.combat.flight.dormant = std::mem::take(&mut world.dormant_objects);
        self.combat.explosions = std::mem::take(&mut world.explosions);
        if !world.scenery_damage.is_empty() {
            self.combat
                .flight
                .scenery_damage
                .clone_from(&world.scenery_damage);
        }
        world.scenery_taken.clear();
        world.scenery_moved.clear();
        let mut kept_events = Vec::new();
        for e in std::mem::take(&mut world.group_events) {
            if let combat::CombatEvent::StainMesh { stain, .. } = &e {
                self.combat.flight.stains.push(*stain);
                self.combat.events.push(e);
            } else {
                kept_events.push(e);
            }
        }
        world.group_events = kept_events;
        self.engine = world;
        self.sequence_headers_cache.clear();
        self.engine_stop = load.unmodelled.first().cloned();
        Ok(load.draws)
    }

    pub fn set_engine_world(&mut self, world: engine_rng::EngineWorld) {
        if !world.scenery_damage.is_empty() {
            self.combat
                .flight
                .scenery_damage
                .clone_from(&world.scenery_damage);
        }
        self.engine = world;
        self.sequence_headers_cache.clear();
        if self
            .engine_stop
            .as_ref()
            .is_some_and(|s| s.site == draw_site::NO_ENGINE_MAP)
        {
            self.engine_stop = None;
        }
    }

    pub fn bridge_unmodelled_draws(&mut self, n: u64) {
        for _ in 0..n {
            self.rng.step();
        }
        self.engine_stop = None;
    }

    pub fn attach_engine_movement(
        &mut self,
        mesh: &MeshTag,
        tags: &dyn engine_rng::TagSource,
    ) -> MovementLoad {
        {
            let w = &mut self.engine;
            w.catalog.load_media_groups(tags, mesh.media_tag);
        }
        let postprocess = self.engine.mons_postprocess;
        let postprocessed = mons_postprocess::PostprocessedTags { tags, postprocess };
        let tags: &dyn engine_rng::TagSource = &postprocessed;
        let mut out = MovementLoad::default();
        {
            let w = &self.engine;
            self.combat.flight.ground = Some(
                projectiles::FlightTerrain::from_mesh(mesh)
                    .with_media(w.media.clone())
                    .with_models(models::ModelGrid::new(&w.cells, &w.models))
                    .with_cell_flags(&w.cells.flags)
                    .with_heights(&w.heights)
                    .with_ceiling(w.flight_ceiling()),
            );
            self.combat.flight.scenery = self.scenery_cylinders(mesh);
            self.combat.flight.scenery_damage = self.scenery_damage_table(mesh, tags);
        }
        if self.engine.scenery_damage.is_empty() && !self.combat.flight.scenery_damage.is_empty() {
            self.engine
                .scenery_damage
                .clone_from(&self.combat.flight.scenery_damage);
        }
        let cells = if self.engine.cells.width > 0 {
            out.cells_from_map_load = true;
            (*self.engine.cells).clone()
        } else {
            passability::MeshCells::from_mesh(mesh)
        };
        for m in mesh.unit_markers() {
            let Ok(id) = u32::try_from(m.marker_id) else {
                continue;
            };
            if !self.units.contains_key(&id) {
                continue;
            }
            match Self::movement_definition(mesh, m, tags, postprocess.gameplay_version) {
                Ok(def) => {
                    let em = self
                        .engine
                        .monsters
                        .iter()
                        .find(|em| em.identifier == m.marker_id);
                    let (x, y, facing) = em.map_or((m.x, m.y, m.yaw as u16), |em| {
                        (em.position.0, em.position.1, em.facing)
                    });
                    let mut mover = engine_move::EngineMover::new(def, x, y, facing);
                    mover.place(&cells);
                    if let Some(em) = em {
                        mover.speed = em.speed;
                        mover.monster_index = Some(em.index);
                        mover.set_object_scale(em.object.scale);
                        mover.passability.neighbours = em.neighbours;
                        if mover.block.as_ref().is_some_and(|b| {
                            b.site == draw_site::MOVE_CREATION_SPEED
                                || b.site == draw_site::MOVE_DEFINITION_198
                        }) {
                            mover.block = None;
                        }
                        if let Err(e) = self.engine.changed_movement(em.index, &mut mover) {
                            self.engine_stop.get_or_insert(e);
                        }
                    } else if let Some(scale) = Self::fixed_object_scale(mesh, m, tags) {
                        mover.set_object_scale(scale);
                    }
                    if let Some(u) = self.units.get_mut(&id) {
                        u.engine = Some(mover);
                        out.attached += 1;
                    }
                }
                Err(e) => out.missing.push((id, e)),
            }
        }
        self.engine_terrain = Some(cells);
        {
            let w = &self.engine;
            for m in w.monsters.iter().filter(|m| m.identifier != 0) {
                if let Some(u) = m
                    .unit_key()
                    .and_then(|id| self.units.get_mut(&id))
                    .filter(|u| u.engine.is_some())
                {
                    u.position.y = Fixed16::from_raw(
                        m.object
                            .z
                            .wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL),
                    );
                }
            }
        }
        self.apply_engine_orders();
        // After the orders of the map actions run at load: an order takes the hold flag away.
        self.engine.initialize_monster_placements();
        out
    }

    pub(crate) fn attach_shown_monsters(&mut self) {
        self.attach_shown_monsters_with(Vec::new(), false, None);
    }

    fn attach_shown_monsters_with(
        &mut self,
        mut prebuilt: Vec<(usize, engine_move::EngineMover)>,
        publish: bool,
        mut returned_ids: Option<&mut Vec<u32>>,
    ) {
        let running = self.engine_stop.is_none();
        let (half_w, half_d, cell_size) = self.client_frame();
        let world = &mut self.engine;
        let Some(creation) = world.marker_creation.clone() else {
            world.recreated_monsters.clear();
            return;
        };
        let mut recreated = std::mem::take(&mut world.recreated_monsters);
        let mut shown = std::mem::take(&mut world.shown_monsters);
        for &(i, _) in &prebuilt {
            shown.push(i);
        }
        if shown.is_empty() {
            return;
        }
        let mut seen = std::collections::HashSet::with_capacity(shown.len());
        for i in shown {
            if !seen.insert(i) {
                continue;
            }
            let m = &world.monsters[i];
            let Some(id) = m.unit_key() else {
                continue;
            };
            let is_recreated = if let Some(pos) = recreated.iter().position(|&idx| idx == i) {
                recreated.swap_remove(pos);
                true
            } else {
                false
            };
            let prebuilt_mover = prebuilt
                .iter()
                .position(|(idx, _)| *idx == i)
                .map(|pos| prebuilt.swap_remove(pos).1);
            let Some(marker) = creation
                .mesh
                .markers
                .iter()
                .find(|k| k.marker_type == 3 && k.marker_id == m.identifier)
            else {
                if is_recreated {
                    self.units.remove(&id);
                }
                if let Err(e) = Self::attach_located_monster(
                    &mut self.units,
                    self.mesh_grid.as_ref(),
                    world,
                    &creation,
                    i,
                    prebuilt_mover,
                ) {
                    self.engine_stop.get_or_insert(e);
                } else if let Some(ids) = returned_ids.as_deref_mut() {
                    ids.push(id);
                }
                continue;
            };
            if is_recreated {
                self.units.remove(&id);
            }
            let unit = self.units.entry(id).or_insert_with(|| {
                let mut place = marker.clone();
                (place.x, place.y, place.z) = (m.position.0, m.position.1, m.object.z);
                let (px, py, pz) = creation.mesh.marker_world_position(&place, 1.0);
                let position = Vec3Fixed::new(
                    Fixed16::from_f32(px),
                    Fixed16::from_f32(py),
                    Fixed16::from_f32(pz),
                );
                let unit_tag = {
                    let u = world.combat(i).unit.0;
                    if u != 0 {
                        FourCC(u.to_be_bytes())
                    } else {
                        creation
                            .mesh
                            .palettes
                            .get(marker.palette_index as usize)
                            .map_or(FourCC([0; 4]), |p| p.tag_id)
                    }
                };
                let mut unit =
                    UnitEntity::spawn_archetype(id, unit_tag, m.team.max(0) as u8, position);
                unit.position.y = Fixed16::from_raw(
                    m.object
                        .z
                        .wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL),
                );
                let myth = (m.facing >> 7) as i32;
                unit.facing = Angle::from_raw((256 - myth).rem_euclid(512) as u16);
                unit
            });
            let object = EngineUnitObject {
                scale: m.object.scale.clamp(0, i32::from(u16::MAX)) as u16,
                vitality: m.object.vitality.clamp(0, i32::from(i16::MAX)) as i16,
                permutation: m.object.permutation,
            };
            unit.engine_object = Some(object);
            unit.health = Fixed16::from_i32(i32::from(object.vitality));
            unit.max_health = engine_max_health(&m.object);
            if unit.state == UnitState::Dead && object.vitality > 0 {
                unit.state = UnitState::Idle;
            }
            if let Some(mover) = prebuilt_mover {
                if publish {
                    let (x, y, facing) = (mover.x, mover.y, mover.facing);
                    let moving = mover.is_moving(m.flags);
                    let col = Fixed16::from_raw(
                        x.wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL),
                    );
                    let row = Fixed16::from_raw(
                        y.wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL),
                    );
                    unit.position.x = half_w - col * cell_size;
                    unit.position.z = row * cell_size - half_d;
                    let z = if running {
                        m.object.z
                    } else {
                        world.monster_location_height(i, (x, y))
                    };
                    unit.position.y = Fixed16::from_raw(
                        z.wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL),
                    );
                    let myth = i32::from(facing >> 7);
                    unit.facing = Angle::from_raw((256 - myth).rem_euclid(512) as u16);
                    unit.state = if moving {
                        UnitState::Moving
                    } else {
                        UnitState::Idle
                    };
                }
                unit.engine = Some(mover);
                if let Some(ids) = returned_ids.as_deref_mut() {
                    ids.push(id);
                }
                continue;
            }
            if unit
                .engine
                .as_ref()
                .is_some_and(|e| e.monster_index == Some(i))
            {
                continue;
            }
            match Self::movement_definition(
                &creation.mesh,
                marker,
                creation.as_ref(),
                world.formation_globals.gameplay_version,
            ) {
                Ok(def) => {
                    let mut mover =
                        engine_move::EngineMover::new(def, m.position.0, m.position.1, m.facing);
                    mover.place(&world.cells);
                    mover.speed = m.speed;
                    mover.monster_index = Some(i);
                    mover.set_object_scale(m.object.scale);
                    mover.passability.neighbours = m.neighbours;
                    if mover.block.as_ref().is_some_and(|b| {
                        b.site == draw_site::MOVE_CREATION_SPEED
                            || b.site == draw_site::MOVE_DEFINITION_198
                    }) {
                        mover.block = None;
                    }
                    if let Err(e) = world.changed_movement(i, &mut mover) {
                        self.engine_stop.get_or_insert(e);
                    }
                    unit.engine = Some(mover);
                }
                Err(e) => {
                    self.engine_stop.get_or_insert(engine_rng::Unmodelled::new(
                        draw_site::SHOWN_MONSTER_NO_MOVER,
                        format!("make_monster_visible: monster {id} has no movement model: {e}"),
                    ));
                }
            }
        }
    }

    fn attach_located_monster(
        units: &mut entities::UnitMap,
        grid: Option<&MeshGrid>,
        world: &engine_rng::EngineWorld,
        creation: &engine_rng::MarkerCreation,
        i: usize,
        prebuilt_mover: Option<engine_move::EngineMover>,
    ) -> Result<(), engine_rng::Unmodelled> {
        let m = &world.monsters[i];
        let Some(id) = m.unit_key() else {
            return Ok(());
        };
        let unit_tag = FourCC(world.combat(i).unit.0.to_be_bytes());
        let display_archetype = world
            .morphed_units
            .get(&i)
            .map_or(unit_tag, |state| state.unit);
        if units.contains_key(&id) {
            return Err(engine_rng::Unmodelled::new(
                draw_site::NEW_MONSTER_AT_LOCATION_NO_TAGS,
                format!("new_monster_at_location: monster {id} has the key of another unit"),
            ));
        }
        let Some(mut place) = creation.mesh.markers.first().cloned() else {
            return Ok(());
        };
        (place.x, place.y, place.z) = (m.position.0, m.position.1, m.object.z);
        let (px, py, pz) = creation.mesh.marker_world_position(&place, 1.0);
        let position = Vec3Fixed::new(
            Fixed16::from_f32(px),
            Fixed16::from_f32(py),
            Fixed16::from_f32(pz),
        );
        let mut unit =
            UnitEntity::spawn_archetype(id, display_archetype, m.team.max(0) as u8, position);
        let _ = grid;
        unit.position.y = Fixed16::from_raw(
            m.object
                .z
                .wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL),
        );
        let myth = (m.facing >> 7) as i32;
        unit.facing = Angle::from_raw((256 - myth).rem_euclid(512) as u16);
        let object = EngineUnitObject {
            scale: m.object.scale.clamp(0, i32::from(u16::MAX)) as u16,
            vitality: m.object.vitality.clamp(0, i32::from(i16::MAX)) as i16,
            permutation: m.object.permutation,
        };
        unit.engine_object = Some(object);
        unit.health = Fixed16::from_i32(i32::from(object.vitality));
        unit.max_health = engine_max_health(&m.object);
        let mover = match prebuilt_mover {
            Some(mover) => mover,
            None => {
                let def = Self::unit_movement_definition_with_world(
                    &creation.mesh,
                    unit_tag,
                    creation,
                    Some(world),
                    world.formation_globals.gameplay_version,
                )
                .map_err(|e| {
                    engine_rng::Unmodelled::new(
                        draw_site::NEW_MONSTER_AT_LOCATION_NO_TAGS,
                        format!("new_monster_at_location: monster {id} has no movement model: {e}"),
                    )
                })?;
                let mut mover =
                    engine_move::EngineMover::new(def, m.position.0, m.position.1, m.facing);
                mover.place(&world.cells);
                mover.speed = m.speed;
                mover.monster_index = Some(i);
                mover.set_object_scale(m.object.scale);
                mover.passability.neighbours = m.neighbours;
                if mover.block.as_ref().is_some_and(|b| {
                    b.site == draw_site::MOVE_CREATION_SPEED
                        || b.site == draw_site::MOVE_DEFINITION_198
                }) {
                    mover.block = None;
                }
                world.changed_movement(i, &mut mover)?;
                mover
            }
        };
        unit.engine = Some(mover);
        units.insert(id, unit);
        Ok(())
    }

    pub(crate) fn take_cells_change(&mut self, taken: Option<&mut projectiles::FlightTerrain>) {
        let world = &mut self.engine;
        if !std::mem::take(&mut world.cells_changed) {
            return;
        }
        self.engine_terrain = Some((*world.cells).clone());
        let grid = |t: projectiles::FlightTerrain| {
            t.with_models(models::ModelGrid::new(&world.cells, &world.models))
                .with_cell_flags(&world.cells.flags)
                .with_heights(&world.heights)
        };
        self.combat.flight.ground = self.combat.flight.ground.take().map(grid);
        self.combat.flight.terrain = self.combat.flight.terrain.take().map(grid);
        if let Some(t) = taken {
            *t = grid(std::mem::take(t));
        }
    }

    pub(crate) fn apply_engine_orders(&mut self) {
        self.attach_shown_monsters();
        let world = &mut self.engine;
        for i in std::mem::take(&mut world.impassability_updates) {
            let (id, nb) = (world.monsters[i].identifier, world.monsters[i].neighbours);
            if let Some(id) = engine_rng::unit_key(id)
                && let Some(m) = self.units.get_mut(&id).and_then(|u| u.engine.as_mut())
            {
                m.passability.neighbours = nb;
            }
        }
        self.take_cells_change(None);
        let world = &mut self.engine;
        world.pending_attacks.clear();
        let orders = std::mem::take(&mut world.pending_orders);
        for o in orders {
            let id = world.monsters[o.monster].identifier;
            if self.logging_command
                && let Some(trace) = self.command_log.as_mut()
            {
                let points: Vec<String> = o
                    .waypoints
                    .iter()
                    .map(|p| format!("{},{}", p.0, p.1))
                    .collect();
                trace.push(format!(
                    "W t={} m={id} n={} pts={} flags={:#x} facing={:#x}",
                    self.current_tick,
                    o.waypoints.len(),
                    points.join(";"),
                    o.flags,
                    o.facing,
                ));
            }
            if let Some(id) = engine_rng::unit_key(id)
                && let Some(m) = self.units.get_mut(&id).and_then(|u| u.engine.as_mut())
                && let Err(e) = world.order_monster(&o, m)
            {
                self.engine_stop.get_or_insert(e);
            }
        }
    }

    pub(crate) fn lend_movers(&mut self) {
        let world = &mut self.engine;
        world.movers.clear();
        world
            .movers
            .extend(world.monsters.iter().enumerate().map(|(i, m)| {
                if world.recreated_monsters.contains(&i) {
                    return None;
                }
                m.unit_key()
                    .and_then(|id| self.units.get_mut(&id))
                    .and_then(|u| u.engine.take())
            }));
    }

    pub(crate) fn return_movers(&mut self) {
        self.return_movers_to(None);
    }

    fn apply_monster_renames(&mut self) {
        let world = &mut self.engine;
        let start = world.renames_applied.min(world.renamed_monsters.len());
        for &(old, new) in &world.renamed_monsters[start..] {
            if let (Some(old), Some(new)) = (engine_rng::unit_key(old), engine_rng::unit_key(new))
                && let Some(mut u) = self.units.remove(&old)
            {
                u.id = new;
                self.units.insert(new, u);
            }
        }
        world.renames_applied = world.renamed_monsters.len();
    }

    pub(crate) fn return_movers_and_publish(&mut self) {
        let running = self.engine_stop.is_none();
        let (half_w, half_d, cell_size) = self.client_frame();
        self.apply_monster_renames();
        let grid = self.mesh_grid.as_ref();
        let world = &mut self.engine;
        let mut movers = std::mem::take(&mut world.movers);
        let mut prebuilt = Vec::new();
        for (i, (m, mover)) in world.monsters.iter().zip(movers.drain(..)).enumerate() {
            if world.recreated_monsters.contains(&i) {
                if let Some(mover) = mover {
                    prebuilt.push((i, mover));
                }
                continue;
            }
            if let (Some(id), Some(mover)) = (m.unit_key(), mover) {
                if let Some(u) = self.units.get_mut(&id) {
                    let (x, y, facing) = (mover.x, mover.y, mover.facing);
                    let monster_idx = mover.monster_index.filter(|&i| {
                        world
                            .monsters
                            .get(i)
                            .is_some_and(|mon| mon.identifier != 0 && mon.unit_key() == Some(id))
                    });
                    let flags = monster_idx.map_or(0, |i| world.monsters[i].flags);
                    let moving = mover.is_moving(flags);
                    u.engine = Some(mover);
                    let col = Fixed16::from_raw(
                        x.wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL),
                    );
                    let row = Fixed16::from_raw(
                        y.wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL),
                    );
                    u.position.x = half_w - col * cell_size;
                    u.position.z = row * cell_size - half_d;
                    if let Some(i) = monster_idx {
                        let z = if running {
                            world.monsters[i].object.z
                        } else {
                            world.monster_location_height(i, (x, y))
                        };
                        u.position.y = Fixed16::from_raw(
                            z.wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL),
                        );
                        let unit_tag = world
                            .morphed_units
                            .get(&i)
                            .map(|s| s.unit)
                            .unwrap_or_else(|| FourCC(world.combat(i).unit.0.to_be_bytes()));
                        if unit_tag.0 != [0; 4] {
                            u.archetype = unit_tag;
                        }
                        if let Some(o) = u.engine_object.as_mut() {
                            o.permutation = world.monsters[i].object.permutation;
                        }
                    } else if let Some(g) = grid {
                        u.position.y = u.ground_height(g);
                    }
                    let myth = i32::from(facing >> 7);
                    u.facing = Angle::from_raw((256 - myth).rem_euclid(512) as u16);
                    u.state = match (moving, u.state) {
                        (true, UnitState::Idle) => UnitState::Moving,
                        (false, UnitState::Moving) => UnitState::Idle,
                        (_, s) => s,
                    };
                } else if world.shown_monsters.contains(&i) {
                    prebuilt.push((i, mover));
                }
            }
        }
        world.movers = movers;
        self.attach_shown_monsters_with(prebuilt, true, None);
    }

    pub(crate) fn return_movers_to(&mut self, mut ids: Option<&mut Vec<u32>>) {
        self.apply_monster_renames();
        let world = &mut self.engine;
        let mut movers = std::mem::take(&mut world.movers);
        let mut prebuilt = Vec::new();
        for (i, (m, mover)) in world.monsters.iter().zip(movers.drain(..)).enumerate() {
            if world.recreated_monsters.contains(&i) {
                if let Some(mover) = mover {
                    prebuilt.push((i, mover));
                }
                continue;
            }
            if let (Some(id), Some(mover)) = (m.unit_key(), mover) {
                if let Some(u) = self.units.get_mut(&id) {
                    u.engine = Some(mover);
                    if let Some(ids) = ids.as_deref_mut() {
                        ids.push(id);
                    }
                } else if world.shown_monsters.contains(&i) {
                    prebuilt.push((i, mover));
                }
            }
        }
        world.movers = movers;
        self.attach_shown_monsters_with(prebuilt, false, ids);
    }

    pub(crate) fn snapshot_live_monster_ids(&self) -> MonsterIdSnapshot {
        MonsterIdSnapshot {
            ids: self.engine.monsters.iter().map(|m| m.identifier).collect(),
            renames_start: self
                .engine
                .renames_applied
                .min(self.engine.renamed_monsters.len()),
        }
    }

    pub(crate) fn prune_deleted_units(&mut self, before: &MonsterIdSnapshot) {
        for (i, &old_id) in before.ids.iter().enumerate() {
            if old_id == 0
                || self
                    .engine
                    .monsters
                    .get(i)
                    .is_some_and(|m| m.identifier == old_id)
            {
                continue;
            }
            if let Some(old_key) = engine_rng::unit_key(old_id)
                && self
                    .engine
                    .monster_index_by_identifier(old_key as u16)
                    .is_none()
            {
                self.units.remove(&old_key);
            }
        }
        let start = before.renames_start.min(self.engine.renamed_monsters.len());
        let renamed_keys: Vec<u32> = self.engine.renamed_monsters[start..]
            .iter()
            .filter_map(|&(_, new_id)| engine_rng::unit_key(new_id))
            .collect();
        for key in renamed_keys {
            if self
                .engine
                .monster_index_by_identifier(key as u16)
                .is_none()
            {
                self.units.remove(&key);
            }
        }
    }

    pub(crate) fn sync_engine_positions(&mut self) {
        let world = &mut self.engine;
        for i in 0..world.monsters.len() {
            if let Some(id) = world.monsters[i].unit_key()
                && let Some(mv) = self.units.get(&id).and_then(|u| u.engine.as_ref())
            {
                world.move_monster(i, (mv.x, mv.y));
                let m = &mut world.monsters[i];
                m.facing = mv.facing;
                m.object.velocity = mv.velocity;
            }
        }
    }

    fn fixed_object_scale(
        mesh: &MeshTag,
        marker: &mandrake_tag::MarkerEntry,
        tags: &dyn engine_rng::TagSource,
    ) -> Option<i32> {
        let unit = tags.tag(*b"unit", mesh.palette_tag_for_marker(marker)?)?;
        let mons = tags.tag(*b"mons", FourCC::new(unit.get(0..4)?.try_into().ok()?))?;
        let obje = tags.tag(
            *b"obje",
            FourCC::new(mons.get(0x84..0x88)?.try_into().ok()?),
        )?;
        let be16 = |o: usize| obje.get(o..o + 2).map(|b| i16::from_be_bytes([b[0], b[1]]));
        let base = i32::from(be16(0x0c)? as u16);
        (be16(0x0e)? <= 0).then_some(base)
    }

    pub(crate) fn movement_definition(
        mesh: &MeshTag,
        marker: &mandrake_tag::MarkerEntry,
        tags: &dyn engine_rng::TagSource,
        gameplay_version: i32,
    ) -> Result<engine_move::MovementDefinition, String> {
        let unit_tag = mesh
            .palette_tag_for_marker(marker)
            .ok_or_else(|| "no palette entry".to_string())?;
        Self::unit_movement_definition(mesh, unit_tag, tags, gameplay_version)
    }

    fn unit_movement_definition(
        mesh: &MeshTag,
        unit_tag: FourCC,
        tags: &dyn engine_rng::TagSource,
        gameplay_version: i32,
    ) -> Result<engine_move::MovementDefinition, String> {
        Self::unit_movement_definition_with_world(mesh, unit_tag, tags, None, gameplay_version)
    }

    pub(crate) fn unit_movement_definition_with_world(
        mesh: &MeshTag,
        unit_tag: FourCC,
        tags: &dyn engine_rng::TagSource,
        world: Option<&engine_rng::EngineWorld>,
        gameplay_version: i32,
    ) -> Result<engine_move::MovementDefinition, String> {
        let unit = tags
            .tag(*b"unit", unit_tag)
            .filter(|u| u.len() >= 8)
            .ok_or_else(|| format!("unit {unit_tag} missing"))?;
        let mons_tag = FourCC::new([unit[0], unit[1], unit[2], unit[3]]);
        let core_tag = FourCC::new([unit[4], unit[5], unit[6], unit[7]]);
        let mons = tags
            .tag(*b"mons", mons_tag)
            .ok_or_else(|| format!("mons {mons_tag} missing"))?;
        let collection = tags
            .tag(*b"core", core_tag)
            .and_then(|c| mandrake_tag::CollectionReference::from_bytes(&c).ok())
            .ok_or_else(|| format!("core {core_tag} missing"))?
            .collection_tag;
        if let Some(headers) = world.and_then(|w| w.collections.get(&collection)) {
            return engine_move::MovementDefinition::from_tags(
                mons_tag,
                &mons,
                headers,
                gameplay_version,
            );
        }
        let mut headers = tags
            .tag(*b".256", collection)
            .and_then(|d| mandrake_tag::sequence_headers(&d).ok())
            .ok_or_else(|| format!("collection {collection} missing"))?;
        engine_rng::equalize_collection_for_palette(mesh, tags, collection, &mut headers)
            .map_err(|e| format!("{e:?}"))?;
        engine_move::MovementDefinition::from_tags(mons_tag, &mons, &headers, gameplay_version)
    }

    pub fn resolve_command_units(&self, ids: &[u16]) -> Vec<u32> {
        ids.iter()
            .take(0x7e)
            .filter(|&&id| id != 0)
            .filter(|&&id| {
                self.engine
                    .monsters
                    .iter()
                    .any(|m| m.identifier as u16 == id)
            })
            .map(|&id| u32::from(id))
            .collect()
    }

    pub fn unit_world_position(&self, id: u32) -> Option<(i32, i32)> {
        self.units
            .get(&id)
            .and_then(|u| u.engine.as_ref())
            .map(|m| (m.x, m.y))
    }

    pub fn set_mesh_grid(&mut self, grid: MeshGrid) {
        self.mesh_grid = Some(grid);
    }

    pub fn load_mesh(&mut self, mesh: &MeshTag) {
        self.mesh_grid = Some(MeshGrid::from_mesh(mesh));
    }

    pub fn spawn_unit(&mut self, archetype: FourCC, team: u8, position: Vec3Fixed) -> u32 {
        while self.units.contains_key(&self.next_unit_id) {
            self.next_unit_id += 1;
        }
        let id = self.next_unit_id;
        self.next_unit_id += 1;
        self.spawn_unit_with_id(id, archetype, team, position)
    }

    pub fn spawn_unit_with_id(
        &mut self,
        id: u32,
        archetype: FourCC,
        team: u8,
        position: Vec3Fixed,
    ) -> u32 {
        let mut unit = UnitEntity::spawn_archetype(id, archetype, team, position);
        if let Some(ref grid) = self.mesh_grid {
            unit.position.y = unit.ground_height(grid);
        }

        self.units.insert(id, unit);
        id
    }

    pub fn spawn_initial_units_from_mesh(&mut self, mesh: &MeshTag) -> Vec<u32> {
        let mut spawned = Vec::new();
        for placement in mesh.unit_placements(1.0) {
            let pos = Vec3Fixed::new(
                Fixed16::from_f32(placement.position.0),
                Fixed16::from_f32(placement.position.1),
                Fixed16::from_f32(placement.position.2),
            );
            let team = placement.team.max(0) as u8;
            let uid = match u32::try_from(placement.marker_id) {
                Ok(id) if id > 0 && !self.units.contains_key(&id) => {
                    self.spawn_unit_with_id(id, placement.unit_tag, team, pos)
                }
                _ => self.spawn_unit(placement.unit_tag, team, pos),
            };
            if let Some(unit) = self.units.get_mut(&uid) {
                let myth = ((placement.yaw as u16) >> 7) as i32;
                unit.facing = Angle::from_raw((256 - myth).rem_euclid(512) as u16);
            }
            spawned.push(uid);
        }
        spawned
    }

    pub fn spawn_units_for_monsters(
        &mut self,
        mesh: &MeshTag,
        monsters: &[engine_rng::EngineMonster],
    ) -> Vec<u32> {
        let placements = mesh.unit_placements(1.0);
        let mut spawned = Vec::new();
        for m in monsters {
            if m.flags & 0x4000_0000 != 0 || m.object.no_shape {
                continue;
            }
            let (Some(uid), Some(placement)) = (
                m.unit_key(),
                placements.iter().find(|p| p.marker_id == m.identifier),
            ) else {
                continue;
            };
            if uid == 0 || self.units.contains_key(&uid) {
                continue;
            }
            let pos = Vec3Fixed::new(
                Fixed16::from_f32(placement.position.0),
                Fixed16::from_f32(placement.position.1),
                Fixed16::from_f32(placement.position.2),
            );
            let unit_tag = ({
                let u = self.engine.combat(m.index).unit.0;
                (u != 0).then_some(FourCC(u.to_be_bytes()))
            })
            .unwrap_or(placement.unit_tag);
            self.spawn_unit_with_id(uid, unit_tag, m.team.max(0) as u8, pos);
            if let Some(unit) = self.units.get_mut(&uid) {
                let myth = ((placement.yaw as u16) >> 7) as i32;
                unit.facing = Angle::from_raw((256 - myth).rem_euclid(512) as u16);
                let object = EngineUnitObject {
                    scale: m.object.scale.clamp(0, i32::from(u16::MAX)) as u16,
                    vitality: m.object.vitality.clamp(0, i32::from(i16::MAX)) as i16,
                    permutation: m.object.permutation,
                };
                unit.engine_object = Some(object);
                unit.health = Fixed16::from_i32(i32::from(object.vitality));
                unit.max_health = engine_max_health(&m.object);
            }
            spawned.push(uid);
        }
        spawned
    }
}

#[cfg(test)]
mod rename_mover_tests {
    use super::*;
    use crate::engine_move::{ModeState, MoveMode};

    fn sim_with_monsters(ids: &[i16]) -> Simulation {
        let mut sim = Simulation::new(1);
        let mut w = crate::collide::tests::world((10_000, 10_000), (20_000, 10_000));
        while w.monsters.len() < ids.len() {
            let mut extra = w.monsters[0].clone();
            extra.index = w.monsters.len();
            extra.object.index = 20 + w.monsters.len() as i32;
            extra.position = (10_000 + w.monsters.len() as i32 * 5_000, 10_000);
            w.monsters.push(extra);
        }
        w.monsters.truncate(ids.len());
        w.combat.clear();
        for (i, &id) in ids.iter().enumerate() {
            w.monsters[i].index = i;
            w.monsters[i].identifier = id;
            w.monsters[i].mode = 1;
            w.monsters[i].object.vitality = 0x100;
            w.monsters[i].object.max_vitality = 0x100;
            let key = engine_rng::unit_key(id).unwrap();
            let mut u = UnitEntity::spawn_archetype(
                key,
                FourCC::new(*b"warr"),
                0,
                Vec3Fixed::new(Fixed16::ZERO, Fixed16::ZERO, Fixed16::ZERO),
            );
            u.health = Fixed16::from_i32(0x100);
            u.max_health = Fixed16::from_i32(0x100);
            let mut mv = crate::collide::tests::mover(w.monsters[i].position, (0, 0));
            mv.monster_index = Some(i);
            u.engine = Some(mv);
            sim.units.insert(key, u);
        }
        sim.set_engine_world(w);
        sim
    }

    #[test]
    fn reused_min_identifier_in_mode_15_keeps_mover_after_prior_double_rename() {
        let mut sim = sim_with_monsters(&[100, 200]);

        let mut actions = None;
        sim.in_engine_stage(0, &mut actions, 0, |h, _| {
            h.world.rename_monster(0);
            Ok(())
        })
        .unwrap();
        assert_eq!(sim.engine.monsters[0].identifier, i16::MIN);

        sim.in_engine_stage(1, &mut actions, 0, |h, _| {
            h.world.rename_monster(0);
            Ok(())
        })
        .unwrap();
        assert_eq!(sim.engine.monsters[0].identifier, i16::MIN + 1);

        let before_kill = sim.snapshot_live_monster_ids();
        sim.in_engine_stage(2, &mut actions, 0, |h, _| h.delete_monster())
            .unwrap();
        sim.prune_deleted_units(&before_kill);
        assert!(!sim.units.contains_key(&0x8000));
        assert!(!sim.units.contains_key(&0x8001));

        sim.in_engine_stage(3, &mut actions, 1, |h, mv| {
            h.world.rename_monster(1);
            mv.unwrap()
                .set_mode(MoveMode::Flinching, ModeState::Value(0), h)
        })
        .unwrap();
        assert_eq!(sim.engine.monsters[1].identifier, i16::MIN);
        assert_eq!(sim.engine.monsters[1].mode, 15);
        assert!(sim.units.contains_key(&0x8000));
        assert!(sim.units[&0x8000].engine.is_some());

        sim.lend_movers();
        sim.return_movers();
        assert!(sim.units.contains_key(&0x8000));
        assert!(!sim.units.contains_key(&0x8001));
        assert!(sim.units[&0x8000].engine.is_some());

        sim.step_with_commands();
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        assert!(sim.units.contains_key(&0x8000));
        assert!(sim.units[&0x8000].engine.is_some());
    }

    #[test]
    fn reused_min_identifier_replaces_stale_deleted_unit_in_same_stage() {
        let mut sim = sim_with_monsters(&[i16::MIN, 200]);
        sim.units.get_mut(&0x8000).unwrap().health = Fixed16::ZERO;

        let before = sim.snapshot_live_monster_ids();
        sim.lend_movers();
        sim.engine.monsters[0].identifier = 0;
        sim.engine.movers[0] = None;
        sim.engine.rename_monster(1);
        assert_eq!(sim.engine.monsters[1].identifier, i16::MIN);
        sim.engine.monsters[1].mode = 15;
        sim.return_movers_and_publish();
        sim.prune_deleted_units(&before);

        assert!(!sim.units.contains_key(&200));
        let unit = sim.units.get(&0x8000).expect("reused -32768 unit");
        assert!(unit.health > Fixed16::ZERO);
        assert_eq!(unit.engine.as_ref().and_then(|m| m.monster_index), Some(1));

        sim.step_with_commands();
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
    }

    #[test]
    fn same_stage_rename_and_death_prunes_renamed_key_despite_prior_history() {
        let mut sim = sim_with_monsters(&[100, 200, 300]);
        let mut actions = None;

        sim.in_engine_stage(0, &mut actions, 0, |h, _| {
            h.world.rename_monster(0);
            h.world.rename_monster(0);
            Ok(())
        })
        .unwrap();
        let before_kill = sim.snapshot_live_monster_ids();
        sim.in_engine_stage(1, &mut actions, 0, |h, _| h.delete_monster())
            .unwrap();
        sim.prune_deleted_units(&before_kill);

        sim.in_engine_stage(2, &mut actions, 1, |h, _| {
            h.world.rename_monster(1);
            Ok(())
        })
        .unwrap();
        sim.in_engine_stage(2, &mut actions, 2, |h, _| {
            h.world.rename_monster(2);
            Ok(())
        })
        .unwrap();
        assert_eq!(sim.engine.monsters[1].identifier, i16::MIN);
        assert_eq!(sim.engine.monsters[2].identifier, i16::MIN + 1);

        let before_stage = sim.snapshot_live_monster_ids();
        sim.lend_movers();
        sim.engine.rename_monster(1);
        assert_eq!(sim.engine.monsters[1].identifier, i16::MIN + 2);
        sim.engine.monsters[1].identifier = 0;
        sim.engine.movers[1] = None;
        sim.return_movers();
        sim.prune_deleted_units(&before_stage);

        assert!(!sim.units.contains_key(&0x8000));
        assert!(!sim.units.contains_key(&0x8002));
        assert!(sim.units.contains_key(&0x8001));
        assert!(sim.units[&0x8001].engine.is_some());
    }

    #[test]
    fn checkpoint_restore_preserves_renames_applied_cursor() {
        let mut sim = sim_with_monsters(&[100, 200]);
        let mut actions = None;

        sim.in_engine_stage(0, &mut actions, 0, |h, _| {
            h.world.rename_monster(0);
            h.world.rename_monster(0);
            Ok(())
        })
        .unwrap();
        let before_kill = sim.snapshot_live_monster_ids();
        sim.in_engine_stage(1, &mut actions, 0, |h, _| h.delete_monster())
            .unwrap();
        sim.prune_deleted_units(&before_kill);

        sim.in_engine_stage(2, &mut actions, 1, |h, mv| {
            h.world.rename_monster(1);
            mv.unwrap()
                .set_mode(MoveMode::Flinching, ModeState::Value(0), h)
        })
        .unwrap();

        let cp = sim.checkpoint();
        sim.restore_checkpoint(&cp);

        sim.step_with_commands();
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        assert!(sim.units.contains_key(&0x8000));
        assert!(!sim.units.contains_key(&0x8001));
        assert!(sim.units[&0x8000].engine.is_some());
    }

    #[test]
    fn recreated_monsters_cleared_without_marker_creation() {
        let mut sim = sim_with_monsters(&[100]);
        sim.lend_movers();
        sim.engine.recreated_monsters.push(0);
        sim.return_movers_and_publish();
        assert!(sim.engine.recreated_monsters.is_empty());
    }

    #[test]
    fn petrified_living_monster_with_non_positive_vitality_keeps_mover_across_lend_and_return() {
        let mut sim = sim_with_monsters(&[100]);
        sim.engine.monsters[0].mode = 11;
        sim.engine.monsters[0].object.vitality = -1;
        let u = sim.units.get_mut(&100).unwrap();
        u.health = Fixed16::ZERO;
        u.engine.as_mut().unwrap().mode = MoveMode::Held;
        u.engine.as_mut().unwrap().pose_timer = 5;

        sim.lend_movers();
        assert!(sim.engine.movers[0].is_some());

        sim.return_movers_and_publish();
        assert!(sim.units[&100].engine.is_some());

        sim.step_with_commands();
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        assert!(sim.units[&100].engine.is_some());
    }

    struct MemoryTags(std::collections::HashMap<([u8; 4], FourCC), Vec<u8>>);

    impl engine_rng::TagSource for MemoryTags {
        fn tag(&self, group: [u8; 4], id: FourCC) -> Option<Vec<u8>> {
            self.0.get(&(group, id)).cloned()
        }
    }

    fn synthetic_collection_bytes() -> Vec<u8> {
        let header_size = 320usize;
        let seq_ref_size = 128usize;
        let seq_hdr_size = 64usize;
        let mut data = vec![0u8; header_size + seq_ref_size + seq_hdr_size];
        data[0x80..0x84].copy_from_slice(&1i32.to_be_bytes());
        data[0x84..0x88].copy_from_slice(&0i32.to_be_bytes());
        let sref = header_size;
        data[sref + 64..sref + 68].copy_from_slice(&(seq_ref_size as i32).to_be_bytes());
        let sh = header_size + seq_ref_size;
        data[sh + 0x08..sh + 0x0a].copy_from_slice(&1i16.to_be_bytes());
        data[sh + 0x0a..sh + 0x0c].copy_from_slice(&4i16.to_be_bytes());
        data[sh + 0x0c..sh + 0x0e].copy_from_slice(&1i16.to_be_bytes());
        data[sh + 0x0e..sh + 0x10].copy_from_slice(&1i16.to_be_bytes());
        data
    }

    fn synthetic_loaded_sim() -> (Simulation, FourCC, i16, i16) {
        let unit_tag = FourCC::new(*b"utst");
        let mons_tag = FourCC::new(*b"mtst");
        let core_tag = FourCC::new(*b"ctst");
        let coll_tag = FourCC::new(*b"2tst");
        let obje_tag = FourCC::new(*b"otst");
        let visible_id = 10001i16;
        let hidden_id = 10002i16;

        let cells_bytes = 32 * 32 * 12;
        let pal_offset = cells_bytes;
        let pal_bytes = 32;
        let mkr_offset = pal_offset + pal_bytes;
        let mkr_bytes = 64 * 2;
        let mut mesh_bytes = vec![0u8; 1024 + mkr_offset + mkr_bytes];
        mesh_bytes[0..4].copy_from_slice(b"00tm");
        mesh_bytes[4..8].copy_from_slice(b"wate");
        mesh_bytes[8..10].copy_from_slice(&1u16.to_be_bytes());
        mesh_bytes[10..12].copy_from_slice(&1u16.to_be_bytes());
        mesh_bytes[16..20].copy_from_slice(&(cells_bytes as u32).to_be_bytes());
        mesh_bytes[36..40].copy_from_slice(&1u32.to_be_bytes());
        mesh_bytes[40..44].copy_from_slice(&(pal_offset as u32).to_be_bytes());
        mesh_bytes[52..56].copy_from_slice(&2u32.to_be_bytes());
        mesh_bytes[56..60].copy_from_slice(&(mkr_offset as u32).to_be_bytes());

        let pal = 1024 + pal_offset;
        mesh_bytes[pal..pal + 2].copy_from_slice(&3i16.to_be_bytes());
        mesh_bytes[pal + 2..pal + 4].copy_from_slice(&0x10u16.to_be_bytes());
        mesh_bytes[pal + 4..pal + 8].copy_from_slice(&unit_tag.0);

        let write_marker = |buf: &mut [u8], slot: usize, flags: u32, id: i16, x: i32| {
            let mkr = 1024 + mkr_offset + slot * 64;
            buf[mkr..mkr + 4].copy_from_slice(&flags.to_be_bytes());
            buf[mkr + 4..mkr + 6].copy_from_slice(&3i16.to_be_bytes());
            buf[mkr + 8..mkr + 10].copy_from_slice(&id.to_be_bytes());
            buf[mkr + 12..mkr + 16].copy_from_slice(&x.to_be_bytes());
            buf[mkr + 16..mkr + 20].copy_from_slice(&8192i32.to_be_bytes());
        };
        write_marker(&mut mesh_bytes, 0, 0, visible_id, 8192);
        write_marker(&mut mesh_bytes, 1, 1, hidden_id, 12288);

        let mut tags_map = std::collections::HashMap::new();
        let mut unit = vec![0u8; 16];
        unit[0..4].copy_from_slice(&mons_tag.0);
        unit[4..8].copy_from_slice(&core_tag.0);
        tags_map.insert((*b"unit", unit_tag), unit);

        let mut core = vec![0u8; 8];
        core[0..4].copy_from_slice(&coll_tag.0);
        core[4..6].copy_from_slice(&1i16.to_be_bytes());
        tags_map.insert((*b"core", core_tag), core);
        tags_map.insert((*b".256", coll_tag), synthetic_collection_bytes());

        let mut obje = vec![0u8; 64];
        obje[0x08..0x0a].copy_from_slice(&100i16.to_be_bytes());
        obje[0x0c..0x0e].copy_from_slice(&0x0100u16.to_be_bytes());
        for off in (0x10..0x22).step_by(2) {
            obje[off..off + 2].copy_from_slice(&0x0100i16.to_be_bytes());
        }
        tags_map.insert((*b"obje", obje_tag), obje);

        let mut mons = vec![0u8; 0x224];
        mons[0x04..0x08].copy_from_slice(&coll_tag.0);
        mons[0x0e..0x10].copy_from_slice(&(-1i16).to_be_bytes());
        mons[0x1c..0x1e].copy_from_slice(&(-1i16).to_be_bytes());
        mons[0x1e..0x20].copy_from_slice(&(-1i16).to_be_bytes());
        mons[0x20..0x22].copy_from_slice(&(-1i16).to_be_bytes());
        mons[0x22..0x24].copy_from_slice(&(-1i16).to_be_bytes());
        mons[0x2a..0x2c].copy_from_slice(&(-1i16).to_be_bytes());
        mons[0x48..0x58].fill(1);
        mons[0x5a..0x5c].copy_from_slice(&0x80i16.to_be_bytes());
        mons[0x5c..0x6c].fill(0x80);
        mons[0x7e..0x80].copy_from_slice(&0x40i16.to_be_bytes());
        mons[0x84..0x88].copy_from_slice(&obje_tag.0);
        for off in [
            0x3c, 0x18c, 0x194, 0x1a0, 0x1a4, 0x1ac, 0x1e4, 0x1e8, 0x1ec, 0x208, 0x220,
        ] {
            mons[off..off + 4].fill(0xff);
        }
        tags_map.insert((*b"mons", mons_tag), mons);

        let tags = MemoryTags(tags_map);
        let mesh = MeshTag::from_bytes(&mesh_bytes).unwrap();
        let mut sim = Simulation::command_line_game(1);
        let setup = sim.set_up_map(
            &crate::setup::MapSource {
                mesh_data: &mesh_bytes,
                mesh: &mesh,
                tags: &tags,
                params: engine_rng::GameParameters::COMMAND_LINE,
            },
            crate::setup::SetupRole::Game { live: false },
        );
        assert!(setup.load.is_ok(), "{:?}", setup.load);
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        (sim, unit_tag, visible_id, hidden_id)
    }

    #[test]
    fn ensure_mover_builds_on_demand_without_rng_and_respects_guards() {
        let (mut sim, _, _, _) = synthetic_loaded_sim();
        sim.lend_movers();
        let rng_before = sim.rng.state;
        sim.engine.movers[0] = None;

        sim.engine.active_mover_monster = Some(0);
        assert!(!sim.engine.ensure_mover(0).unwrap());
        assert!(sim.engine.movers[0].is_none());
        sim.engine.active_mover_monster = None;

        assert!(sim.engine.ensure_mover(0).unwrap());
        assert!(sim.engine.movers[0].is_some());
        assert_eq!(sim.rng.state, rng_before);

        sim.engine.movers[0] = None;
        sim.engine.monsters[0].identifier = 0;
        assert!(!sim.engine.ensure_mover(0).unwrap());
        assert!(sim.engine.movers[0].is_none());
    }

    #[test]
    fn mid_game_spawn_and_visibility_eagerly_build_movers_for_same_stage_damage_panic_and_owner_change()
     {
        let (mut sim, unit_tag, _, hidden_id) = synthetic_loaded_sim();
        sim.lend_movers();

        let (mut rng_state, mut sites) = (BungieRng::new(7), engine_rng::SiteCounts::default());
        let mut rng = engine_rng::EngineRng {
            rng: &mut rng_state,
            sites: &mut sites,
        };

        let shown_idx = sim
            .engine
            .make_monster_visible(hidden_id, -1, &mut rng, 0)
            .unwrap()
            .expect("hidden marker spawned");
        assert!(sim.engine.movers[shown_idx].is_some());

        let dmg = mandrake_tag::projectile::DamageDefinition {
            damage_type: 0,
            flags: 0,
            damage_lower_bound: 10,
            damage_delta: 0,
            radius_lower_bound: 0,
            radius_delta: 0,
            word_0c: 0,
            word_0e: 0,
        };
        let mut hit =
            crate::engine_damage::DamageInfo::new(crate::statistics::UnitRef::NONE, -1, 0);
        hit.amount = 10;
        sim.engine
            .engine_hit_monster(&mut rng, shown_idx, FourCC::new(*b"test"), 0, &dmg, hit)
            .unwrap();
        assert_eq!(sim.engine.monsters[shown_idx].mode, 15);

        {
            let mut actions = None;
            let mut host = crate::engine_attack::NoHost;
            let mut hooks = engine_rng::WorldHooks {
                world: &mut sim.engine,
                actions: &mut actions,
                rng: &mut rng,
                monster: shown_idx,
                time: 0,
                host: &mut host,
            };
            hooks.panic_monster(None).unwrap();
            assert_eq!(
                hooks.world.monsters[shown_idx].mode,
                MoveMode::Taunting.byte()
            );
            hooks.change_monster_owner(None, -1, false).unwrap();
        }

        let player = sim.engine.monsters[0].owner;
        let located_idx = sim
            .engine
            .new_monster_at_location(
                unit_tag,
                player,
                (0, 0),
                engine_rng::MonsterLocation {
                    x: 10240,
                    y: 8192,
                    z: 0,
                    facing: 0,
                },
                &mut rng,
            )
            .unwrap()
            .expect("located monster spawned");
        assert!(sim.engine.movers[located_idx].is_some());
        let mut hit2 =
            crate::engine_damage::DamageInfo::new(crate::statistics::UnitRef::NONE, -1, 0);
        hit2.amount = 10;
        sim.engine
            .engine_hit_monster(&mut rng, located_idx, FourCC::new(*b"test"), 0, &dmg, hit2)
            .unwrap();
        assert_eq!(sim.engine.monsters[located_idx].mode, 15);

        let shown_key = sim.engine.monsters[shown_idx].unit_key().unwrap();
        let located_key = sim.engine.monsters[located_idx].unit_key().unwrap();
        sim.return_movers_and_publish();
        assert!(
            sim.units
                .get(&shown_key)
                .and_then(|u| u.engine.as_ref())
                .is_some()
        );
        assert!(
            sim.units
                .get(&located_key)
                .and_then(|u| u.engine.as_ref())
                .is_some()
        );
    }

    #[test]
    fn prebuilt_mover_preserved_when_recreated_non_empty_and_shown_empty() {
        let (mut sim, _, _, hidden_id) = synthetic_loaded_sim();
        sim.lend_movers();

        let creation = sim.engine.marker_creation.clone().unwrap();
        let mut marker = creation.unit_marker(hidden_id).unwrap().clone();
        marker.flags &= !1;
        let (mut rng_state, mut sites) = (BungieRng::new(9), engine_rng::SiteCounts::default());
        let mut rng = engine_rng::EngineRng {
            rng: &mut rng_state,
            sites: &mut sites,
        };

        let i = sim
            .engine
            .new_monster_from_marker(&creation, &marker, &mut rng)
            .unwrap()
            .expect("monster created from marker");
        assert!(sim.engine.shown_monsters.is_empty());
        assert!(sim.engine.recreated_monsters.contains(&i));
        let mv = sim.engine.movers[i].as_mut().expect("eager mover built");
        mv.pose_timer = 17;

        let key = sim.engine.monsters[i].unit_key().unwrap();
        sim.return_movers();
        assert!(sim.engine.recreated_monsters.is_empty());
        assert_eq!(
            sim.units
                .get(&key)
                .and_then(|u| u.engine.as_ref())
                .map(|m| m.pose_timer),
            Some(17),
        );
    }

    #[test]
    fn a_player_who_joins_mid_game_gets_their_own_unit_definitions() {
        use crate::save_restore::ADD_PLAYER;
        let (mut sim, unit_tag, _, _) = synthetic_loaded_sim();
        sim.engine.formation_globals.gameplay_version =
            mandrake_common::game_options::GAMEPLAY_1_8_5;
        sim.engine.players.teams = vec![crate::players::Team {
            flags: 0,
            players: 0,
            player: -1,
        }];
        let before = sim.engine.players.players.len();
        let join = |id: i32, name: &[u8]| {
            let mut raw = vec![0u8; 0x60];
            raw[0..4].copy_from_slice(&id.to_be_bytes());
            raw[0x10..0x10 + name.len()].copy_from_slice(name);
            mandrake_rec::CommandPacket {
                tick: 0,
                player_index: 0xff,
                command_type: mandrake_rec::CommandType::from_u8(ADD_PLAYER),
                payload: mandrake_rec::CommandPayload::Unknown(mandrake_rec::RawCommand {
                    command_type: ADD_PLAYER,
                    data: raw.clone(),
                }),
                raw_payload: raw,
            }
        };
        sim.execute_monster_command(&join(7, b"Newcomer"));
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        assert_eq!(sim.engine.players.players.len(), before + 1);
        let key = (u32::from_be_bytes(unit_tag.0), before as i16);
        let row = sim.engine.unit_rows.get(&key);
        assert_eq!(row.expect("their unit definition").owner, before as i16);

        // Someone who dropped comes back with another id, and is known by their name.
        sim.engine.players.players[before].flags |= 4;
        sim.execute_monster_command(&join(9, b"Newcomer"));
        assert_eq!(sim.engine.players.players.len(), before + 1);
        assert_eq!(sim.engine.players.players[before].id, 9);
    }
}

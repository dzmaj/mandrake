use mandrake_common::FourCC;
use mandrake_common::game_options;
use mandrake_math::{Fixed16, Vec3Fixed};
use mandrake_tag::{MeshTag, SequenceHeader, SequenceWorldBounds};

use crate::Simulation;
use crate::combat::{CombatEvent, frequency_corrected};
use crate::draw_site;
use crate::engine_move::arctangent;
use crate::engine_rng::Unmodelled;
use crate::projectiles::{
    COLLISION_CHANCE_VERSION_CUT, CollisionObject, FREQUENCY_DRAW_SITE, FlightDefinition,
    FlightProjectile, FlightStep, FlightTerrain, kind,
};

fn flight_definition<'a>(
    engine: &'a crate::engine_rng::EngineWorld,
    definitions: &'a crate::combat::CombatDefinitions,
    tag: FourCC,
) -> Option<&'a std::sync::Arc<FlightDefinition>> {
    engine
        .catalog
        .flights
        .get(&tag)
        .or_else(|| definitions.flights.get(&tag))
}

#[derive(Clone, Copy)]
struct DetonateProjectile {
    flags: u32,
    impact_frequency: u16,
    stain_sequence: i16,
    collection: Option<FourCC>,
    damage: mandrake_tag::projectile::DamageDefinition,
    raw_damage_flags: u16,
    detonation_group: Option<FourCC>,
    group_scale: i16,
}

impl DetonateProjectile {
    fn of(p: &mandrake_tag::projectile::ProjectileDefinition) -> Self {
        Self {
            flags: p.flags,
            impact_frequency: p.impact_frequency,
            stain_sequence: if p.collection.is_some() {
                p.sequences[1]
            } else {
                -1
            },
            collection: p.collection,
            damage: p.effective_damage(),
            raw_damage_flags: p.damage.flags,
            detonation_group: p.detonation_group,
            group_scale: p.group_scale(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FlightState {
    pub replace_depth: i32,
    pub replace_overflow: bool,
    pub terrain: Option<FlightTerrain>,
    pub flights: crate::record_list::RecordList<Box<FlightProjectile>>,
    pub reports: Vec<(u32, Unmodelled)>,
    pub scenery: Vec<CollisionObject>,
    pub(crate) detonating: Option<crate::explosions::ExplosionInfo>,
    pub(crate) detonating_records: Vec<crate::explosions::ExplosionSource>,
    pub(crate) detonate_at: Option<([i32; 3], i32)>,
    pub(crate) area_scans: u32,
    pub(crate) relinked: Vec<(i32, u64)>,
    pub scenery_damage: std::collections::BTreeMap<i32, crate::explosions::SceneryDamage>,
    pub ground: Option<FlightTerrain>,
    pub dormant: Vec<DormantObject>,
    pub stains: Vec<Stain>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Stain {
    pub collection: FourCC,
    pub sequence: i16,
    pub point: [i32; 3],
    pub random: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DormantObject {
    pub definition: FourCC,
    pub object: crate::engine_rng::EngineObject,
    pub position: [i32; 3],
    pub facing: u16,
    pub record_36: i16,
    pub flags_3d: u8,
    pub elevation: u16,
    pub cell_link: u64,
}

pub(crate) fn sleep_projectile(
    p: &mut FlightProjectile,
    flags: Option<&crate::flags::FlagData>,
) -> Option<DormantObject> {
    let mut o = p.shape.take()?;
    o.kind = 4;
    if o.flags & 0x10_0000 != 0
        && let Some(flag) = flags.and_then(|f| f.flag_of_object(o.index))
    {
        o.flags |= 0x400;
        o.kind = crate::flags::OBJECT_KIND_FLAG;
        o.owner = flag;
    }
    o.flags |= 0x110;
    o.velocity = [p.object.vx, p.object.vy, p.object.vz];
    Some(DormantObject {
        definition: p.definition,
        object: o,
        position: [p.object.x, p.object.y, p.object.z],
        facing: p.facing,
        record_36: p.record_36,
        flags_3d: (p.record_flags & 0xe0) as u8,
        elevation: p.elevation,
        cell_link: p.cell_link,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProjectileView {
    pub kind: crate::views::ObjectKind,
    pub id: u32,
    pub record: i32,
    pub object: i32,
    pub definition: FourCC,
    pub owner: u32,
    pub target: Option<u32>,
    pub world: [i32; 3],
    pub position: Vec3Fixed,
    pub velocity: [i16; 3],
    pub facing: u16,
    pub elevation: u16,
    pub heading: u16,
    pub pitch: u16,
    pub launched_tick: u32,
    pub collection: FourCC,
    pub sequence: u8,
    pub frame: i8,
    pub view: u8,
    pub scale: i32,
    pub flags: u32,
    pub hidden: bool,
    pub mirror_x: bool,
    pub mirror_y: bool,
    pub permutation: i16,
    pub shading_slot: u8,
    pub core: Option<FourCC>,
    pub transfer: (u8, u8, u8),
}

#[derive(Clone, Default)]
pub struct ObjectHistoryMap {
    at: Vec<u32>,
    entries: Vec<(i32, ObjectHistory)>,
    order: Vec<(i32, u32)>,
    first_monster: crate::entities::UnitIdMap<usize>,
}

impl ObjectHistoryMap {
    const DENSE: usize = 1 << 16;

    fn dense(index: i32) -> Option<usize> {
        usize::try_from(index).ok().filter(|&i| i < Self::DENSE)
    }

    fn position(&self, index: i32) -> Option<usize> {
        match Self::dense(index) {
            Some(i) => match self.at.get(i) {
                None | Some(0) => None,
                Some(&k) => Some(k as usize - 1),
            },
            None => self.entries.iter().position(|e| e.0 == index),
        }
    }

    pub fn get(&self, index: &i32) -> Option<&ObjectHistory> {
        self.position(*index).map(|k| &self.entries[k].1)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn remove(&mut self, index: &i32) -> Option<ObjectHistory> {
        let k = self.position(*index)?;
        if let Some(i) = Self::dense(*index) {
            self.at[i] = 0;
        }
        let gone = self.entries.swap_remove(k);
        if let Some(moved) = self.entries.get(k)
            && let Some(i) = Self::dense(moved.0)
        {
            self.at[i] = k as u32 + 1;
        }
        Some(gone.1)
    }

    pub fn clear(&mut self) {
        for e in &self.entries {
            if let Some(i) = Self::dense(e.0) {
                self.at[i] = 0;
            }
        }
        self.entries.clear();
    }

    fn put(&mut self, index: i32, replace: bool, h: ObjectHistory) {
        let found = match Self::dense(index) {
            Some(i) => {
                if i >= self.at.len() {
                    self.at.resize((i + 1).next_power_of_two(), 0);
                }
                match self.at[i] {
                    0 => {
                        self.at[i] = self.entries.len() as u32 + 1;
                        None
                    }
                    k => Some(k as usize - 1),
                }
            }
            None => self.entries.iter().position(|e| e.0 == index),
        };
        match found {
            Some(k) if replace => self.entries[k].1 = h,
            Some(_) => {}
            None => self.entries.push((index, h)),
        }
    }

    fn sorted(&self) -> Vec<(i32, &ObjectHistory)> {
        let mut v: Vec<(i32, &ObjectHistory)> = self.entries.iter().map(|e| (e.0, &e.1)).collect();
        v.sort_unstable_by_key(|e| e.0);
        v
    }
}

impl std::fmt::Debug for ObjectHistoryMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.sorted()).finish()
    }
}

impl PartialEq for ObjectHistoryMap {
    fn eq(&self, other: &Self) -> bool {
        self.sorted() == other.sorted()
    }
}

impl ObjectHistory {
    fn of_object(
        o: &crate::engine_rng::EngineObject,
        position: [i32; 3],
        velocity: [i16; 3],
        facing: u16,
        elevation: u16,
    ) -> Self {
        Self {
            position,
            velocity,
            facing,
            elevation,
            scale: o.scale,
            collection: o.collection,
            sequence: o.sequence,
            permutation: o.permutation,
            shading_slot: o.shading_slot,
            core: o.core,
            frame: o.frame,
            view: o.view,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectHistory {
    pub position: [i32; 3],
    pub velocity: [i16; 3],
    pub facing: u16,
    pub elevation: u16,
    pub scale: i32,
    pub collection: FourCC,
    pub sequence: u8,
    pub permutation: i16,
    pub shading_slot: u8,
    pub core: Option<FourCC>,
    pub frame: i8,
    pub view: u8,
}

impl Simulation {
    pub fn attach_projectile_flight(&mut self, mesh: &MeshTag) {
        let mut terrain = FlightTerrain::from_mesh(mesh);
        {
            let w = &self.engine;
            terrain = terrain
                .with_media(w.media.clone())
                .with_models(crate::models::ModelGrid::new(&w.cells, &w.models))
                .with_cell_flags(&w.cells.flags)
                .with_heights(&w.heights)
                .with_ceiling(w.flight_ceiling());
        }
        self.combat.flight.scenery = self.scenery_cylinders(mesh);
        self.combat.flight.terrain = Some(terrain);
    }

    pub(crate) fn scenery_cylinders(&self, mesh: &MeshTag) -> Vec<CollisionObject> {
        let world = &self.engine;
        let mut scenery: Vec<(u64, CollisionObject)> = Vec::new();
        for sc in &world.scenery {
            let o = &sc.object;
            if sc.deleted || o.no_shape || o.sequence == 0xff || o.flags & 0x400 == 0 {
                continue;
            }
            let Some(h) = world
                .collections
                .get(&o.collection)
                .and_then(|h| mandrake_tag::get_sequence(h, i32::from(o.sequence)))
            else {
                continue;
            };
            let Some(m) = mesh.markers.get(sc.marker) else {
                continue;
            };
            let (radius, bottom, top) = CollisionObject::scaled(h.world_bounds, o.scale);
            scenery.push((
                sc.cell_link,
                CollisionObject {
                    object: o.index,
                    unit: None,
                    monster_index: None,
                    kind: kind::SCENERY,
                    x: m.x,
                    y: m.y,
                    z: m.z,
                    radius,
                    bottom,
                    top,
                    flag_2000: o.flags & 0x2000 != 0,
                },
            ));
        }
        scenery.sort_by_key(|&(link, _)| std::cmp::Reverse(link));
        scenery.into_iter().map(|(_, c)| c).collect()
    }

    pub(crate) fn scenery_damage_table(
        &self,
        mesh: &MeshTag,
        tags: &dyn crate::engine_rng::TagSource,
    ) -> std::collections::BTreeMap<i32, crate::explosions::SceneryDamage> {
        let mut out = std::collections::BTreeMap::new();
        let world = &self.engine;
        for sc in &world.scenery {
            let palette = mesh.markers.get(sc.marker).and_then(|m| {
                let n = usize::try_from(m.palette_index).ok()?;
                mesh.palettes
                    .iter()
                    .filter(|p| p.marker_type == m.marker_type)
                    .nth(n)
            });
            let Some(scen) = palette.and_then(|p| tags.tag(*b"scen", p.tag_id)) else {
                continue;
            };
            let Some(tag) = scen.get(8..12).and_then(|w| <[u8; 4]>::try_from(w).ok()) else {
                continue;
            };
            let Some(obje) = tags.tag(*b"obje", FourCC::new(tag)) else {
                continue;
            };
            if let Some(d) = crate::explosions::SceneryDamage::from_tags(&scen, &obje) {
                out.insert(sc.object.index, d);
            }
        }
        out
    }

    pub fn attach_projectile_terrain(&mut self, terrain: FlightTerrain) {
        self.combat.flight.terrain = Some(terrain);
    }

    pub fn scenery_collision_objects(&self) -> Vec<CollisionObject> {
        self.combat.flight.scenery.clone()
    }

    pub fn unit_collision_object(
        &self,
        id: u32,
        object: i32,
        pos: [i32; 3],
    ) -> Option<CollisionObject> {
        let (radius, bottom, top) = self.unit_cylinder(id)?;
        Some(CollisionObject {
            object,
            unit: Some(id),
            monster_index: self
                .engine
                .monster_index_by_identifier(id as u16)
                .map(|i| i as i16),
            kind: kind::MONSTER,
            x: pos[0],
            y: pos[1],
            z: pos[2],
            radius,
            bottom,
            top,
            flag_2000: false,
        })
    }

    pub fn projectiles_in_flight(&self) -> Vec<ProjectileView> {
        let mut v: Vec<ProjectileView> = self
            .combat
            .flight
            .flights
            .iter()
            .map(|p| self.record_view(p))
            .collect();
        v.sort_by_key(|p| p.record);
        v
    }

    pub fn projectile_views(&self) -> Vec<ProjectileView> {
        let mut out = self.projectiles_in_flight();
        out.extend(
            self.combat
                .flight
                .dormant
                .iter()
                .map(|d| self.dormant_view(d)),
        );
        out
    }

    fn dormant_view(&self, d: &DormantObject) -> ProjectileView {
        let mut v = self.object_view(
            crate::views::ObjectKind::Dormant,
            &d.object,
            d.position,
            [0; 3],
            (d.facing, 0),
        );
        v.definition = d.definition;
        v
    }

    fn fade_copy_view(&self, r: &crate::engine_rng::FadeRecord) -> ProjectileView {
        let o = &r.object;
        let mut v = self.object_view(
            crate::views::ObjectKind::Copy,
            o,
            [r.position.0, r.position.1, o.z],
            [0; 3],
            (r.facing, 0),
        );
        v.record = r.index;
        v
    }

    pub fn drawn_projectile_views(&self) -> Vec<ProjectileView> {
        self.projectile_views()
            .into_iter()
            .map(|mut v| {
                if let Some(h) = self.engine.object_history.get(&v.object) {
                    v.world = h.position;
                    v.position = self.world_units_to_sim(h.position);
                    v.velocity = h.velocity;
                    v.facing = h.facing;
                    v.elevation = h.elevation;
                    v.scale = h.scale;
                    v.collection = h.collection;
                    v.sequence = h.sequence;
                    v.permutation = h.permutation;
                    v.shading_slot = h.shading_slot;
                    v.core = h.core;
                    v.frame = h.frame;
                    v.view = h.view;
                    let (heading, pitch) = velocity_angles(h.velocity, v.facing);
                    v.heading = heading;
                    v.pitch = pitch;
                }
                v
            })
            .collect()
    }

    pub fn fade_copy_views(&self) -> Vec<ProjectileView> {
        let w = &self.engine;
        let mut v: Vec<ProjectileView> = w
            .fade_records
            .iter()
            .filter(|r| r.host == crate::engine_rng::FadeRecord::NO_HOST)
            .map(|r| self.fade_copy_view(r))
            .collect();
        v.sort_by_key(|p| p.record);
        v
    }

    pub fn drawn_fade_copy_views(&self) -> Vec<ProjectileView> {
        let history = &self.engine.object_history;
        self.fade_copy_views()
            .into_iter()
            .map(|mut v| {
                if let Some(h) = history.get(&v.object) {
                    v.collection = h.collection;
                    v.sequence = h.sequence;
                    v.permutation = h.permutation;
                    v.shading_slot = h.shading_slot;
                    v.core = h.core;
                    v.frame = h.frame;
                    v.view = h.view;
                }
                v
            })
            .collect()
    }

    pub(crate) fn record_object_history(&mut self) {
        let mut h = std::mem::take(&mut self.engine.object_history);
        h.clear();
        let mut order = std::mem::take(&mut h.order);
        let flight = &self.combat.flight;
        order.clear();
        order.extend(
            flight
                .flights
                .iter()
                .enumerate()
                .map(|(k, p)| (p.index, k as u32)),
        );
        order.sort_unstable();
        for &(_, k) in &order {
            let p = &flight.flights[k as usize];
            if let Some(shape) = p.shape.as_ref()
                && !shape.no_shape
                && shape.index >= 0
            {
                let o = &p.object;
                h.put(
                    shape.index,
                    true,
                    ObjectHistory::of_object(
                        shape,
                        [o.x, o.y, o.z],
                        [o.vx, o.vy, o.vz],
                        p.facing,
                        p.elevation,
                    ),
                );
            }
        }
        for d in &flight.dormant {
            let o = &d.object;
            if !o.no_shape && o.index >= 0 {
                h.put(
                    o.index,
                    true,
                    ObjectHistory::of_object(o, d.position, [0; 3], d.facing, 0),
                );
            }
        }
        {
            let w = &self.engine;
            order.clear();
            order.extend(
                w.fade_records
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.host == crate::engine_rng::FadeRecord::NO_HOST)
                    .map(|(k, r)| (r.index, k as u32)),
            );
            order.sort_unstable();
            for &(_, k) in &order {
                let r = &w.fade_records[k as usize];
                let o = &r.object;
                if !o.no_shape && o.index >= 0 {
                    h.put(
                        o.index,
                        true,
                        ObjectHistory::of_object(
                            o,
                            [r.position.0, r.position.1, o.z],
                            [0; 3],
                            r.facing,
                            0,
                        ),
                    );
                }
            }
        }
        h.order = order;
        let mut first = std::mem::take(&mut h.first_monster);
        {
            let w = &self.engine;
            first.clear();
            for (i, m) in w.monsters.iter().enumerate() {
                if let Some(key) = m.unit_key() {
                    first.entry(key).or_insert(i);
                }
            }
            for m in &w.monsters {
                let Some(id) = m.unit_key() else {
                    continue;
                };
                if m.object.no_shape {
                    continue;
                }
                let Some(u) = self.units.get(&id) else {
                    continue;
                };
                let (x, y, velocity, facing) = match u.engine.as_ref() {
                    Some(mv) => (mv.x, mv.y, mv.velocity, mv.facing),
                    None => {
                        let (cx, cy) = self.world_to_command_point(u.position);
                        (cx, cy, [0; 3], 0)
                    }
                };
                let fo = &w.monsters[first[&id]].object;
                h.put(
                    fo.index,
                    false,
                    ObjectHistory {
                        position: [x, y, fo.z],
                        velocity,
                        facing,
                        elevation: 0,
                        scale: m.object.scale,
                        collection: fo.collection,
                        sequence: fo.sequence,
                        permutation: fo.permutation,
                        shading_slot: fo.shading_slot,
                        core: fo.core,
                        frame: fo.frame,
                        view: fo.view,
                    },
                );
            }
        }
        h.first_monster = first;
        {
            let w = &mut self.engine;
            w.object_history = h;
        }
    }

    fn object_view(
        &self,
        kind: crate::views::ObjectKind,
        o: &crate::engine_rng::EngineObject,
        world: [i32; 3],
        velocity: [i16; 3],
        (facing, elevation): (u16, u16),
    ) -> ProjectileView {
        let (heading, pitch) = velocity_angles(velocity, facing);
        ProjectileView {
            kind,
            id: 0,
            record: -1,
            object: o.index,
            definition: FourCC::new([0; 4]),
            owner: 0,
            target: None,
            world,
            position: self.world_units_to_sim(world),
            velocity,
            facing,
            elevation,
            heading,
            pitch,
            launched_tick: 0,
            collection: o.collection,
            sequence: o.sequence,
            frame: o.frame,
            view: o.view,
            scale: o.scale,
            flags: o.flags,
            hidden: o.no_shape,
            mirror_x: o.flags & 0x2_0000 != 0,
            mirror_y: o.flags & 0x4_0000 != 0,
            permutation: o.permutation,
            shading_slot: o.shading_slot,
            core: o.core,
            transfer: (o.sub_kind, o.sub_count, o.sub_limit),
        }
    }

    fn record_view(&self, p: &FlightProjectile) -> ProjectileView {
        let o = &p.object;
        let empty;
        let shape = match p.shape.as_ref() {
            Some(s) => s,
            None => {
                empty = crate::engine_rng::EngineObject::new(-1, FourCC::new([0xff; 4]));
                &empty
            }
        };
        let mut v = self.object_view(
            crate::views::ObjectKind::Projectile,
            shape,
            [o.x, o.y, o.z],
            [o.vx, o.vy, o.vz],
            (p.facing, p.elevation),
        );
        v.id = p.id;
        v.record = p.index;
        v.definition = p.definition;
        v.owner = p.owner;
        v.target = if p.target_monster != -1 {
            self.engine
                .monsters
                .get(p.target_monster as usize)
                .and_then(|m| m.unit_key())
                .or(p.target)
        } else {
            p.target
        };
        v.launched_tick = p.launched_tick;
        v
    }

    pub fn world_units_to_sim(&self, p: [i32; 3]) -> Vec3Fixed {
        let mut v = self.command_point_to_world(p[0], p[1]);
        v.y = Fixed16::from_raw(p[2].wrapping_mul(65536 / mandrake_rec::WORLD_UNITS_PER_CELL));
        v
    }

    pub fn object_location(&self, index: i32, identifier: i16) -> Option<[i32; 3]> {
        let same =
            |o: &crate::engine_rng::EngineObject| o.index == index && o.identifier == identifier;
        let flight = &self.combat.flight;
        if let Some(p) = flight
            .flights
            .iter()
            .find(|p| p.shape.as_ref().is_some_and(same))
        {
            return Some([p.object.x, p.object.y, p.object.z]);
        }
        if let Some(d) = flight.dormant.iter().find(|d| same(&d.object)) {
            return Some(d.position);
        }
        let w = &self.engine;
        let at = w.monsters.iter().position(|m| same(&m.object))?;
        let m = &w.monsters[at];
        let (x, y) = match w.movers.get(at).and_then(Option::as_ref) {
            Some(v) => (v.x, v.y),
            None => self.unit_world_xy(m.unit_key()?)?,
        };
        Some([x, y, m.object.z])
    }

    pub fn object_flags(&self, index: i32, identifier: i16) -> Option<u32> {
        let same =
            |o: &crate::engine_rng::EngineObject| o.index == index && o.identifier == identifier;
        let with_shape =
            |o: &crate::engine_rng::EngineObject| o.flags | if o.no_shape { 0x200 } else { 0 };
        let flight = &self.combat.flight;
        if let Some(o) = flight
            .flights
            .iter()
            .filter_map(|p| p.shape.as_ref())
            .find(|o| same(o))
        {
            return Some(with_shape(o));
        }
        if let Some(d) = flight.dormant.iter().find(|d| same(&d.object)) {
            return Some(with_shape(&d.object));
        }
        let w = &self.engine;
        w.monsters
            .iter()
            .find(|m| same(&m.object))
            .map(|m| with_shape(&m.object))
    }

    pub fn mesh_height_at(&self, x: i32, y: i32) -> i32 {
        self.ground(x, y)
    }

    pub(crate) fn unit_world_xy(&self, id: u32) -> Option<(i32, i32)> {
        let u = self.units.get(&id)?;
        Some(match u.engine.as_ref() {
            Some(m) => (m.x, m.y),
            None => self.world_to_command_point(u.position),
        })
    }

    pub(crate) fn ground(&self, x: i32, y: i32) -> i32 {
        self.combat
            .flight
            .terrain
            .as_ref()
            .or(self.combat.flight.ground.as_ref())
            .map_or(0, |t| t.height(x, y))
    }

    pub(crate) fn unit_cylinder(&self, id: u32) -> Option<(i16, i16, i16)> {
        if let Some(i) = u16::try_from(id)
            .ok()
            .and_then(|ident| self.engine.monster_index_by_identifier(ident))
            && let Some(m) = self.engine.monsters.get(i)
            && let Some(headers) = self.engine.collections.get(&m.object.collection)
            && let Some(bounds) = m.object.bounds(headers)
        {
            return Some(bounds);
        }
        let u = self.units.get(&id)?;
        let bounds: SequenceWorldBounds =
            *self.combat.definitions.monster_bounds.get(&u.archetype)?;
        let scale = u.engine_object.map_or(0x100, |o| i32::from(o.scale));
        Some(CollisionObject::scaled(bounds, scale))
    }

    pub fn collision_objects(&self) -> Vec<CollisionObject> {
        let mut list = CollisionList::default();
        self.refresh_collision_objects(&mut list);
        list.sorted
    }

    pub(crate) fn refresh_collision_objects(&self, list: &mut CollisionList) {
        self.refresh_collision_objects_with(list, true);
    }

    fn refresh_collision_objects_with(&self, list: &mut CollisionList, scan_solid_flights: bool) {
        let mut ids = std::mem::take(&mut list.ids);
        list.tables.living_units(
            self.units
                .iter()
                .filter(|(_, u)| u.is_alive())
                .map(|(id, u)| {
                    let xy = match u.engine.as_ref() {
                        Some(m) => (m.x, m.y),
                        None => self.world_to_command_point(u.position),
                    };
                    (*id, xy)
                }),
            &mut ids,
        );
        {
            let w = &self.engine;
            list.tables.begin();
            list.tables
                .scenery_links(w.scenery_index.arc(&w.scenery), &w.scenery);
            list.tables.index_monsters(&w.monsters);
            for r in w.solid_copies() {
                list.tables.set_link(r.object.index, r.cell_link);
            }
        }
        let tables = &list.tables;
        let mut out = std::mem::take(&mut list.spare);
        out.clear();
        out.extend_from_slice(&self.combat.flight.scenery);
        let mut last_collection: Option<(FourCC, Option<&Vec<SequenceHeader>>)> = None;
        out.extend(ids.iter().filter_map(|&(id, (x, y))| {
            let slot = tables.monster_slot(id);
            let engine = slot.map(|i| (&self.engine, &self.engine.monsters[i]));
            if engine.is_some_and(|(_, m)| m.object.no_shape || m.object.flags & 0x400 == 0) {
                return None;
            }
            let engine_cylinder = engine.and_then(|(w, m)| {
                let c = m.object.collection;
                let headers = match last_collection {
                    Some((k, h)) if k == c => h,
                    _ => {
                        let h = w.collections.get(&c);
                        last_collection = Some((c, h));
                        h
                    }
                }?;
                m.object.bounds(headers).map(|c| (c, m.object.z))
            });
            let ((radius, bottom, top), z) = match engine_cylinder {
                Some(c) => c,
                None => (self.unit_cylinder(id)?, self.ground(x, y)),
            };
            let object = engine.map_or(id as i32, |(_, m)| m.object.index);
            let flag_2000 = engine.is_some_and(|(_, m)| m.object.flags & 0x2000 != 0);
            Some(CollisionObject {
                object,
                unit: Some(id),
                monster_index: slot.map(|i| i as i16),
                kind: kind::MONSTER,
                x,
                y,
                z,
                radius,
                bottom,
                top,
                flag_2000,
            })
        }));
        list.ids = ids;
        let mut keys = std::mem::take(&mut list.spare_keys);
        keys.clear();
        {
            let w = &self.engine;
            out.extend(w.solid_copies().filter_map(|r| {
                let o = &r.object;
                let (radius, bottom, top) = o.bounds(w.collections.get(&o.collection)?)?;
                Some(CollisionObject {
                    object: o.index,
                    unit: None,
                    monster_index: None,
                    kind: o.kind,
                    x: r.position.0,
                    y: r.position.1,
                    z: o.z,
                    radius,
                    bottom,
                    top,
                    flag_2000: o.flags & 0x2000 != 0,
                })
            }));
            let solid =
                |o: &crate::engine_rng::EngineObject| !o.no_shape && o.flags & 0x600 == 0x400;
            if scan_solid_flights {
                for p in self.combat.flight.flights.iter() {
                    let Some(o) = p.shape.as_ref().filter(|o| solid(o)) else {
                        continue;
                    };
                    let Some((radius, bottom, top)) =
                        w.collections.get(&o.collection).and_then(|h| o.bounds(h))
                    else {
                        continue;
                    };
                    list.tables.set_link(o.index, p.cell_link);
                    out.push(CollisionObject {
                        object: o.index,
                        unit: None,
                        monster_index: None,
                        kind: kind::PROJECTILE,
                        x: p.object.x,
                        y: p.object.y,
                        z: p.object.z,
                        radius,
                        bottom,
                        top,
                        flag_2000: o.flags & 0x2000 != 0,
                    });
                }
                for d in self
                    .combat
                    .flight
                    .dormant
                    .iter()
                    .filter(|d| solid(&d.object))
                {
                    let o = &d.object;
                    let Some((radius, bottom, top)) =
                        w.collections.get(&o.collection).and_then(|h| o.bounds(h))
                    else {
                        continue;
                    };
                    list.tables.set_link(o.index, d.cell_link);
                    out.push(CollisionObject {
                        object: o.index,
                        unit: None,
                        monster_index: None,
                        kind: o.kind,
                        x: d.position[0],
                        y: d.position[1],
                        z: d.position[2],
                        radius,
                        bottom,
                        top,
                        flag_2000: o.flags & 0x2000 != 0,
                    });
                }
            }
            for pr in w.projectiles.iter().filter(|pr| solid(&pr.object)) {
                let o = &pr.object;
                let Some((radius, bottom, top)) =
                    w.collections.get(&o.collection).and_then(|h| o.bounds(h))
                else {
                    continue;
                };
                list.tables.set_link(o.index, pr.cell_link);
                out.push(CollisionObject {
                    object: o.index,
                    unit: None,
                    monster_index: None,
                    kind: o.kind,
                    x: pr.position.0,
                    y: pr.position.1,
                    z: o.z,
                    radius,
                    bottom,
                    top,
                    flag_2000: o.flags & 0x2000 != 0,
                });
            }
            let tables = &list.tables;
            keys.extend(out.iter().map(|o| tables.link(o.object)));
        }
        if list.valid && out == list.unsorted && keys == list.keys {
            list.spare = out;
            list.spare_keys = keys;
            return;
        }
        let sc_len = self.combat.flight.scenery.len();
        if !list.scenery_sorted_valid
            || list.scenery_sorted.len() != sc_len
            || out[..sc_len] != list.cached_scenery[..]
            || keys[..sc_len] != list.cached_scenery_keys[..]
        {
            list.cached_scenery.clear();
            list.cached_scenery.extend_from_slice(&out[..sc_len]);
            list.cached_scenery_keys.clear();
            list.cached_scenery_keys.extend_from_slice(&keys[..sc_len]);
            list.scenery_sorted.clear();
            list.scenery_sorted.extend(
                keys[..sc_len]
                    .iter()
                    .enumerate()
                    .map(|(i, &k)| (std::cmp::Reverse(k), i as u32)),
            );
            list.scenery_sorted.sort_unstable();
            list.scenery_sorted_valid = true;
        }
        list.dyn_keyed.clear();
        list.dyn_keyed.extend(
            keys[sc_len..]
                .iter()
                .enumerate()
                .map(|(j, &k)| (std::cmp::Reverse(k), (sc_len + j) as u32)),
        );
        list.dyn_keyed.sort_unstable();

        list.sorted.clear();
        list.sorted.reserve(out.len());
        let a = &list.scenery_sorted;
        let b = &list.dyn_keyed;
        let (mut ia, mut ib) = (0usize, 0usize);
        while ia < a.len() && ib < b.len() {
            if a[ia] <= b[ib] {
                list.sorted.push(out[a[ia].1 as usize]);
                ia += 1;
            } else {
                list.sorted.push(out[b[ib].1 as usize]);
                ib += 1;
            }
        }
        for &(_, i) in &a[ia..] {
            list.sorted.push(out[i as usize]);
        }
        for &(_, i) in &b[ib..] {
            list.sorted.push(out[i as usize]);
        }

        list.cells.reset();
        list.spare = std::mem::replace(&mut list.unsorted, out);
        list.spare_keys = std::mem::replace(&mut list.keys, keys);
        list.valid = true;
    }

    fn rebound_event(&self, p: &FlightProjectile, sound: Option<FourCC>, tick: u32) -> CombatEvent {
        CombatEvent::ProjectileRebounded {
            tick,
            projectile_id: p.id,
            definition: p.definition,
            sound,
            position: self.world_units_to_sim([p.object.x, p.object.y, p.object.z]),
            world: [p.object.x, p.object.y, p.object.z],
            request_flags: u16::from(p.shape.as_ref().is_none_or(|o| o.flags & 0x80 == 0)),
            object: p.shape.as_ref().map_or(-1, |o| o.index),
            identifier: p.shape.as_ref().map_or(0, |o| o.identifier),
            velocity: [p.object.vx, p.object.vy, p.object.vz],
        }
    }

    pub fn update_projectile_flight(&mut self, tick: u32) {
        let mut terrain = match self.combat.flight.terrain.take() {
            Some(t) => (t, true),
            None => match self.combat.flight.ground.take() {
                Some(g) => (g, false),
                None => return,
            },
        };
        self.take_cells_change(Some(&mut terrain.0));
        let idle = self.combat.flight.flights.is_empty() && (self.engine.fade_records.is_empty());
        let mut list = std::mem::take(&mut self.collision_cache);
        list.pending = !idle;
        let no_headers: std::sync::Arc<[SequenceHeader]> = std::sync::Arc::from([]);
        let mut last = -1;
        let mut at_of = std::mem::take(&mut list.at_of);
        at_of.clear();
        let mut shift = 0usize;
        let solid = |o: &crate::engine_rng::EngineObject| !o.no_shape && o.flags & 0x600 == 0x400;
        let mut any_solid = {
            let f = &self.combat.flight;
            (f.flights.iter()).any(|p| p.shape.as_ref().is_some_and(solid))
                || f.dormant.iter().any(|d| solid(&d.object))
        };
        loop {
            let flights = &self.combat.flight.flights;
            let adjacent = usize::try_from(last + 1)
                .ok()
                .and_then(|i| at_of.get(i))
                .and_then(|&k| {
                    let k = k as usize;
                    (k.saturating_sub(shift)..=k)
                        .rev()
                        .find(|&k| flights.get(k).is_some_and(|p| p.index == last + 1))
                })
                .map(|k| (k, last + 1));
            let next = adjacent.or_else(|| {
                at_of.clear();
                shift = 0;
                let mut next: Option<(usize, i32)> = None;
                for (k, p) in flights.iter().enumerate() {
                    if let Ok(i) = usize::try_from(p.index) {
                        if i >= at_of.len() {
                            at_of.resize(i + 1, u32::MAX);
                        }
                        debug_assert_eq!(at_of[i], u32::MAX, "two records with index {i}");
                        at_of[i] = k as u32;
                    }
                    if p.index > last && next.is_none_or(|(_, n)| p.index < n) {
                        next = Some((k, p.index));
                    }
                }
                next
            });
            let fade = adjacent
                .is_none()
                .then(|| {
                    self.engine
                        .fade_records
                        .iter()
                        .map(|r| r.index)
                        .filter(|&r| r > last)
                        .min()
                })
                .flatten()
                .filter(|&r| next.is_none_or(|(_, n)| r < n));
            if let Some(r) = fade {
                last = r;
                if self.engine_stop.is_none() {
                    let solid_copies = self.engine.solid_copies().count();
                    let next_id_before = self.combat.next_projectile_id;
                    if std::mem::take(&mut list.pending) {
                        self.refresh_collision_objects_with(&mut list, any_solid);
                    }
                    match self.update_fade_turn(r, tick) {
                        Ok(changed) => {
                            if !any_solid
                                && self.combat.next_projectile_id != next_id_before
                                && self.combat.flight.flights.iter().any(|q| {
                                    q.id > next_id_before && q.shape.as_ref().is_some_and(solid)
                                })
                            {
                                any_solid = true;
                            }
                            let solid_now = Some(self.engine.solid_copies().count());
                            if changed || solid_now != Some(solid_copies) {
                                list.pending = true;
                                if any_solid {
                                    self.sync_solid_objects();
                                }
                            }
                        }
                        Err(e) => {
                            self.engine_stop.get_or_insert(e);
                        }
                    }
                }
                continue;
            }
            let Some((at, _)) = next else {
                break;
            };
            let p_ref = &self.combat.flight.flights[at];
            last = p_ref.index;
            let was_solid = p_ref.shape.as_ref().is_some_and(solid);
            any_solid |= was_solid;
            if any_solid {
                list.pending = true;
            }
            if p_ref.engine && self.engine_stop.is_some() {
                continue;
            }
            let def_tag = p_ref.definition;
            let has_def =
                flight_definition(&self.engine, &self.combat.definitions, def_tag).is_some();
            if !has_def {
                let p = self.combat.flight.flights.remove(at);
                if let Some(s) = p.shape.as_ref() {
                    self.engine.free_objects.insert(s.index);
                }
                shift += 1;
                continue;
            }
            let can_fast_path = !was_solid && {
                let def =
                    flight_definition(&self.engine, &self.combat.definitions, def_tag).unwrap();
                let reads = p_ref.update_reads_objects(def);
                if reads && std::mem::take(&mut list.pending) {
                    self.refresh_collision_objects_with(&mut list, any_solid);
                }
                let p_ref = &self.combat.flight.flights[at];
                let def =
                    flight_definition(&self.engine, &self.combat.definitions, def_tag).unwrap();
                if p_ref.countdown != 0 {
                    true
                } else {
                    let at_rest =
                        p_ref.object.shape_flags & crate::projectiles::OBJECT_AT_REST != 0;
                    let may_trail = def.trail
                        && p_ref.object.shape_flags & 0x80 == 0
                        && def.proj.as_ref().is_some_and(|pr| {
                            p_ref.trail_count < pr.word(0x1a) && p_ref.trail_counter > pr.word(0x18)
                        });
                    let may_homing = tick & 7 == 7
                        && !at_rest
                        && def.flags & 2 != 0
                        && (p_ref.target_monster != -1 || p_ref.target.is_some());
                    let may_media = !at_rest
                        && (p_ref.object.shape_flags & 0x40 != 0
                            || terrain.0.move_may_touch_media(
                                p_ref.object.x,
                                p_ref.object.y,
                                p_ref.object.vx,
                                p_ref.object.vy,
                            ));
                    let may_stain_pending = def.stain_sequence != -1 && list.pending;
                    p_ref.lightning.is_none()
                        && !may_trail
                        && !may_homing
                        && !may_media
                        && !may_stain_pending
                }
            };
            if can_fast_path {
                let p_ref = &self.combat.flight.flights[at];
                let cell = (p_ref.object.x >> 9, p_ref.object.y >> 9);
                let before = [p_ref.object.x, p_ref.object.y, p_ref.object.z];
                let velocity_before = [p_ref.object.vx, p_ref.object.vy, p_ref.object.vz];
                let def =
                    flight_definition(&self.engine, &self.combat.definitions, def_tag).unwrap();
                let headers: &[SequenceHeader] = p_ref
                    .shape
                    .as_ref()
                    .and_then(|s| self.engine.collections.get(&s.collection))
                    .map_or(&[], Vec::as_slice);
                let objects = if !list.pending {
                    crate::projectiles::CollisionObjects::with_cells(&list.sorted, &list.cells)
                } else {
                    crate::projectiles::CollisionObjects::NONE
                };
                let step = {
                    let p = &mut self.combat.flight.flights[at];
                    let mut fast = FastSimUpdate {
                        rng: &mut self.rng,
                        engine_sites: &mut self.engine_sites,
                        stains: &mut self.combat.flight.stains,
                        events: &mut self.combat.events,
                        game_options_high: self.game_options_high,
                        tick,
                    };
                    p.update(def, headers, &terrain.0, objects, tick, &mut fast)
                };
                let became_solid = !was_solid
                    && self.combat.flight.flights[at]
                        .shape
                        .as_ref()
                        .is_some_and(solid);
                any_solid |= became_solid;
                if let Some(o) = self.combat.flight.flights[at].shape.as_mut()
                    && let Some(sounds) = o.anim_sounds.take()
                {
                    self.combat
                        .sequence_sounds
                        .push(crate::combat::SequenceSound {
                            tick,
                            object: o.index,
                            identifier: o.identifier,
                            collection: o.collection,
                            sounds,
                            world: before,
                            request_flags: u16::from(o.flags & 0x80 == 0),
                            velocity: velocity_before,
                        });
                }
                let need_relink = {
                    let p = &mut self.combat.flight.flights[at];
                    cell != (p.object.x >> 9, p.object.y >> 9) || std::mem::take(&mut p.relinked)
                };
                if need_relink {
                    let link = self.engine.next_cell_link();
                    self.combat.flight.flights[at].cell_link = link;
                }
                match step {
                    Ok(FlightStep::Flying) => {
                        if became_solid {
                            list.pending = true;
                        }
                        if any_solid {
                            self.sync_solid_objects();
                        }
                        continue;
                    }
                    Ok(FlightStep::Rebounded { sound }) => {
                        self.engine
                            .note_projectile('B', &self.combat.flight.flights[at]);
                        let ev = self.rebound_event(&self.combat.flight.flights[at], sound, tick);
                        self.combat.events.push(ev);
                        if became_solid {
                            list.pending = true;
                        }
                        if any_solid {
                            self.sync_solid_objects();
                        }
                        continue;
                    }
                    other => {
                        let records_before = self.combat.flight.flights.len();
                        let dormant_before = self.combat.flight.dormant.len();
                        let next_id_before = self.combat.next_projectile_id;
                        let mut p = self.combat.flight.flights.remove(at);
                        let refresh = matches!(
                            other,
                            Ok(FlightStep::Detonated { .. } | FlightStep::Replaced { .. })
                        );
                        match other {
                            Ok(FlightStep::Dormant { sound }) => {
                                self.engine.note_projectile('D', &p);
                                if sound.is_some() {
                                    self.combat.events.push(self.rebound_event(&p, sound, tick));
                                }
                                let flags = Some(&self.engine.flag_data);
                                if let Some(d) = sleep_projectile(&mut p, flags) {
                                    self.combat.flight.dormant.push(d);
                                }
                            }
                            Ok(FlightStep::Replaced { sound }) => {
                                if sound.is_some() {
                                    self.combat.events.push(self.rebound_event(&p, sound, tick));
                                }
                                if let Err(e) = self.replace_record(&p, tick) {
                                    if p.engine {
                                        self.engine_stop.get_or_insert(e);
                                    } else {
                                        self.combat.flight.reports.push((tick, e));
                                    }
                                }
                            }
                            Ok(FlightStep::Detonated { keep, hit }) => {
                                let (hit_any, hit_unit, hit_other) =
                                    self.resolve_detonation_hit(&list, hit);
                                match self.detonate_record_hit(
                                    &mut p, keep, hit_any, hit_unit, hit_other, tick,
                                ) {
                                    Ok(true) => self.combat.flight.flights.insert(at, p),
                                    Ok(false) => {}
                                    Err(e) => {
                                        if p.engine {
                                            self.engine_stop.get_or_insert(e);
                                        } else {
                                            self.combat.flight.reports.push((tick, e));
                                        }
                                        self.combat.flight.flights.insert(at, p);
                                    }
                                }
                            }
                            Err(e) if p.engine => {
                                self.engine_stop.get_or_insert(e);
                                self.combat.flight.flights.insert(at, p);
                            }
                            Err(e) => {
                                if let Some(s) = p.shape.as_ref() {
                                    self.engine.free_objects.insert(s.index);
                                }
                                self.combat.flight.reports.push((tick, e));
                            }
                            Ok(FlightStep::Flying | FlightStep::Rebounded { .. }) => unreachable!(),
                        }
                        let spawned_solid = !any_solid
                            && ((self.combat.next_projectile_id != next_id_before
                                && self.combat.flight.flights.iter().any(|q| {
                                    q.id > next_id_before && q.shape.as_ref().is_some_and(solid)
                                }))
                                || self
                                    .combat
                                    .flight
                                    .dormant
                                    .get(dormant_before..)
                                    .is_some_and(|slice| slice.iter().any(|d| solid(&d.object))));
                        any_solid |= spawned_solid;
                        if refresh || became_solid || spawned_solid {
                            list.pending = true;
                        }
                        if any_solid {
                            self.sync_solid_objects();
                        }
                        self.take_cells_change(Some(&mut terrain.0));
                        shift += records_before.saturating_sub(self.combat.flight.flights.len());
                        continue;
                    }
                }
            }
            let records_before = self.combat.flight.flights.len();
            let dormant_before = self.combat.flight.dormant.len();
            let next_id_before = self.combat.next_projectile_id;
            let mut p = self.combat.flight.flights.remove(at);
            let def = flight_definition(&self.engine, &self.combat.definitions, p.definition)
                .cloned()
                .unwrap();
            let headers = p
                .shape
                .as_ref()
                .and_then(|s| {
                    let c = s.collection;
                    if let Some(h) = self.sequence_headers_cache.get(&c) {
                        return Some(std::sync::Arc::clone(h));
                    }
                    let h: std::sync::Arc<[SequenceHeader]> =
                        std::sync::Arc::from(self.engine.collections.get(&c)?.as_slice());
                    self.sequence_headers_cache
                        .insert(c, std::sync::Arc::clone(&h));
                    Some(h)
                })
                .unwrap_or_else(|| std::sync::Arc::clone(&no_headers));
            let cell = (p.object.x >> 9, p.object.y >> 9);
            let before = [p.object.x, p.object.y, p.object.z];
            let velocity_before = [p.object.vx, p.object.vy, p.object.vz];
            let reads = p.update_reads_objects(&def);
            if reads && std::mem::take(&mut list.pending) {
                self.refresh_collision_objects_with(&mut list, any_solid);
            }
            let (objects, pending) = if reads || !list.pending {
                (
                    crate::projectiles::CollisionObjects::with_cells(&list.sorted, &list.cells),
                    None,
                )
            } else {
                (crate::projectiles::CollisionObjects::NONE, Some(&mut list))
            };
            let died_start = {
                let w = &mut self.engine;
                w.updating_record_depth += 1;
                w.died_monsters_during_reserved.len()
            };
            let step = p.update(
                &def,
                &headers,
                &terrain.0,
                objects,
                tick,
                &mut SimUpdate {
                    sim: self,
                    tick,
                    pending,
                    any_solid,
                },
            );
            {
                let w = &mut self.engine;
                w.sync_detached_projectile(&mut p, died_start);
                w.updating_record_depth -= 1;
                if w.reserved_records.is_empty() && w.updating_record_depth == 0 {
                    w.died_monsters_during_reserved.clear();
                }
            }
            let refresh = matches!(
                step,
                Ok(FlightStep::Detonated { .. } | FlightStep::Replaced { .. })
            );
            let became_solid = !was_solid && p.shape.as_ref().is_some_and(solid);
            any_solid |= became_solid;
            if let Some(o) = p.shape.as_mut()
                && let Some(sounds) = o.anim_sounds.take()
            {
                self.combat
                    .sequence_sounds
                    .push(crate::combat::SequenceSound {
                        tick,
                        object: o.index,
                        identifier: o.identifier,
                        collection: o.collection,
                        sounds,
                        world: before,
                        request_flags: u16::from(o.flags & 0x80 == 0),
                        velocity: velocity_before,
                    });
            }
            if cell != (p.object.x >> 9, p.object.y >> 9) || std::mem::take(&mut p.relinked) {
                p.cell_link = self.engine.next_cell_link();
            }
            match step {
                Ok(FlightStep::Flying) => self.combat.flight.flights.insert(at, p),
                Ok(FlightStep::Rebounded { sound }) => {
                    self.engine.note_projectile('B', &p);
                    self.combat.events.push(self.rebound_event(&p, sound, tick));
                    self.combat.flight.flights.insert(at, p);
                }
                Ok(FlightStep::Dormant { sound }) => {
                    self.engine.note_projectile('D', &p);
                    if sound.is_some() {
                        self.combat.events.push(self.rebound_event(&p, sound, tick));
                    }
                    let flags = Some(&self.engine.flag_data);
                    if let Some(d) = sleep_projectile(&mut p, flags) {
                        self.combat.flight.dormant.push(d);
                    }
                }
                Ok(FlightStep::Replaced { sound }) => {
                    if sound.is_some() {
                        self.combat.events.push(self.rebound_event(&p, sound, tick));
                    }
                    if let Err(e) = self.replace_record(&p, tick) {
                        if p.engine {
                            self.engine_stop.get_or_insert(e);
                        } else {
                            self.combat.flight.reports.push((tick, e));
                        }
                    }
                }
                Ok(FlightStep::Detonated { keep, hit }) => {
                    let (hit_any, hit_unit, hit_other) = self.resolve_detonation_hit(&list, hit);
                    match self.detonate_record_hit(&mut p, keep, hit_any, hit_unit, hit_other, tick)
                    {
                        Ok(true) => self.combat.flight.flights.insert(at, p),
                        Ok(false) => {}
                        Err(e) => {
                            if p.engine {
                                self.engine_stop.get_or_insert(e);
                            } else {
                                self.combat.flight.reports.push((tick, e));
                            }
                            self.combat.flight.flights.insert(at, p);
                        }
                    }
                }
                Err(e) if p.engine => {
                    self.engine_stop.get_or_insert(e);
                    self.combat.flight.flights.insert(at, p);
                }
                Err(e) => {
                    if let Some(s) = p.shape.as_ref() {
                        self.engine.free_objects.insert(s.index);
                    }
                    self.combat.flight.reports.push((tick, e));
                }
            }
            let spawned_solid =
                !any_solid
                    && ((self.combat.next_projectile_id != next_id_before
                        && self.combat.flight.flights.iter().any(|q| {
                            q.id > next_id_before && q.shape.as_ref().is_some_and(solid)
                        }))
                        || self
                            .combat
                            .flight
                            .dormant
                            .get(dormant_before..)
                            .is_some_and(|slice| slice.iter().any(|d| solid(&d.object))));
            any_solid |= spawned_solid;
            if refresh || became_solid || spawned_solid {
                list.pending = true;
            }
            if any_solid {
                self.sync_solid_objects();
            }
            self.take_cells_change(Some(&mut terrain.0));
            shift += records_before.saturating_sub(self.combat.flight.flights.len());
        }
        list.at_of = at_of;
        self.collision_cache = list;
        if terrain.1 {
            self.combat.flight.terrain = Some(terrain.0);
        } else {
            self.combat.flight.ground = Some(terrain.0);
        }
    }

    fn resolve_detonation_hit(
        &self,
        list: &CollisionList,
        hit: Option<crate::projectiles::DetonationHit>,
    ) -> (bool, Option<u32>, Option<(u8, i32)>) {
        match hit {
            None => (false, None, None),
            Some(crate::projectiles::DetonationHit::Collision(i)) => {
                let o = &list.sorted[i];
                let other = o.unit.is_none().then_some((o.kind, o.object));
                (true, o.unit, other)
            }
            Some(crate::projectiles::DetonationHit::Object(index)) => {
                let idx = i32::from(index);
                if let Some(m) = self
                    .engine
                    .monster_index_by_object(idx)
                    .filter(|&i| self.engine.monsters[i].identifier != 0)
                    .or_else(|| {
                        self.engine
                            .monsters
                            .iter()
                            .position(|m| m.identifier != 0 && m.object.index == idx)
                    })
                    .map(|i| &self.engine.monsters[i])
                {
                    (true, m.unit_key(), None)
                } else if let Some(s) = self
                    .engine
                    .scenery
                    .iter()
                    .find(|s| !s.deleted && s.object.index == idx)
                {
                    (true, None, Some((s.object.kind, idx)))
                } else if let Some(o) = self
                    .combat
                    .flight
                    .flights
                    .iter()
                    .find_map(|q| q.shape.as_ref().filter(|o| o.index == idx))
                    .or_else(|| {
                        self.combat
                            .flight
                            .dormant
                            .iter()
                            .find_map(|d| (d.object.index == idx).then_some(&d.object))
                    })
                    .or_else(|| {
                        self.engine
                            .projectiles
                            .iter()
                            .find_map(|pr| (pr.object.index == idx).then_some(&pr.object))
                    })
                {
                    (true, None, Some((o.kind, idx)))
                } else {
                    (false, None, None)
                }
            }
        }
    }

    pub(crate) fn detonate_record(
        &mut self,
        p: &mut crate::projectiles::FlightProjectile,
        keep: bool,
        hit: bool,
        hit_unit: Option<u32>,
        tick: u32,
    ) -> Result<bool, Unmodelled> {
        self.detonate_record_hit(p, keep, hit, hit_unit, None, tick)
    }

    pub(crate) fn detonate_record_at(
        &mut self,
        p: &mut crate::projectiles::FlightProjectile,
        point: [i32; 3],
        scale: i32,
        tick: u32,
    ) -> Result<bool, Unmodelled> {
        self.combat.flight.detonate_at = Some((point, scale));
        let r = self.detonate_record_hit(p, false, false, None, None, tick);
        self.combat.flight.detonate_at = None;
        r
    }

    fn release_owner_monster(&mut self, p: &crate::projectiles::FlightProjectile) {
        self.engine.release_owner_monster(p.owner_monster);
    }

    pub(crate) fn update_fade_turn(&mut self, r: i32, tick: u32) -> Result<bool, Unmodelled> {
        let w = &mut self.engine;
        let Some(at) = w.fade_records.iter().position(|f| f.index == r) else {
            return Ok(false);
        };
        let gameplay = w.formation_globals.gameplay_version;
        let mut changed = false;
        if w.fade_records[at].countdown != 0 {
            let f = &mut w.fade_records[at];
            f.countdown -= 1;
            if f.countdown != 0 {
                return Ok(false);
            }
            if gameplay <= game_options::GAMEPLAY_1_7_1 {
                return Err(Unmodelled::new(
                    draw_site::FADE_COUNTDOWN_OLD_GAMEPLAY,
                    format!("the end of a fade record's countdown at gameplay {gameplay:#x}"),
                ));
            }
            if let Some(group) = f.group {
                let o = &f.object;
                let headers = w.collections.get(&o.collection).map_or(&[][..], |v| v);
                let (radius, bottom, top) = o.bounds(headers).unwrap_or((0, 0, 0));
                let source = crate::projectile_groups::ObjectSnapshot {
                    index: o.index,
                    position: [f.position.0, f.position.1, o.z],
                    velocity: o.velocity,
                    facing: f.facing,
                    elevation: 0,
                    radius,
                    bottom,
                    top,
                    kind: o.kind,
                    owner: o.owner,
                    collection: o.collection,
                    sequence: o.sequence,
                    frame: o.frame,
                    view: o.view,
                    shading: o.permutation,
                    shading_slot: o.shading_slot,
                    core: o.core,
                };
                let desc = crate::projectile_groups::GroupDescriptor {
                    flags: 0,
                    group,
                    shading_object: o.index,
                    object: o.index,
                    owner: f.monster.map_or(-1, |m| m as i16),
                    point: [f.position.0, f.position.1, 0],
                    magnitude: 0,
                    velocity: [0; 3],
                };
                let mut spawn = crate::projectile_groups::SimSpawn {
                    sim: self,
                    tick,
                    source: Some(source),
                    reserved: None,
                    source_record: None,
                    engine: true,
                    updating_object: None,
                };
                crate::projectile_groups::new_projectile_group(&mut spawn, &desc)?;
                changed = true;
            }
            let w = &mut self.engine;
            if let Some(f) = w.fade_records.iter_mut().find(|f| f.index == r) {
                f.object.no_shape = false;
            }
        }
        let place = self.fade_object_place(r);
        let w = &mut self.engine;
        if let Some(f) = w.fade_records.iter_mut().find(|f| f.index == r) {
            f.object.anim_sounds = None;
        }
        let ended = w.update_fade_record(r);
        let object = match &ended {
            Some(f) => Some(&f.object),
            None => w
                .fade_records
                .iter()
                .find(|f| f.index == r)
                .map(|f| &f.object),
        };
        if let (Some(o), Some(world)) = (object, place)
            && let Some(sounds) = o.anim_sounds
        {
            self.combat
                .sequence_sounds
                .push(crate::combat::SequenceSound {
                    tick,
                    object: o.index,
                    identifier: o.identifier,
                    collection: o.collection,
                    sounds,
                    world,
                    request_flags: u16::from(o.flags & 0x80 == 0),
                    velocity: o.velocity,
                });
        }
        let w = &mut self.engine;
        if let Some(ended) = ended
            && let Some(i) = ended.monster
        {
            let m = &mut w.monsters[i];
            m.flags &= 0xbdff_ffff;
            m.object.no_shape = false;
            if gameplay > 0x6ad {
                let z = w.monster_location_height(i, w.monsters[i].position);
                w.monsters[i].object.z = z;
            }
            changed = true;
        }
        Ok(changed)
    }

    pub(crate) fn fade_object_place(&self, r: i32) -> Option<[i32; 3]> {
        let w = &self.engine;
        let f = w.fade_records.iter().find(|f| f.index == r)?;
        let (x, y) = if f.host == crate::engine_rng::FadeRecord::NO_HOST {
            f.position
        } else {
            self.monster_place(f.host)?
        };
        Some([x, y, f.object.z])
    }

    pub(crate) fn monster_place(&self, i: usize) -> Option<(i32, i32)> {
        let w = &self.engine;
        let m = w.monsters.get(i)?;
        Some(match w.movers.get(i).and_then(Option::as_ref) {
            Some(v) => (v.x, v.y),
            None => m
                .unit_key()
                .and_then(|id| self.unit_world_xy(id))
                .unwrap_or(m.position),
        })
    }

    pub fn detonate_record_hit(
        &mut self,
        p: &mut crate::projectiles::FlightProjectile,
        keep: bool,
        hit: bool,
        hit_unit: Option<u32>,
        hit_other: Option<(u8, i32)>,
        tick: u32,
    ) -> Result<bool, Unmodelled> {
        let died_start = {
            let w = &mut self.engine;
            w.reserved_records.push(p.index);
            w.died_monsters_during_reserved.len()
        };
        let held = crate::explosions::ExplosionSource::of(p);
        if let Some(s) = held {
            self.combat.flight.detonating_records.push(s);
        }
        let r = self.detonate_record_reserved(p, keep, hit, hit_unit, hit_other, tick, died_start);
        if held.is_some() {
            self.combat.flight.detonating_records.pop();
        }
        {
            let w = &mut self.engine;
            w.sync_detached_projectile(p, died_start);
            w.reserved_records.pop();
            if w.reserved_records.is_empty() && w.updating_record_depth == 0 {
                w.died_monsters_during_reserved.clear();
            }
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn detonate_record_reserved(
        &mut self,
        p: &mut crate::projectiles::FlightProjectile,
        keep: bool,
        hit: bool,
        mut hit_unit: Option<u32>,
        hit_other: Option<(u8, i32)>,
        tick: u32,
        died_start: usize,
    ) -> Result<bool, Unmodelled> {
        let at = self.combat.flight.detonate_at.take();
        let Some(proj) = self
            .engine
            .catalog
            .projectiles
            .get(&p.definition)
            .map(DetonateProjectile::of)
        else {
            return Err(Unmodelled::new(
                draw_site::DETONATE_PROJECTILE_MISSING,
                format!("proj {} not loaded", p.definition),
            ));
        };
        if p.record_flags & 2 != 0 && proj.flags & 0xa000 == 0 {
            return Ok(true);
        }
        self.engine_sites.add(FREQUENCY_DRAW_SITE, 1);
        crate::engine_rng::log_draw(FREQUENCY_DRAW_SITE, self.rng.state);
        if frequency_corrected(&mut self.rng, proj.impact_frequency, 0x6b8) {
            self.engine.note_projectile('Z', p);
            self.replace_record(p, tick)?;
            return Ok(false);
        }
        self.engine.note_projectile('E', p);
        p.record_flags |= 1;
        if p.record_flags & 2 == 0 && p.object.above_ground <= 0x5ff && proj.stain_sequence != -1 {
            let collection = proj.collection.unwrap_or(FourCC::new([0xff; 4]));
            self.stain_mesh(
                tick,
                collection,
                proj.stain_sequence,
                [p.object.x, p.object.y, p.object.z],
            );
        }
        let point = [p.object.x, p.object.y, p.object.z];
        let damage = proj.damage;
        let impact = if p.record_flags & 2 == 0 && damage.deals_damage() {
            let mana = self.take_detonation_mana(p, proj);
            let single_target = damage.flags & 0x1002 == 0;
            let other = hit_other.filter(|_| single_target && hit_unit.is_none());
            if let Some((kind::SCENERY, index)) = other {
                return self.detonate_on_scenery(p, proj, &damage, index, keep, tick, mana);
            }
            if let Some((kind::PROJECTILE | 4 | crate::flags::OBJECT_KIND_FLAG, index)) = other {
                let flight = &self.combat.flight;
                let victim = (flight.flights.iter())
                    .find(|q| q.shape.as_ref().is_some_and(|o| o.index == index))
                    .map(|q| crate::explosions::VictimObject::Flight(q.id))
                    .or_else(|| {
                        (flight.dormant.iter())
                            .any(|d| d.object.index == index)
                            .then_some(crate::explosions::VictimObject::Dormant(index))
                    })
                    .or_else(|| {
                        (self.engine.projectiles.iter())
                            .any(|pr| pr.object.index == index)
                            .then_some(crate::explosions::VictimObject::Marker(index))
                    })
                    .or_else(|| {
                        (self.engine.scenery.iter())
                            .position(|s| !s.deleted && s.object.index == index)
                            .map(crate::explosions::VictimObject::Scenery)
                    });
                if let Some(victim) = victim {
                    return self
                        .detonate_on_object(p, proj, &damage, index, victim, keep, tick, mana);
                }
                if flight
                    .detonating_records
                    .iter()
                    .any(|s| s.index == index && s.flags & 0x200 == 0)
                    && damage.damage_delta > 0
                {
                    self.engine_sites.add(draw_site::DAMAGE_AMOUNT, 1);
                    crate::engine_rng::log_draw(draw_site::DAMAGE_AMOUNT, self.rng.state);
                    self.rng.next_u16();
                }
                return self.detonate_on_object_group(p, proj, -1, None, keep, tick);
            }
            if let Some((kind, _)) = other {
                if kind != kind::MONSTER && damage.damage_delta > 0 {
                    self.engine_sites.add(draw_site::DAMAGE_AMOUNT, 1);
                    crate::engine_rng::log_draw(draw_site::DAMAGE_AMOUNT, self.rng.state);
                    self.rng.next_u16();
                }
                None
            } else if hit && hit_unit.is_none() && single_target {
                None
            } else if single_target
                && (self.engine_attack_launch || p.engine)
                && let Some(u) = hit_unit
                && (self.engine.monster_index_by_identifier(u as u16).is_some())
            {
                let renames_before = self.engine.renamed_monsters.len();
                let r = self.engine_cause_damage(tick, p, proj, &damage, u, mana)?;
                {
                    let w = &self.engine;
                    hit_unit = Some(w.renamed_unit_since(renames_before, u));
                }
                r
            } else {
                self.combat.flight.detonating = Some(crate::explosions::ExplosionInfo {
                    unit: p.record_0a,
                    attacker: p.owner_monster,
                    attacker_id: usize::try_from(p.owner_monster)
                        .ok()
                        .and_then(|a| self.engine.monsters.get(a))
                        .map_or(0, |m| m.identifier),
                    velocity: [p.object.vx, p.object.vy, p.object.vz],
                    flags: if proj.flags & 0x400_0000 != 0 { 2 } else { 0 },
                    mana: mana.0,
                    factor_bits: mana.1.to_bits(),
                    source: crate::explosions::ExplosionSource::of(p),
                });
                let r =
                    self.cause_damage(tick, p.definition, &damage, p.owner, hit_unit, Some(point));
                self.combat.flight.detonating = None;
                r
            }
        } else {
            None
        };
        self.engine.sync_detached_projectile(p, died_start);
        let victim = impact.and(hit_unit);
        let group = match impact {
            Some(g) => g,
            None => proj.detonation_group,
        };
        let detonated = CombatEvent::ProjectileDetonated {
            tick,
            projectile_id: p.id,
            definition: p.definition,
            owner: p.owner,
            hit_unit,
            position: self.world_units_to_sim(point),
            group,
        };
        if let Some(group) = group {
            let record_src = crate::projectile_groups::record_object(p).ok_or_else(|| {
                Unmodelled::new(
                    draw_site::DETONATION_GROUP_NO_OBJECT,
                    "detonation group without an object",
                )
            })?;
            let src = match victim {
                Some(u) => {
                    crate::projectile_groups::SimSpawn::unit_object(self, u).ok_or_else(|| {
                        Unmodelled::new(
                            draw_site::IMPACT_GROUP_VICTIM,
                            "impact group victim object",
                        )
                    })?
                }
                None => record_src,
            };
            let scale = at.map_or(0, |a| a.1);
            let (flags, magnitude) = if p.record_flags & 2 != 0 {
                (if p.record_flags & 4 != 0 { 0x14 } else { 0x10 }, scale)
            } else {
                (
                    if p.record_flags & 4 != 0 { 4 } else { 0 },
                    i32::from(proj.group_scale.max(scale as i16)),
                )
            };
            let point = at.map_or(
                [
                    src.position[0],
                    src.position[1],
                    src.position[2] + ((i32::from(src.bottom) + i32::from(src.top)) >> 1),
                ],
                |a| a.0,
            );
            let desc = crate::projectile_groups::GroupDescriptor {
                flags,
                group,
                shading_object: src.index,
                object: record_src.index,
                owner: p.owner_monster,
                point,
                magnitude,
                velocity: [0; 3],
            };
            let mut w = crate::projectile_groups::SimSpawn::of_record(self, p, tick);
            crate::projectile_groups::new_projectile_group(&mut w, &desc)?;
        }
        self.combat.events.push(detonated);
        if proj.flags & 0x1000_0000 != 0 {
            self.projectile_starts_fire(p)?;
        }
        if proj.flags & 0x800_0000 != 0 {
            self.release_owner_monster(p);
        }
        if keep {
            p.record_flags &= !1;
        } else if let Some(s) = p.shape.as_ref() {
            self.engine.free_objects.insert(s.index);
        }
        Ok(keep)
    }

    fn take_detonation_mana(
        &mut self,
        p: &crate::projectiles::FlightProjectile,
        proj: DetonateProjectile,
    ) -> (i16, f32) {
        self.engine
            .take_detonation_mana(p.owner_monster, proj.raw_damage_flags, proj.flags)
    }

    #[allow(clippy::too_many_arguments)]
    fn detonate_on_scenery(
        &mut self,
        p: &mut crate::projectiles::FlightProjectile,
        proj: DetonateProjectile,
        damage: &mandrake_tag::projectile::DamageDefinition,
        index: i32,
        keep: bool,
        tick: u32,
        mana: (i16, f32),
    ) -> Result<bool, Unmodelled> {
        let point = [p.object.x, p.object.y, p.object.z];
        let Some(i) = self
            .engine
            .scenery
            .iter()
            .position(|s| !s.deleted && s.object.index == index)
        else {
            return self.detonate_on_object_group(p, proj, index, None, keep, tick);
        };
        let mut amount = i32::from(damage.damage_lower_bound as u16);
        if damage.damage_delta > 0 {
            self.engine_sites.add(draw_site::DAMAGE_AMOUNT, 1);
            crate::engine_rng::log_draw(draw_site::DAMAGE_AMOUNT, self.rng.state);
            amount += ((u32::from(self.rng.next_u16()) * damage.damage_delta as u32) >> 16) as i32;
        }
        let v = [p.object.vx, p.object.vy, p.object.vz];
        let scale = if damage.flags & 1 != 0 {
            crate::explosions::velocity_scale(v, 0x100)
        } else {
            0x100
        };
        let amount = i32::from(((i32::from(amount as i16) * i32::from(scale)) >> 8) as i16);
        let magnitude = if damage.flags & 0x1000 != 0 {
            0
        } else {
            i32::from(((i32::from(damage.word_0e) * amount) >> 12) as i16).min(0x100)
        };
        let info = Some(crate::explosions::ExplosionInfo {
            unit: p.record_0a,
            attacker: p.owner_monster,
            attacker_id: usize::try_from(p.owner_monster)
                .ok()
                .and_then(|a| self.engine.monsters.get(a))
                .map_or(0, |m| m.identifier),
            velocity: [p.object.vx, p.object.vy, p.object.vz],
            flags: if proj.flags & 0x400_0000 != 0 { 2 } else { 0 },
            mana: mana.0,
            factor_bits: mana.1.to_bits(),
            source: crate::explosions::ExplosionSource::of(p),
        });
        let started = self.scenery_object_hit(tick, i, damage, info, amount, magnitude, point)?;
        self.detonate_on_object_group(p, proj, index, started, keep, tick)
    }

    #[allow(clippy::too_many_arguments)]
    fn detonate_on_object(
        &mut self,
        p: &mut crate::projectiles::FlightProjectile,
        proj: DetonateProjectile,
        damage: &mandrake_tag::projectile::DamageDefinition,
        hit_object: i32,
        victim: crate::explosions::VictimObject,
        keep: bool,
        tick: u32,
        mana: (i16, f32),
    ) -> Result<bool, Unmodelled> {
        let point = [p.object.x, p.object.y, p.object.z];
        let info = Some(crate::explosions::ExplosionInfo {
            unit: p.record_0a,
            attacker: p.owner_monster,
            attacker_id: usize::try_from(p.owner_monster)
                .ok()
                .and_then(|a| self.engine.monsters.get(a))
                .map_or(0, |m| m.identifier),
            velocity: [p.object.vx, p.object.vy, p.object.vz],
            flags: if proj.flags & 0x400_0000 != 0 { 2 } else { 0 },
            mana: mana.0,
            factor_bits: mana.1.to_bits(),
            source: crate::explosions::ExplosionSource::of(p),
        });
        let hit = crate::explosions::ObjectHit {
            definition: p.definition,
            damage: *damage,
            owner: p.owner,
            point,
            info,
            scale: 0x100,
            site: draw_site::DAMAGE_AMOUNT,
        };
        let started = self.object_hit(tick, victim, &hit)?;
        self.detonate_on_object_group(p, proj, hit_object, started, keep, tick)
    }

    fn hit_object_point(&self, index: i32) -> Option<[i32; 3]> {
        if let Some(s) = self
            .engine
            .scenery
            .iter()
            .find(|s| !s.deleted && s.object.index == index)
        {
            let headers = self.engine.headers(s.object.collection);
            let (_, bottom, top) = s.object.bounds(headers).unwrap_or((0, 0, 0));
            return Some([
                s.position.0,
                s.position.1,
                s.object.z + ((i32::from(bottom) + i32::from(top)) >> 1),
            ]);
        }
        if let Some(q) = self
            .combat
            .flight
            .flights
            .iter()
            .find(|q| q.shape.as_ref().is_some_and(|o| o.index == index))
        {
            return Some([
                q.object.x,
                q.object.y,
                q.object.z + ((i32::from(q.object.bottom) + i32::from(q.object.top)) >> 1),
            ]);
        }
        if let Some(d) = self
            .combat
            .flight
            .dormant
            .iter()
            .find(|d| d.object.index == index)
        {
            let headers = self.engine.headers(d.object.collection);
            let (_, bottom, top) = d.object.bounds(headers).unwrap_or((0, 0, 0));
            return Some([
                d.position[0],
                d.position[1],
                d.position[2] + ((i32::from(bottom) + i32::from(top)) >> 1),
            ]);
        }
        if let Some(pr) = self
            .engine
            .projectiles
            .iter()
            .find(|pr| pr.object.index == index)
        {
            let headers = self.engine.headers(pr.object.collection);
            let (_, bottom, top) = pr.object.bounds(headers).unwrap_or((0, 0, 0));
            return Some([
                pr.position.0,
                pr.position.1,
                pr.object.z + ((i32::from(bottom) + i32::from(top)) >> 1),
            ]);
        }
        None
    }

    fn detonate_on_object_group(
        &mut self,
        p: &mut crate::projectiles::FlightProjectile,
        proj: DetonateProjectile,
        hit_object: i32,
        started: Option<Option<FourCC>>,
        keep: bool,
        tick: u32,
    ) -> Result<bool, Unmodelled> {
        let point = [p.object.x, p.object.y, p.object.z];
        let group = match started {
            Some(g) => g,
            None => proj.detonation_group,
        };
        if let Some(group) = group {
            let record_src = crate::projectile_groups::record_object(p).ok_or_else(|| {
                Unmodelled::new(
                    draw_site::DETONATION_GROUP_NO_OBJECT,
                    "detonation group without an object",
                )
            })?;
            let (flags, magnitude) = (
                if p.record_flags & 4 != 0 { 4 } else { 0 },
                i32::from(proj.group_scale.max(0)),
            );
            let (shading_object, group_point) = if hit_object != -1 && started.is_some() {
                match self.hit_object_point(hit_object) {
                    Some(pt) => (hit_object, pt),
                    None => (0, [0, 0, 0]),
                }
            } else {
                (
                    record_src.index,
                    [
                        record_src.position[0],
                        record_src.position[1],
                        record_src.position[2]
                            + ((i32::from(record_src.bottom) + i32::from(record_src.top)) >> 1),
                    ],
                )
            };
            let desc = crate::projectile_groups::GroupDescriptor {
                flags,
                group,
                shading_object,
                object: record_src.index,
                owner: p.owner_monster,
                point: group_point,
                magnitude,
                velocity: [0; 3],
            };
            let mut w = crate::projectile_groups::SimSpawn::of_record(self, p, tick);
            crate::projectile_groups::new_projectile_group(&mut w, &desc)?;
        }
        self.combat.events.push(CombatEvent::ProjectileDetonated {
            tick,
            projectile_id: p.id,
            definition: p.definition,
            owner: p.owner,
            hit_unit: None,
            position: self.world_units_to_sim(point),
            group,
        });
        if proj.flags & 0x1000_0000 != 0 {
            self.projectile_starts_fire(p)?;
        }
        if proj.flags & 0x800_0000 != 0 {
            self.release_owner_monster(p);
        }
        if keep {
            p.record_flags &= !1;
        } else if let Some(s) = p.shape.as_ref() {
            self.engine.free_objects.insert(s.index);
        }
        Ok(keep)
    }

    fn engine_cause_damage(
        &mut self,
        tick: u32,
        p: &crate::projectiles::FlightProjectile,
        proj: DetonateProjectile,
        damage: &mandrake_tag::projectile::DamageDefinition,
        unit: u32,
        mana: (i16, f32),
    ) -> Result<Option<Option<FourCC>>, Unmodelled> {
        let Some((time, mut actions)) = self.engine_hit.take().or_else(|| {
            let w = &mut self.engine;
            Some((tick as i32, w.map_actions.take()))
        }) else {
            return Err(Unmodelled::new(
                draw_site::CAUSE_DAMAGE_NO_ENGINE_MODEL,
                "no engine model",
            ));
        };
        let in_stage = self.engine_attack_launch;
        let r = self.engine_cause_damage_in_stage(
            tick,
            p,
            proj,
            damage,
            (unit, mana),
            time,
            &mut actions,
        );
        if in_stage {
            if let Some(a) = actions.as_mut() {
                a.drain_pending_deletions(&mut self.engine.pending_deleted_map_actions);
            }
            self.engine_hit = Some((time, actions));
        } else {
            self.engine.restore_map_actions(actions);
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn engine_cause_damage_in_stage(
        &mut self,
        tick: u32,
        p: &crate::projectiles::FlightProjectile,
        proj: DetonateProjectile,
        damage: &mandrake_tag::projectile::DamageDefinition,
        (unit, mana): (u32, (i16, f32)),
        time: i32,
        actions: &mut Option<crate::map_actions::MapActions>,
    ) -> Result<Option<Option<FourCC>>, Unmodelled> {
        let world = &self.engine;
        let Some(v) = world.monster_index_by_identifier(unit as u16) else {
            return Err(Unmodelled::new(
                draw_site::CAUSE_DAMAGE_NO_ENGINE_MODEL,
                format!("unit {unit} is no engine monster"),
            ));
        };
        let attacker_id = usize::try_from(p.owner_monster)
            .ok()
            .and_then(|a| world.monsters.get(a))
            .map_or(0, |m| m.identifier);
        let mut info =
            crate::engine_damage::DamageInfo::new(p.record_0a, p.owner_monster, attacker_id);
        info.point = [p.object.x, p.object.y, p.object.z];
        info.velocity = [p.object.vx, p.object.vy, p.object.vz];
        info.scale = p.record_0e;
        (info.mana, info.factor) = mana;
        if proj.flags & 0x400_0000 != 0 {
            info.flags = 2;
        }
        let hp_before = world.monsters[v].object.vitality;
        self.engine
            .statistics
            .note_hit(info.unit, p.definition, info.point);
        self.in_engine_stage(time, actions, v, |h, mv| {
            h.cause_damage(mv, damage, &mut info)
        })?;
        self.engine.statistics.note(|| "h".into());
        self.record_engine_hit_result(
            (tick, time),
            actions,
            (v, unit, hp_before),
            (p.owner, p.definition),
            damage,
            &info,
            Some(p.index),
        )?;
        Ok((info.flags & 1 != 0).then_some(info.group))
    }

    pub(crate) fn engine_explosion_hit(
        &mut self,
        tick: u32,
        unit: u32,
        owner: u32,
        definition: FourCC,
        damage: &mandrake_tag::projectile::DamageDefinition,
        mut hit: crate::engine_damage::DamageInfo,
    ) -> Result<Option<Option<FourCC>>, Unmodelled> {
        let Some(v) = self.engine.monster_index_by_identifier(unit as u16) else {
            return Ok(None);
        };
        let time = tick as i32;
        let mut actions = self.engine.map_actions.take();
        let r = (|| {
            let hp_before = self.engine.monsters[v].object.vitality;
            self.engine
                .statistics
                .note_hit(hit.unit, definition, hit.point);
            self.in_engine_stage(time, &mut actions, v, |h, mv| {
                h.accelerate_monster(mv, damage, &mut hit)
            })?;
            self.engine.statistics.note(|| "h".into());
            self.record_engine_hit_result(
                (tick, time),
                &mut actions,
                (v, unit, hp_before),
                (owner, definition),
                damage,
                &hit,
                None,
            )?;
            Ok((hit.flags & 1 != 0).then_some(hit.group))
        })();
        self.engine.restore_map_actions(actions);
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn record_engine_hit_result(
        &mut self,
        (tick, time): (u32, i32),
        actions: &mut Option<crate::map_actions::MapActions>,
        (v, unit, hp_before): (usize, u32, i32),
        (owner, definition): (u32, FourCC),
        damage: &mandrake_tag::projectile::DamageDefinition,
        info: &crate::engine_damage::DamageInfo,
        record: Option<i32>,
    ) -> Result<(), Unmodelled> {
        let unit = self.engine.monsters[v].unit_key().unwrap_or(unit);
        let hp_after = self.engine.monsters[v].object.vitality;
        let flinch = self.engine.monsters[v].mode == 15;
        if (info.killed.is_some() || hp_after > 0)
            && let Some(u) = self.units.get_mut(&unit)
        {
            u.health = Fixed16::from_i32(hp_after);
        }
        self.combat.events.push(CombatEvent::UnitDamaged {
            tick,
            unit_id: unit,
            attacker: owner,
            definition,
            damage_type: damage.damage_type,
            amount: hp_before - hp_after,
            hp_before,
            hp_after,
            lethal: info.killed.is_some(),
        });
        if let Some(code) = info.killed {
            self.kill_engine_monster(
                (tick, time),
                actions,
                (v, unit),
                code,
                damage,
                (i32::from(info.amount), info.point),
                record,
            )?;
            self.combat.events.push(CombatEvent::UnitKilled {
                tick,
                unit_id: unit,
                killer: owner,
                animation_code: code,
            });
            if self
                .engine
                .monster_index_by_identifier(unit as u16)
                .is_none()
            {
                self.units.remove(&unit);
            }
        } else if flinch {
            self.combat.events.push(CombatEvent::HitReaction {
                tick,
                unit_id: unit,
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn kill_engine_monster(
        &mut self,
        (tick, time): (u32, i32),
        actions: &mut Option<crate::map_actions::MapActions>,
        (v, unit): (usize, u32),
        code: u8,
        damage: &mandrake_tag::projectile::DamageDefinition,
        (amount, point): (i32, [i32; 3]),
        record: Option<i32>,
    ) -> Result<(), Unmodelled> {
        if self.engine.monsters[v].mode == 14 {
            self.engine.monsters[v].object.shading_slot = 0;
        }
        self.launch_death_group(tick, unit, code, damage, amount, Some(point), true, record)?;
        self.kill_monster_body_13(tick, unit, code, damage, amount, point, record)?;
        self.kill_monster_ammunition(tick, unit, code, damage, amount, point, record)?;
        self.kill_monster_carried(tick, unit, code, damage, amount, point, record)?;
        self.in_engine_stage(time, actions, v, |h, _| h.kill_monster())
    }

    pub(crate) fn in_engine_stage<R>(
        &mut self,
        time: i32,
        actions: &mut Option<crate::map_actions::MapActions>,
        v: usize,
        f: impl FnOnce(
            &mut crate::engine_rng::WorldHooks<'_, '_>,
            Option<&mut crate::engine_move::EngineMover>,
        ) -> Result<R, Unmodelled>,
    ) -> Result<R, Unmodelled> {
        let before_ids = self.snapshot_live_monster_ids();
        self.lend_movers();
        let mut world = std::mem::take(&mut self.engine);
        let mut rng_state = std::mem::take(&mut self.rng);
        let mut sites = std::mem::take(&mut self.engine_sites);
        world.projectile_records = std::mem::take(&mut self.combat.flight.flights);
        world.dormant_objects = std::mem::take(&mut self.combat.flight.dormant);
        world.explosions = std::mem::take(&mut self.combat.explosions);
        world.current_time = time;
        world.solid_elsewhere.clear();
        let seq_before = world.monster_creation_seq(v);
        let mut mv = world.movers.get_mut(v).and_then(Option::take);
        let r = {
            let mut rng = crate::engine_rng::EngineRng {
                rng: &mut rng_state,
                sites: &mut sites,
            };
            let mut hooks = crate::engine_rng::WorldHooks {
                world: &mut world,
                actions,
                rng: &mut rng,
                monster: v,
                time,
                host: self,
            };
            f(&mut hooks, mv.as_mut())
        };
        if world.monsters.get(v).is_some_and(|m| m.identifier != 0)
            && world.monster_creation_seq(v) == seq_before
            && let Some(slot) = world.movers.get_mut(v)
        {
            *slot = mv;
        }
        self.combat.flight.flights = std::mem::take(&mut world.projectile_records);
        self.combat.flight.dormant = std::mem::take(&mut world.dormant_objects);
        self.combat.explosions = std::mem::take(&mut world.explosions);
        self.rng = rng_state;
        self.engine_sites = sites;
        self.engine = world;
        self.sync_scenery_changes();
        self.take_cells_change(None);
        self.drain_engine_launched_groups(time as u32);
        self.sync_solid_objects();
        self.return_movers();
        self.prune_deleted_units(&before_ids);
        r
    }

    pub(crate) fn stain_mesh(
        &mut self,
        tick: u32,
        collection: FourCC,
        sequence: i16,
        point: [i32; 3],
    ) {
        self.engine_sites.add(draw_site::MESH_STAIN, 1);
        crate::engine_rng::log_draw(draw_site::MESH_STAIN, self.rng.state);
        let random = self.rng.next_u16();
        let stain = Stain {
            collection,
            sequence,
            point,
            random,
        };
        self.combat.flight.stains.push(stain);
        self.combat
            .events
            .push(CombatEvent::StainMesh { tick, stain });
    }

    pub fn replace_record(
        &mut self,
        p: &crate::projectiles::FlightProjectile,
        tick: u32,
    ) -> Result<(), Unmodelled> {
        let depth = self.combat.flight.replace_depth;
        let run = depth < 0x100 && !self.combat.flight.replace_overflow;
        if depth >= 0x100 {
            self.combat.flight.replace_overflow = true;
        }
        if run {
            self.combat.flight.replace_depth = depth + 1;
            self.engine.reserved_records.push(p.index);
            let r = self.replace_with(p, tick);
            self.engine.reserved_records.pop();
            if self.engine.reserved_records.is_empty() && self.engine.updating_record_depth == 0 {
                self.engine.died_monsters_during_reserved.clear();
            }
            self.combat.flight.replace_depth = depth;
            r?;
        }
        if depth == 0 {
            self.combat.flight.replace_overflow = false;
        }
        if let Some(s) = p.shape.as_ref() {
            self.engine.free_objects.insert(s.index);
        }
        Ok(())
    }

    fn replace_with(
        &mut self,
        p: &crate::projectiles::FlightProjectile,
        tick: u32,
    ) -> Result<(), Unmodelled> {
        let Some((group_0, projectile_5c, unit_90)) = self
            .engine
            .catalog
            .projectiles
            .get(&p.definition)
            .map(|proj| {
                let next = proj
                    .raw
                    .get(0x5c..0x60)
                    .is_some_and(|b| b != [0, 0, 0, 0])
                    .then_some(proj.projectile_5c)
                    .flatten();
                let unit = proj
                    .raw
                    .get(0x90..0x94)
                    .and_then(|b| <[u8; 4]>::try_from(b).ok())
                    .filter(|b| *b != [0, 0, 0, 0] && *b != [0xff; 4]);
                (proj.groups[0], next, unit)
            })
        else {
            return Err(Unmodelled::new(
                draw_site::REPLACE_PROJECTILE_MISSING,
                format!("proj {} not loaded", p.definition),
            ));
        };
        let src = crate::projectile_groups::record_object(p);
        let pos = [p.object.x, p.object.y, p.object.z];
        let v = [p.object.vx, p.object.vy, p.object.vz];
        let object = src.map_or(-1, |s| s.index);
        if let Some(group) = group_0 {
            let speed = crate::projectiles::isqrt(v.iter().fold(0u32, |s, &c| {
                s.wrapping_add((i32::from(c) * i32::from(c)) as u32)
            }));
            let desc = crate::projectile_groups::GroupDescriptor {
                flags: 1,
                group,
                shading_object: object,
                object,
                owner: p.owner_monster,
                point: pos,
                magnitude: i32::from(speed as i16),
                velocity: v,
            };
            crate::projectile_groups::new_projectile_group(
                &mut crate::projectile_groups::SimSpawn::of_record(self, p, tick),
                &desc,
            )?;
        }
        if let Some(next) = projectile_5c {
            let target = if p.target_monster != -1 {
                p.target_monster
            } else {
                p.target
                    .and_then(|t| self.engine.monster_index_by_identifier(t as u16))
                    .map_or(-1, |i| i as i16)
            };
            let desc = crate::projectile_groups::ProjectileDescriptor {
                definition: next,
                flags: 0,
                position: pos,
                velocity: v,
                facing: p.facing,
                elevation: p.elevation,
                word_1c: 0x100,
                owner_monster: -1,
                parent: p.index as i16,
                owner_object: object,
                target,
                target_point: [0; 3],
            };
            crate::projectile_groups::new_projectile(
                &mut crate::projectile_groups::SimSpawn::of_record(self, p, tick),
                &desc,
            )?;
        }
        let gameplay = self.engine.formation_globals.gameplay_version;
        if gameplay > game_options::GAMEPLAY_1_6
            && p.record_36 != -1
            && let Some(unit) = unit_90
        {
            self.replacement_monster(unit, p, tick)?;
        }
        Ok(())
    }

    fn replacement_monster(
        &mut self,
        unit: [u8; 4],
        p: &crate::projectiles::FlightProjectile,
        tick: u32,
    ) -> Result<(), Unmodelled> {
        self.sync_engine_positions();
        self.lend_objects();
        let w = &mut self.engine;
        let r = w.replacement_monster(
            unit,
            p,
            &mut crate::engine_rng::EngineRng {
                rng: &mut self.rng,
                sites: &mut self.engine_sites,
            },
        );

        self.return_objects();
        self.drain_engine_launched_groups(tick);
        r?;
        self.attach_shown_monsters();
        Ok(())
    }
}

fn velocity_angles(v: [i16; 3], facing: u16) -> (u16, u16) {
    let heading = if v[0] == 0 && v[1] == 0 {
        facing
    } else {
        arctangent(i32::from(v[0]), i32::from(v[1]))
    };
    let h = (f64::from(v[0]).powi(2) + f64::from(v[1]).powi(2)).sqrt() as i32;
    (heading, arctangent(h, i32::from(v[2])))
}

struct FastSimUpdate<'a> {
    rng: &'a mut mandrake_math::BungieRng,
    engine_sites: &'a mut crate::engine_rng::SiteCounts,
    stains: &'a mut Vec<Stain>,
    events: &'a mut Vec<CombatEvent>,
    game_options_high: u16,
    tick: u32,
}

impl crate::projectiles::UpdateWorld for FastSimUpdate<'_> {
    fn chance(&mut self, _site: u32, threshold: u16) -> bool {
        crate::engine_rng::log_draw(FREQUENCY_DRAW_SITE, self.rng.state);
        self.engine_sites.add(FREQUENCY_DRAW_SITE, 1);
        frequency_corrected(self.rng, threshold, COLLISION_CHANCE_VERSION_CUT)
    }
    fn draw(&mut self, site: u32) -> u16 {
        self.engine_sites.add(site, 1);
        crate::engine_rng::log_draw(site, self.rng.state);
        self.rng.next_u16()
    }
    fn stain(&mut self, collection: FourCC, sequence: i16, point: [i32; 3]) {
        self.engine_sites.add(draw_site::MESH_STAIN, 1);
        crate::engine_rng::log_draw(draw_site::MESH_STAIN, self.rng.state);
        let random = self.rng.next_u16();
        let stain = Stain {
            collection,
            sequence,
            point,
            random,
        };
        self.stains.push(stain);
        self.events.push(CombatEvent::StainMesh {
            tick: self.tick,
            stain,
        });
    }
    fn trail(
        &mut self,
        _p: &crate::projectiles::FlightProjectile,
        _desc: &crate::projectile_groups::ProjectileDescriptor,
    ) -> Result<(), Unmodelled> {
        unreachable!("trail guarded out of fast path")
    }
    fn game_options_high(&self) -> u16 {
        self.game_options_high
    }
    fn media_group(
        &mut self,
        _p: &crate::projectiles::FlightProjectile,
        _t: usize,
    ) -> Result<(), Unmodelled> {
        unreachable!("media_group guarded out of fast path")
    }
    fn target_monster_position(&self, _target: u32) -> Option<(i32, i32)> {
        unreachable!("homing guarded out of fast path")
    }
    fn target_monster_index_position(&self, _index: i16) -> Option<(i32, i32)> {
        unreachable!("homing guarded out of fast path")
    }
    fn lightning(&self, _link: (i16, i16)) -> Option<crate::projectiles::LightningView> {
        unreachable!("lightning guarded out of fast path")
    }
    fn lightning_ground_hit(&mut self, _index: i16) {
        unreachable!("lightning guarded out of fast path")
    }
    fn lightning_object_hit(&mut self, _index: i16, _object: i32) {
        unreachable!("lightning guarded out of fast path")
    }
}

struct SimUpdate<'a> {
    sim: &'a mut Simulation,
    tick: u32,
    pending: Option<&'a mut CollisionList>,
    any_solid: bool,
}

impl SimUpdate<'_> {
    /// The updating record is out of the list, but its index is still taken, also for what a
    /// projectile that detonates at its creation spawns.
    fn with_reserved_record<R>(
        &mut self,
        index: i32,
        spawn: impl FnOnce(&mut Simulation) -> R,
    ) -> R {
        self.sim.engine.reserved_records.push(index);
        let r = spawn(self.sim);
        self.sim.engine.reserved_records.pop();
        r
    }

    fn force(&mut self) {
        if let Some(list) = self.pending.take() {
            list.pending = false;
            self.sim
                .refresh_collision_objects_with(list, self.any_solid);
        }
    }
}

impl crate::projectiles::UpdateWorld for SimUpdate<'_> {
    fn chance(&mut self, _site: u32, threshold: u16) -> bool {
        crate::engine_rng::log_draw(FREQUENCY_DRAW_SITE, self.sim.rng.state);
        self.sim.engine_sites.add(FREQUENCY_DRAW_SITE, 1);
        frequency_corrected(&mut self.sim.rng, threshold, COLLISION_CHANCE_VERSION_CUT)
    }
    fn draw(&mut self, site: u32) -> u16 {
        self.sim.engine_sites.add(site, 1);
        crate::engine_rng::log_draw(site, self.sim.rng.state);
        self.sim.rng.next_u16()
    }
    fn stain(&mut self, collection: FourCC, sequence: i16, point: [i32; 3]) {
        self.force();
        self.sim.stain_mesh(self.tick, collection, sequence, point);
    }
    fn trail(
        &mut self,
        p: &crate::projectiles::FlightProjectile,
        desc: &crate::projectile_groups::ProjectileDescriptor,
    ) -> Result<(), Unmodelled> {
        self.force();
        let tick = self.tick;
        self.with_reserved_record(p.index, |sim| {
            let mut w = crate::projectile_groups::SimSpawn::of_record(sim, p, tick);
            crate::projectile_groups::new_projectile(&mut w, desc).map(|_| ())
        })
    }
    fn game_options_high(&self) -> u16 {
        self.sim.game_options_high
    }
    fn media_group(
        &mut self,
        p: &crate::projectiles::FlightProjectile,
        t: usize,
    ) -> Result<(), Unmodelled> {
        self.force();
        let tick = self.tick;
        self.with_reserved_record(p.index, |sim| {
            crate::projectile_groups::new_media_group(sim, tick, p, t)
        })
    }
    fn target_monster_position(&self, target: u32) -> Option<(i32, i32)> {
        let engine = &self.sim.engine;
        if let Some(idx) = engine.monster_index_by_identifier(target as u16) {
            return Some(engine.monsters[idx].position);
        }
        self.sim
            .units
            .get(&target)
            .map(|u| self.sim.world_to_command_point(u.position))
    }
    fn target_monster_index_position(&self, index: i16) -> Option<(i32, i32)> {
        let idx = usize::try_from(index).ok()?;
        let m = self.sim.engine.monsters.get(idx)?;
        (m.identifier != 0).then_some(m.position)
    }
    fn lightning(&self, link: (i16, i16)) -> Option<crate::projectiles::LightningView> {
        let w = &self.sim.engine;
        let r = w.lightning.get(link.0, link.1)?;
        let flags = w.catalog.lightnings.get(&r.system).map_or(0, |d| d.flags);
        Some(crate::projectiles::LightningView {
            head: r.head,
            end: r.end,
            target: r.target.0,
            target_alive: r.target.0 != -1 && w.lightning_object_alive(r.target.0, r.target.1),
            state: r.state,
            flags,
        })
    }
    fn lightning_ground_hit(&mut self, index: i16) {
        self.force();
        {
            let w = &mut self.sim.engine;
            w.lightning_ground_hit(index);
        }
    }
    fn lightning_object_hit(&mut self, index: i16, object: i32) {
        self.force();
        {
            let w = &mut self.sim.engine;
            w.lightning_object_hit(index, object as i16);
        }
    }
}

#[derive(Default)]
pub(crate) struct CollisionList {
    pub(crate) sorted: Vec<CollisionObject>,
    cells: crate::projectiles::ObjectCells,
    unsorted: Vec<CollisionObject>,
    keys: Vec<u64>,
    spare: Vec<CollisionObject>,
    spare_keys: Vec<u64>,
    cached_scenery: Vec<CollisionObject>,
    cached_scenery_keys: Vec<u64>,
    scenery_sorted: Vec<(std::cmp::Reverse<u64>, u32)>,
    scenery_sorted_valid: bool,
    dyn_keyed: Vec<(std::cmp::Reverse<u64>, u32)>,
    at_of: Vec<u32>,
    ids: Vec<(u32, (i32, i32))>,
    tables: CollisionTables,
    valid: bool,
    pending: bool,
}

#[derive(Default)]
struct CollisionTables {
    stamp: u32,
    slots: Vec<(u32, u32)>,
    links: Vec<(u32, u64)>,
    other_links: std::collections::HashMap<i32, u64>,
    scenery: SceneryLinks,
    id_bits: Vec<u64>,
    unit_xy: Vec<(i32, i32)>,
}

impl CollisionTables {
    const IDS: usize = 1 << 16;

    fn living_units(
        &mut self,
        living: impl Iterator<Item = (u32, (i32, i32))>,
        ids: &mut Vec<(u32, (i32, i32))>,
    ) {
        ids.clear();
        self.id_bits.resize(Self::IDS / 64, 0);
        self.unit_xy.resize(Self::IDS, (0, 0));
        let mut large = false;
        let mut words = 0;
        for (id, xy) in living {
            match self.id_bits.get_mut(id as usize / 64) {
                Some(w) => {
                    *w |= 1 << (id % 64);
                    self.unit_xy[id as usize] = xy;
                    words = words.max(id as usize / 64 + 1);
                }
                None => {
                    large = true;
                    ids.push((id, xy));
                }
            }
        }
        let first_large = ids.len();
        for (k, w) in self.id_bits[..words].iter_mut().enumerate() {
            let mut bits = std::mem::take(w);
            while bits != 0 {
                let id = k as u32 * 64 + bits.trailing_zeros();
                ids.push((id, self.unit_xy[id as usize]));
                bits &= bits - 1;
            }
        }
        if large {
            ids.rotate_left(first_large);
            ids.sort_unstable_by_key(|e| e.0);
        }
    }

    fn begin(&mut self) {
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.slots.clear();
            self.links.clear();
            self.stamp = 1;
        }
        self.other_links.clear();
    }

    fn index_monsters(&mut self, monsters: &[crate::engine_rng::EngineMonster]) {
        self.slots.resize(Self::IDS, (0, 0));
        for (i, m) in monsters.iter().enumerate() {
            if let Some(key) = m.unit_key() {
                let e = &mut self.slots[key as usize];
                if e.0 != self.stamp {
                    *e = (self.stamp, i as u32);
                }
                self.set_link(m.object.index, m.cell_link);
            }
        }
    }

    fn monster_slot(&self, id: u32) -> Option<usize> {
        self.slots
            .get(id as usize)
            .filter(|e| e.0 == self.stamp)
            .map(|e| e.1 as usize)
    }

    fn set_link(&mut self, index: i32, link: u64) {
        match usize::try_from(index).ok().filter(|&i| i < Self::IDS) {
            Some(i) => {
                if i >= self.links.len() {
                    self.links.resize((i + 1).next_power_of_two(), (0, 0));
                }
                self.links[i] = (self.stamp, link);
            }
            None => {
                self.other_links.insert(index, link);
            }
        }
    }

    fn scenery_links(
        &mut self,
        cells: std::sync::Arc<crate::engine_rng::SceneryCells>,
        scenery: &[crate::engine_rng::EngineScenery],
    ) {
        if !self
            .scenery
            .made_for
            .as_ref()
            .is_some_and(|c| std::sync::Arc::ptr_eq(c, &cells))
        {
            self.scenery = SceneryLinks::new(scenery);
            self.scenery.made_for = Some(cells);
        }
        #[cfg(feature = "identity-checks")]
        {
            let fresh = SceneryLinks::new(scenery);
            assert!(fresh.links == self.scenery.links && fresh.others == self.scenery.others);
        }
    }

    fn link(&self, index: i32) -> u64 {
        match usize::try_from(index).ok().filter(|&i| i < Self::IDS) {
            Some(i) => match self.links.get(i).filter(|e| e.0 == self.stamp) {
                Some(e) => e.1,
                None => self.scenery.links.get(i).copied().unwrap_or(0),
            },
            None => self
                .other_links
                .get(&index)
                .or_else(|| self.scenery.others.get(&index))
                .copied()
                .unwrap_or(0),
        }
    }
}

#[derive(Default)]
struct SceneryLinks {
    made_for: Option<std::sync::Arc<crate::engine_rng::SceneryCells>>,
    links: Vec<u64>,
    others: std::collections::HashMap<i32, u64>,
}

impl SceneryLinks {
    fn new(scenery: &[crate::engine_rng::EngineScenery]) -> Self {
        let mut out = Self::default();
        for s in scenery {
            match usize::try_from(s.object.index)
                .ok()
                .filter(|&i| i < CollisionTables::IDS)
            {
                Some(i) => {
                    if i >= out.links.len() {
                        out.links.resize(i + 1, 0);
                    }
                    out.links[i] = s.cell_link;
                }
                None => {
                    out.others.insert(s.object.index, s.cell_link);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod history_map_tests {
    use super::{ObjectHistory, ObjectHistoryMap};
    use mandrake_common::FourCC;
    use std::collections::BTreeMap;

    fn copy(n: i32) -> ObjectHistory {
        ObjectHistory {
            position: [n, 0, 0],
            velocity: [0; 3],
            facing: 0,
            elevation: 0,
            scale: 0,
            collection: FourCC::new(*b"test"),
            sequence: 0,
            permutation: 0,
            shading_slot: 0,
            core: None,
            frame: 0,
            view: 0,
        }
    }

    #[test]
    fn the_kept_table_is_the_map_it_replaced() {
        let mut ours = ObjectHistoryMap::default();
        let mut map: BTreeMap<i32, ObjectHistory> = BTreeMap::new();
        let mut seed = 1u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 8) % n
        };
        for tick in 0..50 {
            ours.clear();
            map.clear();
            for step in 0..200 {
                let index = match next(10) {
                    0 => 70_000 + next(4) as i32,
                    1 => -1 - next(3) as i32,
                    _ => next(120) as i32,
                };
                let h = copy(tick * 1000 + step);
                match next(3) {
                    0 => {
                        ours.put(index, true, h);
                        map.insert(index, h);
                    }
                    1 => {
                        ours.put(index, false, h);
                        map.entry(index).or_insert(h);
                    }
                    _ => assert_eq!(ours.remove(&index), map.remove(&index)),
                }
                assert_eq!(ours.len(), map.len());
            }
            for index in -5..130 {
                assert_eq!(ours.get(&index), map.get(&index), "{index}");
            }
            assert_eq!(format!("{ours:?}"), format!("{map:?}"));
            assert_eq!(format!("{ours:#?}"), format!("{map:#?}"));
        }
    }

    #[test]
    fn homing_target_position_does_not_fall_back_to_monster_slot() {
        use super::SimUpdate;
        use crate::Simulation;
        use crate::projectiles::UpdateWorld;
        let mut sim = Simulation::new(1);
        let mut w = crate::collide::tests::world((5_000, 6_000), (9_000, 9_000));
        w.monsters[0].identifier = 42;
        sim.set_engine_world(w);
        let u = SimUpdate {
            sim: &mut sim,
            tick: 0,
            pending: None,
            any_solid: false,
        };
        assert_eq!(u.target_monster_position(42), Some((5_000, 6_000)));
        assert_eq!(u.target_monster_position(0), None);
    }

    #[test]
    fn homing_target_index_position_tracks_renamed_monster_and_rejects_deleted() {
        use super::SimUpdate;
        use crate::Simulation;
        use crate::projectiles::UpdateWorld;
        let mut sim = Simulation::new(1);
        let mut w = crate::collide::tests::world((5_000, 6_000), (9_000, 9_000));
        w.monsters[0].identifier = 10057;
        w.rename_monster(0);
        assert_eq!(w.monsters[0].identifier, i16::MIN);
        sim.set_engine_world(w);
        {
            let u = SimUpdate {
                sim: &mut sim,
                tick: 0,
                pending: None,
                any_solid: false,
            };
            assert_eq!(u.target_monster_index_position(0), Some((5_000, 6_000)));
            assert_eq!(u.target_monster_index_position(-1), None);
            assert_eq!(u.target_monster_index_position(99), None);
        }
        sim.engine.monsters[0].identifier = 0;
        let u = SimUpdate {
            sim: &mut sim,
            tick: 0,
            pending: None,
            any_solid: false,
        };
        assert_eq!(u.target_monster_index_position(0), None);
    }

    #[test]
    fn homing_projectile_steers_toward_panicked_target_and_flies_unguided_after_death() {
        use crate::Simulation;
        use crate::projectiles::{
            FlightDefinition, FlightProjectile, FlightTerrain, LaunchDescriptor,
        };
        let mut sim = Simulation::new(1);
        let mut w = crate::collide::tests::world((10_000, 20_000), (20_000, 20_000));
        w.monsters[0].identifier = 10057;
        w.monsters[1].identifier = 10058;
        let mut raw = vec![0u8; 256];
        raw[0x5a..0x5c].copy_from_slice(&64u16.to_be_bytes());
        let proj =
            mandrake_tag::ProjectileDefinition::from_bytes(FourCC::new(*b"maeb"), &raw).unwrap();
        let mut def = FlightDefinition::new(
            &proj,
            mandrake_tag::object::ObjectPhysics::default(),
            mandrake_tag::SequenceWorldBounds::default(),
        );
        def.flags |= 2;
        def.speed = 0x100;
        def.proj = Some(std::sync::Arc::new(proj));
        sim.set_engine_world(w);
        sim.combat.flight.terrain = Some(FlightTerrain::flat(64, 64, 0));
        sim.combat
            .definitions
            .flights
            .insert(FourCC::new(*b"maeb"), std::sync::Arc::new(def.clone()));

        let desc = LaunchDescriptor {
            flags: 0,
            position: [10_000, 10_000, 500],
            velocity: [100, 0, 0],
            facing: 0,
            elevation: 0,
            owner_object: -1,
        };
        let mut p =
            FlightProjectile::launch(1, &def, 0, Some(10057), &desc, 0, &mut |_| 0).unwrap();
        p.owner_monster = 1;
        p.target_monster = 0;
        p.homing_speed = 100;
        p.engine = true;
        sim.combat.flight.flights.push(Box::new(p));

        let mut actions = None;
        sim.in_engine_stage(0, &mut actions, 0, |h, _| {
            h.world.rename_monster(0);
            Ok(())
        })
        .unwrap();
        let renamed_key = crate::engine_rng::unit_key(sim.engine.monsters[0].identifier);
        assert_eq!(sim.combat.flight.flights[0].target_monster, 0);
        assert_eq!(sim.combat.flight.flights[0].target, renamed_key);
        assert_eq!(sim.projectiles_in_flight()[0].target, renamed_key);

        sim.update_projectile_flight(7);
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        let vy_after_homing = sim.combat.flight.flights[0].object.vy;
        assert!(
            vy_after_homing > 0,
            "projectile should turn toward renamed monster"
        );

        sim.in_engine_stage(8, &mut actions, 0, |h, _| h.delete_monster())
            .unwrap();
        assert_eq!(sim.combat.flight.flights[0].target_monster, -1);
        assert_eq!(sim.combat.flight.flights[0].target, None);
        let vx_before = sim.combat.flight.flights[0].object.vx;
        let vy_before = sim.combat.flight.flights[0].object.vy;

        sim.update_projectile_flight(15);
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        assert_eq!(
            (
                sim.combat.flight.flights[0].object.vx,
                sim.combat.flight.flights[0].object.vy
            ),
            (vx_before, vy_before)
        );
    }

    #[test]
    fn dropped_flight_record_frees_its_object_index() {
        use crate::Simulation;
        use crate::projectiles::{
            FlightDefinition, FlightProjectile, FlightTerrain, LaunchDescriptor,
        };
        let mut sim = Simulation::new(1);
        let w = crate::collide::tests::world((5_000, 6_000), (9_000, 9_000));
        let mut shape = w.monsters[0].object.clone();
        shape.index = 77;
        sim.set_engine_world(w);
        sim.combat.flight.terrain = Some(FlightTerrain::flat(16, 16, 0));
        let proj =
            mandrake_tag::ProjectileDefinition::from_bytes(FourCC::new(*b"miss"), &vec![0u8; 256])
                .unwrap();
        let def = FlightDefinition::new(
            &proj,
            mandrake_tag::object::ObjectPhysics::default(),
            mandrake_tag::SequenceWorldBounds::default(),
        );
        let desc = LaunchDescriptor {
            flags: 0,
            position: [0, 0, 0],
            velocity: [0, 0, 0],
            facing: 0,
            elevation: 0,
            owner_object: -1,
        };
        let mut p = FlightProjectile::launch(1, &def, 0, None, &desc, 0, &mut |_| 0).unwrap();
        p.shape = Some(shape);
        sim.combat.flight.flights.push(Box::new(p));
        sim.update_projectile_flight(0);
        assert!(sim.engine.free_objects.contains(&77));
    }

    #[test]
    fn a_trail_that_detonates_at_creation_keeps_the_updating_records_index_taken() {
        use crate::projectiles::{FlightProjectile, FlightTerrain, LaunchDescriptor};

        const ALWAYS: [u8; 2] = [0xff; 2];
        let proj = |flags: u32, detonation: [u8; 4], trail: [u8; 4]| {
            let mut d = vec![0u8; 256];
            d[..4].copy_from_slice(&flags.to_be_bytes());
            for at in [0x04, 0x3c, 0x40, 0x5c, 0x60, 0x7c, 0x80] {
                d[at..at + 4].copy_from_slice(&[0xff; 4]);
            }
            d[0x10..0x14].copy_from_slice(&detonation);
            d[0x14..0x18].copy_from_slice(&trail);
            d[0x1a..0x1c].copy_from_slice(&9i16.to_be_bytes());
            d[0x1c..0x20].copy_from_slice(b"obj ");
            d[0x50..0x52].copy_from_slice(&100i16.to_be_bytes());
            d[0x68..0x6a].copy_from_slice(&(-1i16).to_be_bytes());
            d
        };
        let none = [0xff; 4];
        let mut group = vec![0u8; mandrake_tag::projectile::PROJECTILE_GROUP_DEFINITION_SIZE];
        group[0x04..0x06].copy_from_slice(&1i16.to_be_bytes());
        group[0x08..0x14].copy_from_slice(&[0xff; 12]);
        group[0x20..0x24].copy_from_slice(b"flam");
        group[0x28..0x2a].copy_from_slice(&1i16.to_be_bytes());
        group[0x34..0x36].copy_from_slice(&ALWAYS);
        group[0x38..0x3c].copy_from_slice(&none);
        let tags = |g: [u8; 4], id: FourCC| match (&g, &id.0) {
            (b"proj", b"pill") => Some(proj(0, none, *b"burs")),
            (b"proj", b"burs") => Some(proj(0x8000_0000, *b"burs", none)),
            (b"proj", b"flam") => Some(proj(0, none, none)),
            (b"prgr", b"burs") => Some(group.clone()),
            (b"obje", _) => Some(vec![0u8; 0x80]),
            _ => None,
        };

        let mut sim = crate::Simulation::new(1);
        let mut w = crate::collide::tests::world((2_000, 2_000), (4_000, 4_000));
        let pill = FourCC::new(*b"pill");
        w.catalog.add_projectile(&tags, &mut |_| None, pill);
        sim.set_engine_world(w);
        sim.combat.flight.terrain = Some(FlightTerrain::flat(160, 160, -1000));
        let def = std::sync::Arc::clone(&sim.engine.catalog.flights[&pill]);
        let desc = LaunchDescriptor {
            flags: 0,
            position: [10_000, 10_000, 500],
            velocity: [0; 3],
            facing: 0,
            elevation: 0,
            owner_object: -1,
        };
        let mut p = FlightProjectile::launch(1, &def, 0, None, &desc, 0, &mut |_| 0).unwrap();
        p.shape = Some(crate::engine_rng::EngineObject::new(77, pill));
        p.trail_counter = 1;
        p.trail_threshold = u16::MAX;
        sim.combat.flight.flights.push(Box::new(p));
        sim.update_projectile_flight(1);

        let mut records: Vec<_> = (sim.combat.flight.flights.iter())
            .map(|p| (p.index, p.definition.to_string()))
            .collect();
        records.sort();
        // 1 is the burst's, which is deleted after its group.
        assert_eq!(records, [(0, "pill".into()), (2, "flam".into())]);
    }

    #[test]
    fn refresh_collision_objects_cached_scenery_merge_matches_full_sort() {
        use crate::Simulation;
        use crate::flight::CollisionList;
        use crate::projectiles::{CollisionObject, kind};

        let mut sim = Simulation::new(1);
        let mut w = crate::collide::tests::world((2_000, 2_000), (4_000, 4_000));
        w.monsters[0].cell_link = 250;
        let sc_obj = |obj: i32, x: i32| CollisionObject {
            object: obj,
            unit: None,
            monster_index: None,
            kind: kind::SCENERY,
            x,
            y: 2_000,
            z: 0,
            radius: 100,
            bottom: 0,
            top: 200,
            flag_2000: false,
        };
        for (i, (obj, link)) in [(100, 100u64), (101, 300), (102, 200)]
            .into_iter()
            .enumerate()
        {
            let mut o = crate::engine_rng::EngineObject::new(obj, FourCC::new(*b"scen"));
            o.kind = 1;
            w.scenery.push(crate::engine_rng::EngineScenery {
                marker: i,
                identifier: i as i16 + 1,
                first_draw: 0,
                object: o,
                position: (1_000 + i as i32 * 512, 2_000),
                facing: 0,
                cell_link: link,
                deleted: false,
                scenery_flags: 0,
                projectile: None,
            });
            sim.combat
                .flight
                .scenery
                .push(sc_obj(obj, 1_000 + i as i32 * 512));
        }
        sim.set_engine_world(w);

        let mut cached = CollisionList::default();
        sim.refresh_collision_objects(&mut cached);
        assert_eq!(cached.sorted, sim.collision_objects());

        sim.engine.monsters[0].cell_link = 500;
        sim.refresh_collision_objects(&mut cached);
        assert_eq!(cached.sorted, sim.collision_objects());

        sim.combat.flight.scenery.retain(|c| c.object != 101);
        sim.refresh_collision_objects(&mut cached);
        assert_eq!(cached.sorted, sim.collision_objects());
    }

    #[test]
    fn renamed_unit_since_ignores_historical_renames_on_reused_identifier() {
        let mut w = crate::collide::tests::world((5_000, 6_000), (9_000, 9_000));
        w.monsters[0].identifier = 100;
        w.monsters[1].identifier = 200;
        w.rename_monster(0);
        w.rename_monster(0);
        w.monsters[0].identifier = 0;
        w.rename_monster(1);
        assert_eq!(w.monsters[1].identifier, i16::MIN);

        let before = w.renamed_monsters.len();
        assert_eq!(w.renamed_unit_since(before, 0x8000), 0x8000);

        w.rename_monster(1);
        assert_eq!(w.monsters[1].identifier, i16::MIN + 1);
        assert_eq!(w.renamed_unit_since(before, 0x8000), 0x8001);
    }

    #[test]
    fn non_lethal_hit_on_zero_vitality_living_monster_keeps_unit_health_positive() {
        use crate::Simulation;
        use crate::engine_damage::DamageInfo;
        use mandrake_math::{Fixed16, Vec3Fixed};

        let mut sim = Simulation::new(1);
        let mut w = crate::collide::tests::world((10_000, 10_000), (20_000, 10_000));
        w.monsters[0].identifier = i16::MIN;
        w.monsters[0].mode = 15;
        w.monsters[0].object.vitality = -1;
        w.monsters[0].object.max_vitality = 0x100;
        let mut u = crate::entities::UnitEntity::spawn_archetype(
            0x8000,
            FourCC::new(*b"warr"),
            0,
            Vec3Fixed::new(Fixed16::ZERO, Fixed16::ZERO, Fixed16::ZERO),
        );
        u.health = Fixed16::from_i32(1);
        u.max_health = Fixed16::from_i32(0x100);
        let mut mv = crate::collide::tests::mover((10_000, 10_000), (0, 0));
        mv.monster_index = Some(0);
        u.engine = Some(mv);
        sim.units.insert(0x8000, u);
        sim.set_engine_world(w);

        let damage = mandrake_tag::projectile::DamageDefinition::from_bytes(&[0u8; 16]).unwrap();
        let info = DamageInfo::new(crate::statistics::UnitRef(-1), -1, 0);
        let mut actions = None;
        sim.record_engine_hit_result(
            (1, 1),
            &mut actions,
            (0, 0x8000, -1),
            (0, FourCC::new(*b"test")),
            &damage,
            &info,
            None,
        )
        .unwrap();

        assert!(sim.units[&0x8000].health > Fixed16::ZERO);
        sim.lend_movers();
        assert!(sim.engine.movers[0].is_some());
        sim.return_movers();
    }

    #[test]
    fn engine_catalog_flight_definition_overrides_combat_definitions() {
        use crate::Simulation;
        use crate::projectiles::{
            FlightDefinition, FlightProjectile, FlightTerrain, LaunchDescriptor,
        };

        let tag = FourCC::new(*b"ovrd");
        let fallback_tag = FourCC::new(*b"flbk");
        let mut raw = vec![0u8; 256];
        raw[0x5a..0x5c].copy_from_slice(&64u16.to_be_bytes());
        let proj = mandrake_tag::ProjectileDefinition::from_bytes(tag, &raw).unwrap();
        let fallback_proj =
            mandrake_tag::ProjectileDefinition::from_bytes(fallback_tag, &raw).unwrap();

        let make_def = |t: FourCC, p: &mandrake_tag::ProjectileDefinition, gravity: i16, flags| {
            let physics = mandrake_tag::object::ObjectPhysics {
                gravity,
                terminal_velocity: -1000,
                ..Default::default()
            };
            let mut def =
                FlightDefinition::new(p, physics, mandrake_tag::SequenceWorldBounds::default());
            def.flags = flags;
            def.speed = 0x100;
            def.proj = Some(std::sync::Arc::new(p.clone()));
            def.tag = t;
            def
        };

        let engine_def = make_def(tag, &proj, -5, 2);
        let legacy_def = make_def(tag, &proj, -50, 0);
        let fallback_def = make_def(fallback_tag, &fallback_proj, -7, 0);

        let mut sim = Simulation::new(1);
        let mut w = crate::collide::tests::world((10_000, 20_000), (20_000, 20_000));
        w.monsters[0].identifier = 10057;
        w.monsters[1].identifier = 10058;
        w.catalog
            .flights
            .insert(tag, std::sync::Arc::new(engine_def.clone()));
        sim.set_engine_world(w);
        sim.combat.flight.terrain = Some(FlightTerrain::flat(64, 64, 0));
        sim.combat
            .definitions
            .flights
            .insert(tag, std::sync::Arc::new(legacy_def));
        sim.combat
            .definitions
            .flights
            .insert(fallback_tag, std::sync::Arc::new(fallback_def.clone()));

        let desc = LaunchDescriptor {
            flags: 0,
            position: [10_000, 10_000, 2000],
            velocity: [100, 0, 0],
            facing: 0,
            elevation: 0,
            owner_object: -1,
        };
        let mut p =
            FlightProjectile::launch(1, &engine_def, 0, Some(10057), &desc, 0, &mut |_| 0).unwrap();
        p.owner_monster = 1;
        p.target_monster = 0;
        p.homing_speed = 100;
        p.engine = true;
        sim.combat.flight.flights.push(Box::new(p));

        let mut fb =
            FlightProjectile::launch(2, &fallback_def, 0, None, &desc, 0, &mut |_| 0).unwrap();
        fb.index = 1;
        fb.engine = true;
        sim.combat.flight.flights.push(Box::new(fb));

        sim.update_projectile_flight(1);
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        assert_eq!(sim.combat.flight.flights[0].object.vz, -5);
        assert_eq!(sim.combat.flight.flights[1].object.vz, -7);

        sim.update_projectile_flight(7);
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
        assert_eq!(sim.combat.flight.flights[0].object.vz, -10);
        assert!(sim.combat.flight.flights[0].object.vy > 0);
        assert_eq!(sim.combat.flight.flights[1].object.vz, -14);
    }

    #[test]
    fn in_engine_stage_syncs_dormant_scenery_cells_and_prunes_deleted_units() {
        let mut sim = crate::Simulation::new(1);
        let mut w = crate::collide::tests::world((10_000, 20_000), (20_000, 20_000));
        w.monsters[0].identifier = 1001;
        w.monsters[1].identifier = 1002;
        sim.set_engine_world(w);
        for &(id, pos) in &[(1001u32, (10_000, 20_000)), (1002u32, (20_000, 20_000))] {
            sim.units.insert(
                id,
                crate::UnitEntity::new(
                    id,
                    FourCC::new(*b"test"),
                    0,
                    mandrake_math::Vec3Fixed::new(
                        mandrake_math::Fixed16::from_i32(pos.0 >> 9),
                        mandrake_math::Fixed16::ZERO,
                        mandrake_math::Fixed16::from_i32(pos.1 >> 9),
                    ),
                    mandrake_math::Fixed16::from_i32(10),
                    mandrake_math::Fixed16::from_i32(10),
                ),
            );
        }
        let mut dorm_obj = crate::engine_rng::EngineObject::new(500, FourCC::new(*b"test"));
        dorm_obj.identifier = 500;
        sim.combat.flight.dormant.push(super::DormantObject {
            definition: FourCC::new(*b"proj"),
            object: dorm_obj,
            position: [10_000, 20_000, 0],
            facing: 0,
            record_36: 0,
            flags_3d: 0,
            elevation: 0,
            cell_link: 1,
        });
        sim.combat
            .flight
            .scenery
            .push(crate::projectiles::CollisionObject {
                object: 600,
                unit: None,
                monster_index: None,
                kind: 1,
                x: 100,
                y: 200,
                z: 300,
                radius: 32,
                bottom: 0,
                top: 64,
                flag_2000: false,
            });
        sim.combat
            .flight
            .scenery
            .push(crate::projectiles::CollisionObject {
                object: 601,
                unit: None,
                monster_index: None,
                kind: 1,
                x: 10,
                y: 20,
                z: 30,
                radius: 32,
                bottom: 0,
                top: 64,
                flag_2000: false,
            });

        let mut actions = None;
        sim.in_engine_stage(5, &mut actions, 0, |h, _| {
            assert_eq!(h.world.dormant_objects.len(), 1);
            assert!(h.world.solid_elsewhere.is_empty());
            h.world.dormant_objects.clear();
            h.world.scenery_taken.push(600);
            h.world.scenery_moved.push((601, 111, 222, 333));
            h.world.cells_changed = true;
            h.monster = 1;
            h.delete_monster()
        })
        .unwrap();

        assert!(sim.combat.flight.dormant.is_empty());
        assert!(sim.combat.flight.scenery.iter().all(|c| c.object != 600));
        let moved = sim
            .combat
            .flight
            .scenery
            .iter()
            .find(|c| c.object == 601)
            .unwrap();
        assert_eq!((moved.x, moved.y, moved.z), (111, 222, 333));
        assert!(!sim.engine.cells_changed);
        assert!(sim.engine_terrain.is_some());
        assert!(sim.units.contains_key(&1001));
        assert!(!sim.units.contains_key(&1002));
    }

    #[test]
    fn single_target_detonation_on_projectile_object_accelerates_or_completes_cleanly() {
        use crate::projectiles::kind;

        let mut sim = crate::Simulation::new(1);
        let mut w = crate::collide::tests::world((10_000, 10_000), (20_000, 20_000));
        w.formation_globals.gameplay_version = 0x726;

        let coll = FourCC::new(*b"col0");
        let attacker_tag = FourCC::new(*b"attp");
        let victim_tag = FourCC::new(*b"vicp");
        let obje_tag = FourCC::new(*b"obje");

        w.collections.insert(
            coll,
            vec![mandrake_tag::SequenceHeader {
                flags: 0,
                number_of_views: 1,
                frames_per_view: 1,
                ticks_per_frame: 1,
                key_frame: 0,
                loop_frame: 0,
                field_24: 0,
                field_26: 0,
                world_bounds: mandrake_tag::SequenceWorldBounds {
                    half_width: 0x80,
                    top: 0x100,
                    bottom: 0,
                },
            }],
        );

        let mut attacker_raw = vec![0u8; 256];
        for off in [0x10, 0x14, 0x3c, 0x40, 0x5c, 0x60, 0x7c, 0x80, 0x90] {
            attacker_raw[off..off + 4].fill(0xff);
        }
        attacker_raw[0x04..0x08].copy_from_slice(&coll.0);
        attacker_raw[0x0a..0x0c].copy_from_slice(&(-1i16).to_be_bytes());
        attacker_raw[0x0c..0x0e].copy_from_slice(&(-1i16).to_be_bytes());
        attacker_raw[0x68..0x6a].copy_from_slice(&0i16.to_be_bytes());
        attacker_raw[0x6a..0x6c].copy_from_slice(&0u16.to_be_bytes());
        attacker_raw[0x6c..0x6e].copy_from_slice(&0x40i16.to_be_bytes());
        attacker_raw[0x6e..0x70].copy_from_slice(&0i16.to_be_bytes());
        attacker_raw[0x76..0x78].copy_from_slice(&0x1000i16.to_be_bytes());
        let attacker_def =
            mandrake_tag::ProjectileDefinition::from_bytes(attacker_tag, &attacker_raw).unwrap();
        let attacker_flight = crate::projectiles::FlightDefinition::new(
            &attacker_def,
            mandrake_tag::object::ObjectPhysics::default(),
            mandrake_tag::SequenceWorldBounds::default(),
        );
        w.catalog.insert_projectile(attacker_tag, attacker_def);
        w.catalog
            .flights
            .insert(attacker_tag, std::sync::Arc::new(attacker_flight.clone()));

        let mut victim_raw = vec![0u8; 256];
        for off in [0x10, 0x14, 0x3c, 0x40, 0x5c, 0x60, 0x7c, 0x80, 0x90] {
            victim_raw[off..off + 4].fill(0xff);
        }
        victim_raw[0x04..0x08].copy_from_slice(&coll.0);
        victim_raw[0x0a..0x0c].copy_from_slice(&(-1i16).to_be_bytes());
        victim_raw[0x0c..0x0e].copy_from_slice(&(-1i16).to_be_bytes());
        victim_raw[0x1c..0x20].copy_from_slice(&obje_tag.0);
        victim_raw[0x20..0x22].copy_from_slice(&0x0100i16.to_be_bytes());
        victim_raw[0x50..0x52].copy_from_slice(&30i16.to_be_bytes());
        victim_raw[0x68..0x6a].copy_from_slice(&(-1i16).to_be_bytes());
        let victim_def =
            mandrake_tag::ProjectileDefinition::from_bytes(victim_tag, &victim_raw).unwrap();
        let victim_flight = crate::projectiles::FlightDefinition::new(
            &victim_def,
            mandrake_tag::object::ObjectPhysics::default(),
            mandrake_tag::SequenceWorldBounds::default(),
        );
        w.catalog.insert_projectile(victim_tag, victim_def);
        w.catalog
            .flights
            .insert(victim_tag, std::sync::Arc::new(victim_flight.clone()));

        let mut obje_raw = vec![0u8; 64];
        obje_raw[0x08..0x0a].copy_from_slice(&0x100i16.to_be_bytes());
        obje_raw[0x0c..0x0e].copy_from_slice(&0x0100u16.to_be_bytes());
        w.catalog.objects.insert(
            obje_tag,
            mandrake_tag::object::ObjectDefinition::from_bytes(obje_tag, &obje_raw).unwrap(),
        );
        sim.set_engine_world(w);

        let make_flight = |id: u32,
                           index: i32,
                           def: &crate::projectiles::FlightDefinition,
                           obj_index: i32,
                           pos: [i32; 3]| {
            let desc = crate::projectiles::LaunchDescriptor {
                flags: 0,
                position: pos,
                velocity: [0, 0, 0],
                facing: 0,
                elevation: 0,
                owner_object: -1,
            };
            let mut f = crate::projectiles::FlightProjectile::launch(
                id,
                def,
                0,
                None,
                &desc,
                0,
                &mut |_| 0,
            )
            .unwrap();
            f.index = index;
            f.engine = true;
            let mut shape = crate::engine_rng::EngineObject::new(obj_index, coll);
            shape.kind = crate::projectiles::kind::PROJECTILE;
            shape.vitality = 0x100;
            shape.max_vitality = 0x100;
            f.shape = Some(shape);
            f
        };

        let target = make_flight(1, 0, &victim_flight, 300, [10_512, 10_000, 100]);
        sim.combat.flight.flights.push(Box::new(target));

        let mut hitter = make_flight(2, 1, &attacker_flight, 301, [10_000, 10_000, 100]);
        let keep = sim
            .detonate_record_hit(
                &mut hitter,
                false,
                true,
                None,
                Some((kind::PROJECTILE, 300)),
                1,
            )
            .unwrap();
        assert!(!keep);
        assert!(sim.combat.flight.flights[0].object.vx > 0);

        let mut dorm_obj = crate::engine_rng::EngineObject::new(302, coll);
        dorm_obj.kind = 4;
        dorm_obj.vitality = 0x100;
        dorm_obj.max_vitality = 0x100;
        sim.combat.flight.dormant.push(super::DormantObject {
            definition: victim_tag,
            object: dorm_obj,
            position: [10_512, 10_000, 100],
            facing: 0,
            record_36: 0,
            flags_3d: 0,
            elevation: 0,
            cell_link: 5,
        });
        let mut stale_hitter = make_flight(3, 2, &attacker_flight, 303, [10_000, 10_000, 100]);
        sim.detonate_record_hit(
            &mut stale_hitter,
            false,
            true,
            None,
            Some((kind::PROJECTILE, 302)),
            2,
        )
        .unwrap();
        assert!(sim.combat.flight.dormant.is_empty());

        let mut gone_hitter = make_flight(4, 3, &attacker_flight, 304, [10_000, 10_000, 100]);
        sim.detonate_record_hit(
            &mut gone_hitter,
            false,
            true,
            None,
            Some((kind::PROJECTILE, 999)),
            3,
        )
        .unwrap();

        let mut missing_target = make_flight(5, 4, &attacker_flight, 305, [10_000, 10_000, 100]);
        sim.detonate_record_hit(&mut missing_target, false, true, None, None, 4)
            .unwrap();
    }

    #[test]
    fn replace_record_reserves_index_across_creation_detonation() {
        let mut sim = crate::Simulation::new(1);
        let mut w = crate::engine_rng::EngineWorld::default();
        w.cells.width = 64;
        w.cells.height = 64;

        let coll = FourCC::new(*b"coll");
        let obje_tag = FourCC::new(*b"obje");
        let old_tag = FourCC::new(*b"pold");
        let mid_tag = FourCC::new(*b"pmid");
        let child_tag = FourCC::new(*b"pchd");
        let group_tag = FourCC::new(*b"gdet");

        let mut obje_raw = vec![0u8; 64];
        obje_raw[0x08..0x0a].copy_from_slice(&0x100i16.to_be_bytes());
        obje_raw[0x0c..0x0e].copy_from_slice(&0x0100u16.to_be_bytes());
        w.catalog.objects.insert(
            obje_tag,
            mandrake_tag::object::ObjectDefinition::from_bytes(obje_tag, &obje_raw).unwrap(),
        );

        let make_proj_raw = |flags: u32, next_5c: Option<FourCC>, det_group: Option<FourCC>| {
            let mut raw = vec![0u8; 256];
            for off in [0x10, 0x14, 0x3c, 0x40, 0x5c, 0x60, 0x7c, 0x80, 0x90] {
                raw[off..off + 4].fill(0xff);
            }
            raw[0x00..0x04].copy_from_slice(&flags.to_be_bytes());
            raw[0x04..0x08].copy_from_slice(&coll.0);
            raw[0x08..0x0a].copy_from_slice(&(-1i16).to_be_bytes());
            raw[0x0a..0x0c].copy_from_slice(&(-1i16).to_be_bytes());
            raw[0x0c..0x0e].copy_from_slice(&(-1i16).to_be_bytes());
            if let Some(g) = det_group {
                raw[0x10..0x14].copy_from_slice(&g.0);
            }
            raw[0x1c..0x20].copy_from_slice(&obje_tag.0);
            raw[0x20..0x22].copy_from_slice(&0x0100i16.to_be_bytes());
            raw[0x50..0x52].copy_from_slice(&30i16.to_be_bytes());
            if let Some(n) = next_5c {
                raw[0x5c..0x60].copy_from_slice(&n.0);
            }
            raw[0x68..0x6a].copy_from_slice(&(-1i16).to_be_bytes());
            raw
        };

        let insert_proj = |w: &mut crate::engine_rng::EngineWorld, tag: FourCC, raw: &[u8]| {
            let def = mandrake_tag::ProjectileDefinition::from_bytes(tag, raw).unwrap();
            let flight = crate::projectiles::FlightDefinition::new(
                &def,
                mandrake_tag::object::ObjectPhysics::default(),
                mandrake_tag::SequenceWorldBounds::default(),
            );
            w.catalog.insert_projectile(tag, def);
            w.catalog
                .flights
                .insert(tag, std::sync::Arc::new(flight.clone()));
            flight
        };

        let old_flight = insert_proj(&mut w, old_tag, &make_proj_raw(0, Some(mid_tag), None));
        insert_proj(
            &mut w,
            mid_tag,
            &make_proj_raw(0x8000_0000, None, Some(group_tag)),
        );
        insert_proj(&mut w, child_tag, &make_proj_raw(0, None, None));

        let mut grp_raw = vec![0u8; mandrake_tag::projectile::PROJECTILE_GROUP_DEFINITION_SIZE];
        grp_raw[0x04..0x06].copy_from_slice(&1i16.to_be_bytes());
        grp_raw[0x08..0x14].fill(0xff);
        grp_raw[0x20..0x24].copy_from_slice(&child_tag.0);
        grp_raw[0x28..0x2a].copy_from_slice(&1i16.to_be_bytes());
        grp_raw[0x34..0x36].copy_from_slice(&0xffffu16.to_be_bytes());
        grp_raw[0x38..0x3c].fill(0xff);
        let grp = mandrake_tag::ProjectileGroupDefinition::from_bytes(group_tag, &grp_raw).unwrap();
        w.catalog.groups.insert(group_tag, grp);

        sim.set_engine_world(w);

        let desc = crate::projectiles::LaunchDescriptor {
            flags: 0,
            position: [10_000, 10_000, 100],
            velocity: [0, 0, 0],
            facing: 0,
            elevation: 0,
            owner_object: -1,
        };
        let mut replaced = crate::projectiles::FlightProjectile::launch(
            1,
            &old_flight,
            0,
            None,
            &desc,
            0,
            &mut |_| 0,
        )
        .unwrap();
        replaced.index = 0;
        replaced.engine = true;
        let mut shape = crate::engine_rng::EngineObject::new(300, coll);
        shape.kind = crate::projectiles::kind::PROJECTILE;
        replaced.shape = Some(shape);

        sim.replace_record(&replaced, 1).unwrap();

        assert!(sim.engine.reserved_records.is_empty());
        assert_eq!(sim.combat.flight.flights.len(), 1);
        assert_eq!(sim.combat.flight.flights[0].definition, child_tag);
        assert_ne!(sim.combat.flight.flights[0].index, replaced.index);
    }

    #[test]
    fn resolve_detonation_hit_finds_non_collidable_monster_and_scenery() {
        let mut sim = crate::Simulation::new(1);
        let mut w = crate::engine_rng::EngineWorld::default();
        let coll = FourCC::new(*b"coll");

        let mut monster_obj = crate::engine_rng::EngineObject::new(50, coll);
        monster_obj.kind = crate::projectiles::kind::MONSTER;
        monster_obj.flags = 0;
        w.monsters.push(crate::engine_rng::EngineMonster {
            index: 0,
            identifier: 7,
            first_draw: 0,
            definition: 0,
            object: monster_obj,
            mode: 0,
            anim_state: 0,
            speed: 0,
            position: (10_000, 10_000),
            flags: 0,
            flags_8: 0,
            neighbours: 0,
            impassable: 0,
            ambient: None,
            unmodelled: None,
            mirrored: false,
            team: 0,
            owner: 0,
            facing: 0,
            formation: Default::default(),
            cell_link: 0,
            flying_height: 0,
        });

        let mut scenery_obj = crate::engine_rng::EngineObject::new(60, coll);
        scenery_obj.kind = crate::projectiles::kind::SCENERY;
        w.scenery.push(crate::engine_rng::EngineScenery {
            marker: 0,
            identifier: 1,
            first_draw: 0,
            object: scenery_obj,
            position: (11_000, 11_000),
            facing: 0,
            scenery_flags: 0,
            projectile: None,
            cell_link: 1,
            deleted: false,
        });
        sim.engine = w;

        let empty = super::CollisionList::default();
        assert_eq!(
            sim.resolve_detonation_hit(&empty, Some(crate::projectiles::DetonationHit::Object(50))),
            (true, Some(7), None)
        );
        assert_eq!(
            sim.resolve_detonation_hit(&empty, Some(crate::projectiles::DetonationHit::Object(60))),
            (true, None, Some((crate::projectiles::kind::SCENERY, 60)))
        );
        assert_eq!(
            sim.resolve_detonation_hit(
                &empty,
                Some(crate::projectiles::DetonationHit::Object(999)),
            ),
            (false, None, None)
        );
    }

    #[test]
    fn detonate_on_object_group_uses_hit_scenery_midpoint_and_shading() {
        let mut sim = crate::Simulation::new(1);
        let mut w = crate::engine_rng::EngineWorld::default();
        w.cells.width = 64;
        w.cells.height = 64;

        let coll = FourCC::new(*b"coll");
        let obje_tag = FourCC::new(*b"obje");
        let hitter_tag = FourCC::new(*b"phit");
        let child_tag = FourCC::new(*b"pchd");
        let group_tag = FourCC::new(*b"gimp");

        let mut obje_raw = vec![0u8; 64];
        obje_raw[0x08..0x0a].copy_from_slice(&0x100i16.to_be_bytes());
        obje_raw[0x0c..0x0e].copy_from_slice(&0x0100u16.to_be_bytes());
        w.catalog.objects.insert(
            obje_tag,
            mandrake_tag::object::ObjectDefinition::from_bytes(obje_tag, &obje_raw).unwrap(),
        );

        let make_proj_raw = |flags: u32| {
            let mut raw = vec![0u8; 256];
            for off in [0x10, 0x14, 0x3c, 0x40, 0x5c, 0x60, 0x7c, 0x80, 0x90] {
                raw[off..off + 4].fill(0xff);
            }
            raw[0x00..0x04].copy_from_slice(&flags.to_be_bytes());
            raw[0x04..0x08].copy_from_slice(&coll.0);
            raw[0x08..0x0a].copy_from_slice(&(-1i16).to_be_bytes());
            raw[0x0a..0x0c].copy_from_slice(&(-1i16).to_be_bytes());
            raw[0x0c..0x0e].copy_from_slice(&(-1i16).to_be_bytes());
            raw[0x1c..0x20].copy_from_slice(&obje_tag.0);
            raw[0x20..0x22].copy_from_slice(&0x0100i16.to_be_bytes());
            raw[0x50..0x52].copy_from_slice(&30i16.to_be_bytes());
            raw[0x68..0x6a].copy_from_slice(&(-1i16).to_be_bytes());
            raw
        };

        let insert_proj = |w: &mut crate::engine_rng::EngineWorld, tag: FourCC, raw: &[u8]| {
            let def = mandrake_tag::ProjectileDefinition::from_bytes(tag, raw).unwrap();
            let flight = crate::projectiles::FlightDefinition::new(
                &def,
                mandrake_tag::object::ObjectPhysics::default(),
                mandrake_tag::SequenceWorldBounds::default(),
            );
            w.catalog.insert_projectile(tag, def);
            w.catalog
                .flights
                .insert(tag, std::sync::Arc::new(flight.clone()));
            flight
        };

        let hitter_flight = insert_proj(&mut w, hitter_tag, &make_proj_raw(0));
        insert_proj(&mut w, child_tag, &make_proj_raw(1));

        let mut grp_raw = vec![0u8; mandrake_tag::projectile::PROJECTILE_GROUP_DEFINITION_SIZE];
        grp_raw[0x04..0x06].copy_from_slice(&1i16.to_be_bytes());
        grp_raw[0x08..0x14].fill(0xff);
        grp_raw[0x20..0x24].copy_from_slice(&child_tag.0);
        grp_raw[0x28..0x2a].copy_from_slice(&1i16.to_be_bytes());
        grp_raw[0x34..0x36].copy_from_slice(&0xffffu16.to_be_bytes());
        grp_raw[0x38..0x3c].fill(0xff);
        w.catalog.groups.insert(
            group_tag,
            mandrake_tag::ProjectileGroupDefinition::from_bytes(group_tag, &grp_raw).unwrap(),
        );

        let header = mandrake_tag::SequenceHeader {
            flags: 0,
            number_of_views: 1,
            frames_per_view: 1,
            ticks_per_frame: 1,
            key_frame: 0,
            loop_frame: 0,
            field_24: 0,
            field_26: 0,
            world_bounds: mandrake_tag::SequenceWorldBounds {
                half_width: 64,
                bottom: -40,
                top: 120,
            },
        };
        w.collections.insert(coll, vec![header]);

        let mut scenery_obj = crate::engine_rng::EngineObject::new(60, coll);
        scenery_obj.kind = crate::projectiles::kind::SCENERY;
        scenery_obj.sequence = 0;
        scenery_obj.scale = 0x100;
        scenery_obj.z = 200;
        scenery_obj.permutation = 5;
        w.scenery.push(crate::engine_rng::EngineScenery {
            marker: 0,
            identifier: 1,
            first_draw: 0,
            object: scenery_obj,
            position: (12_000, 14_000),
            facing: 0,
            scenery_flags: 0,
            projectile: None,
            cell_link: 1,
            deleted: false,
        });
        sim.engine = w;

        let desc = crate::projectiles::LaunchDescriptor {
            flags: 0,
            position: [10_000, 10_000, 100],
            velocity: [0, 0, 0],
            facing: 0,
            elevation: 0,
            owner_object: -1,
        };
        let mut hitter = crate::projectiles::FlightProjectile::launch(
            1,
            &hitter_flight,
            0,
            None,
            &desc,
            0,
            &mut |_| 0,
        )
        .unwrap();
        hitter.index = 0;
        hitter.engine = true;
        let mut shape = crate::engine_rng::EngineObject::new(300, coll);
        shape.kind = crate::projectiles::kind::PROJECTILE;
        shape.permutation = 1;
        hitter.shape = Some(shape);

        let proj = super::DetonateProjectile {
            flags: 0,
            raw_damage_flags: 0,
            collection: Some(coll),
            stain_sequence: -1,
            damage: mandrake_tag::projectile::DamageDefinition::from_bytes(&[0u8; 20]).unwrap(),
            detonation_group: None,
            group_scale: 0x100,
            impact_frequency: 0,
        };

        sim.detonate_on_object_group(&mut hitter, proj, 60, Some(Some(group_tag)), true, 1)
            .unwrap();
        assert_eq!(sim.combat.flight.flights.len(), 1);
        let child = &sim.combat.flight.flights[0];
        let expected_live = crate::projectile_groups::line_segment_to_vector(
            [10_000, 10_000, 100],
            [12_000, 14_000, 240],
            0x100,
        );
        assert_eq!(
            [child.object.vx, child.object.vy, child.object.vz],
            expected_live
        );
        assert_eq!(child.shape.as_ref().unwrap().permutation, 5);

        sim.combat.flight.flights.clear();
        sim.engine.scenery[0].deleted = true;
        sim.detonate_on_object_group(&mut hitter, proj, 60, Some(Some(group_tag)), true, 2)
            .unwrap();
        assert_eq!(sim.combat.flight.flights.len(), 1);
        let child = &sim.combat.flight.flights[0];
        let expected_dead = crate::projectile_groups::line_segment_to_vector(
            [10_000, 10_000, 100],
            [0, 0, 0],
            0x100,
        );
        assert_eq!(
            [child.object.vx, child.object.vy, child.object.vz],
            expected_dead
        );
        assert_eq!(child.shape.as_ref().unwrap().permutation, 0);
    }
}

use mandrake_common::game_options;
use std::collections::{BTreeMap, HashMap};

use mandrake_common::FourCC;
use mandrake_math::BungieRng;
use mandrake_tag::{
    CollectionReference, MarkerEntry, MeshMapActions, MeshTag, SequenceHeader, get_sequence,
    sequence_headers,
};

use crate::draw_site;
use crate::engine_move::{EngineMover, ModeHooks, ModeState, MoveMode};
use crate::map_actions::{AmbientData, MapActionContext, MapActions, MovementOrder};
use crate::passability::{MeshCells, SharedMeshCells, SharedVec};

mod hooks;
mod map_load;

pub(crate) use hooks::*;
pub use map_load::*;
mod commands;
mod markers;
mod objects;
mod spatial;
mod tick;

pub use commands::{RetreatSource, angular_difference, monsters_are_allied, point_of_retreat};
pub use markers::MarkerCreation;
use markers::*;
pub(crate) use objects::set_object_shape_header;
pub use objects::{
    AnimSounds, EngineObject, animate_object, equalize_collection_for_palette,
    equalize_monster_sequences, equalize_sequence_collision_rectangles, set_object_shape,
};
pub use spatial::SceneryIndex;
pub(crate) use spatial::{MonsterIndex, SceneryCells};
#[cfg(test)]
use tick::{IdleSequences, idle_handler};

pub const GAMEPLAY_VERSION_1_8_3: i32 = crate::gameplay::GAMEPLAY_1_8_3;

pub const MONSTER_CAPACITY: usize = 400;

thread_local! {
    pub static DRAW_LOG: std::cell::RefCell<Option<Vec<(u32, u32)>>> =
        const { std::cell::RefCell::new(None) };
}

fn walking_state(mode: u8, flags_8: u32) -> ModeState {
    match mode {
        5 if flags_8 & 0x400 != 0 => ModeState::Value(0x13),
        4 => ModeState::Keep,
        _ => ModeState::Zero,
    }
}

pub(crate) fn log_draw(site: u32, state: u32) {
    DRAW_LOG.with(|l| {
        if let Some(v) = l.borrow_mut().as_mut() {
            v.push((site, state));
        }
    });
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct SiteCounts {
    counts: BTreeMap<u32, u64>,
    total: u64,
}

impl std::fmt::Debug for SiteCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SiteCounts").field(&self.counts).finish()
    }
}

impl FromIterator<(u32, u64)> for SiteCounts {
    fn from_iter<I: IntoIterator<Item = (u32, u64)>>(iter: I) -> Self {
        let mut s = Self::default();
        for (site, n) in iter {
            s.add(site, n);
        }
        s
    }
}

impl SiteCounts {
    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn add(&mut self, site: u32, n: u64) {
        *self.counts.entry(site).or_insert(0) += n;
        self.total += n;
    }

    pub fn get(&self, site: u32) -> u64 {
        self.counts.get(&site).copied().unwrap_or(0)
    }

    pub fn counts(&self) -> &BTreeMap<u32, u64> {
        &self.counts
    }

    pub fn at(&self, sites: &[u32]) -> u64 {
        sites.iter().map(|&s| self.get(s)).sum()
    }
}

pub struct EngineRng<'a> {
    pub rng: &'a mut BungieRng,
    pub sites: &'a mut SiteCounts,
}

impl EngineRng<'_> {
    pub fn draw(&mut self, site: u32) -> u16 {
        self.sites.add(site, 1);
        log_draw(site, self.rng.state);
        self.rng.next_u16()
    }

    pub fn draw_mod(&mut self, site: u32, n: i32) -> Result<i32, Unmodelled> {
        if n == 0 {
            return Err(Unmodelled::new(site, "division by zero in the engine"));
        }
        Ok(i32::from(self.draw(site)) % n)
    }
}

pub type Unmodelled = mandrake_common::Stop;

pub trait TagSource {
    fn tag(&self, group: [u8; 4], id: FourCC) -> Option<Vec<u8>>;
}

impl<F: Fn([u8; 4], FourCC) -> Option<Vec<u8>>> TagSource for F {
    fn tag(&self, group: [u8; 4], id: FourCC) -> Option<Vec<u8>> {
        self(group, id)
    }
}

pub(crate) fn be_i16(d: &[u8], o: usize) -> i16 {
    i16::from_be_bytes([d[o], d[o + 1]])
}
fn be_u16(d: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([d[o], d[o + 1]])
}
pub(crate) fn be_i32(d: &[u8], o: usize) -> i32 {
    i32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn fourcc(d: &[u8], o: usize) -> FourCC {
    FourCC::new([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
pub(crate) fn tag_ref(d: &[u8], o: usize) -> Option<FourCC> {
    let v = be_i32(d, o);
    (v != 0 && v != -1).then(|| fourcc(d, o))
}

pub(crate) fn resolved_mons_group(
    mons: &[u8],
    catalog: &crate::projectile_groups::ProjectileCatalog,
) -> Option<FourCC> {
    tag_ref(mons, 0x204).filter(|g| catalog.groups.contains_key(g))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonsterDefinition {
    pub tag: FourCC,
    pub flags: u32,
    pub idle_sequence: i16,
    pub idle_sequence_1c: i16,
    pub idle_sequence_1e: i16,
    pub idle_sequence_20: i16,
    pub walk_sequence: i16,
    pub blocked_sequence: i16,
    pub turn_sequence: i16,
    pub sequence_22: i16,
    pub sequence_2a: i16,
    pub field_1b6: i16,
    pub field_199: u8,
    pub spatial_group_strength: i16,
    pub spatial_group_range: i16,
    pub object_vitality: i16,
    pub held_vitality_multiplier: i16,
    pub field_74: i16,
    pub field_76: i16,
    pub speed: i16,
    pub creation_draw_threshold: u16,
    pub object: FourCC,
    pub map_action: Option<FourCC>,
    pub inventory: Option<FourCC>,
    pub local_projectile_group: Option<FourCC>,
    pub pathfinding_radius: i16,
    pub field_82: i16,
    pub field_1b5: u8,
    pub object_flags: u32,
    pub object_modifiers: [i16; 9],
    pub object_threshold: i16,
    pub ai: crate::attack_ai::AiDefinition,
    pub name_counter: i16,
    pub name_count: i16,
}

impl MonsterDefinition {
    pub fn from_bytes(tag: FourCC, m: &[u8]) -> Result<Self, String> {
        if m.len() < 0x224 {
            return Err(format!("mons {tag} too short ({} bytes)", m.len()));
        }
        Ok(Self {
            tag,
            flags: be_i32(m, 0) as u32,
            idle_sequence: be_i16(m, 0x08),
            idle_sequence_1c: be_i16(m, 0x1c),
            idle_sequence_1e: be_i16(m, 0x1e),
            idle_sequence_20: be_i16(m, 0x20),
            walk_sequence: be_i16(m, 0x0a),
            blocked_sequence: be_i16(m, 0x0e),
            turn_sequence: be_i16(m, 0x10),
            sequence_22: be_i16(m, 0x22),
            sequence_2a: be_i16(m, 0x2a),
            field_1b6: be_i16(m, 0x1b6),
            field_199: m[0x199],
            spatial_group_strength: be_i16(m, 0x1f2),
            spatial_group_range: be_i16(m, 0x1f4),
            object_vitality: 0,
            held_vitality_multiplier: be_i16(m, 0x72),
            field_74: be_i16(m, 0x74),
            field_76: be_i16(m, 0x76),
            speed: be_i16(m, 0x7e),
            creation_draw_threshold: be_u16(m, 0x80),
            object: fourcc(m, 0x84),
            map_action: tag_ref(m, 0x18c),
            inventory: tag_ref(m, 0x220),
            local_projectile_group: tag_ref(m, 0x208),
            pathfinding_radius: be_i16(m, 0x5a),
            field_82: be_i16(m, 0x82),
            field_1b5: m[0x1b5],
            object_flags: 0,
            object_modifiers: [0; 9],
            object_threshold: 0,
            ai: crate::attack_ai::AiDefinition::from_tags(tag, m, Vec::new())?,
            name_counter: -1,
            name_count: 0,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineMonster {
    pub index: usize,
    pub identifier: i16,
    pub first_draw: u64,
    pub definition: usize,
    pub object: EngineObject,
    pub mode: u8,
    pub anim_state: u8,
    pub speed: i16,
    pub position: (i32, i32),
    pub flags: u32,
    pub flags_8: u32,
    pub neighbours: u8,
    pub impassable: u16,
    pub ambient: Option<AmbientData>,
    pub unmodelled: Option<String>,
    pub mirrored: bool,
    pub team: i16,
    pub owner: i16,
    pub facing: u16,
    pub formation: MonsterFormation,
    pub cell_link: u64,
    pub flying_height: i16,
}

pub fn unit_key(identifier: i16) -> Option<u32> {
    (identifier != 0).then(|| u32::from(identifier as u16))
}

impl EngineMonster {
    pub fn unit_key(&self) -> Option<u32> {
        unit_key(self.identifier)
    }

    pub fn has_velocity(&self) -> bool {
        self.object.velocity != [0; 3]
    }

    pub fn record_flags(&mut self) -> crate::engine_move::RecordFlags<'_> {
        crate::engine_move::RecordFlags {
            flags: &mut self.flags,
            flags_8: &mut self.flags_8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MonsterFormation {
    pub identifier: i16,
    pub slot: i16,
    pub formation: i16,
    pub facing: u16,
    pub preferred: i16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineScenery {
    pub marker: usize,
    pub identifier: i16,
    pub first_draw: u64,
    pub object: EngineObject,
    pub position: (i32, i32),
    pub facing: u16,
    pub scenery_flags: u32,
    pub projectile: Option<FourCC>,
    pub cell_link: u64,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineProjectile {
    pub marker: usize,
    pub identifier: i16,
    pub definition: FourCC,
    pub first_draw: u64,
    pub object: EngineObject,
    pub position: (i32, i32),
    pub charge_time: i16,
    pub facing: u16,
    pub elevation: u16,
    pub cell_link: u64,
}

pub fn celebration_runs(r: u16) -> u8 {
    (30 + ((u32::from(r) * 5) >> 14)) as u8
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FadeRecord {
    pub index: i32,
    pub host: usize,
    pub object: EngineObject,
    pub position: (i32, i32),
    pub facing: u16,
    pub cell_link: u64,
    pub countdown: u16,
    pub group: Option<FourCC>,
    pub monster: Option<usize>,
}

impl FadeRecord {
    pub const NO_HOST: usize = usize::MAX;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkerPlace {
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub yaw: i16,
    pub pitch: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactUnitInfo {
    pub mons: FourCC,
    pub core: FourCC,
    pub collection: FourCC,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MorphedUnitState {
    pub unit: FourCC,
    pub original_core: Option<FourCC>,
    pub original_collection: FourCC,
    pub original_permutation: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonsterLocation {
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub facing: u16,
}

#[derive(Debug, Clone, Default)]
pub struct EngineWorld {
    pub path_log: Option<Vec<PathCall>>,
    pub game_options: u32,
    pub game: crate::game_state::GameState,
    pub alliances: crate::ally::Alliances,
    pub alliance_changes: Vec<crate::ally::AllianceChange>,
    pub statistics: crate::statistics::Statistics,
    pub monster_initializers: crate::veterans::MonsterInitializers,
    pub statistics_stop: Option<Unmodelled>,
    pub setup_options: u32,
    pub flag_data: crate::flags::FlagData,
    pub collections: crate::entities::TagIdMap<Vec<SequenceHeader>>,
    pub key_points: crate::entities::TagIdMap<Vec<Vec<[i16; 3]>>>,
    pub equalized: crate::entities::TagIdMap<(FourCC, i16)>,
    pub collection_table0_cores: crate::entities::TagIdMap<FourCC>,
    pub collection_table0_raw: std::collections::HashSet<FourCC>,
    pub monster_definitions: Vec<MonsterDefinition>,
    pub monsters: Vec<EngineMonster>,
    pub scenery: Vec<EngineScenery>,
    pub scenery_index: SceneryIndex,
    pub(crate) monster_index: MonsterIndex,
    pub projectiles: Vec<EngineProjectile>,
    pub difficulty: i16,
    pub game_type: i16,
    pub mesh_cells: (i32, i32),
    pub cells: SharedMeshCells,
    pub models: Vec<crate::models::WorldModel>,
    pub model_datums: u16,
    pub model_effects: crate::model_effects::ModelEffects,
    pub geometry_surfaces: crate::entities::TagIdMap<Vec<crate::models::SurfaceMaterial>>,
    pub model_animations: crate::model_animations::ModelAnimations,
    pub cells_changed: bool,
    pub connectors: Vec<crate::connectors::Connector>,
    pub impassability_updates: Vec<usize>,
    pub map_actions: Option<MapActions>,
    pub monster_map_actions: BTreeMap<usize, usize>,
    pub pending_map_actions: Vec<crate::map_actions::PendingMonsterAction>,
    pub pending_deleted_map_actions: Vec<usize>,
    pub pending_orders: Vec<MovementOrder>,
    pub(crate) pending_order_sources: Vec<(usize, i16)>,
    pub attack_queue: crate::map_attacks::AttackQueue,
    pub pending_attacks: Vec<crate::map_attacks::AttackOrder>,
    pub target_log: Option<Vec<(usize, u32, i16)>>,
    pub fire_timer: Option<i32>,
    pub fire: crate::fire::FireState,
    pub wind: Option<EngineWind>,
    pub particles: Option<crate::particles::ParticleSystem>,
    pub monster_draws: Vec<(usize, u64)>,
    next_object: i32,
    monster_datums: u16,
    object_datums: u16,
    pub cell_links: u64,
    copy_links: u64,
    pub formation_counter: FormationCounter,
    pub formation_definition: crate::formations::FormationDefinition,
    pub player_formations: Vec<(i16, crate::formations::FormationDefinition)>,
    pub formation_globals: crate::formations::FormationGlobals,
    pub spatial_groups: Vec<crate::spatial_groups::SpatialGroup>,
    pub players: crate::players::Players,
    pub unit_rows: BTreeMap<(u32, i16), UnitRow>,
    pub artifact_units: crate::entities::TagIdMap<ArtifactUnitInfo>,
    pub morphed_units: BTreeMap<usize, MorphedUnitState>,
    pub ambient_local_groups: BTreeMap<usize, FourCC>,
    pub local_player: i16,
    pub mode: i16,
    pub local_selection: Vec<i16>,
    pub replay: Option<ReplayGame>,
    pub mons_postprocess: crate::mons_postprocess::MonsPostprocess,
    pub heights: SharedVec<(i16, i16)>,
    pub media: mandrake_tag::mesh::MediaCoverage,
    pub mesh_flags: u32,
    pub mesh_ceiling: i16,
    pub media_splash: Option<Option<FourCC>>,
    pub catalog: crate::projectile_groups::ProjectileCatalog,
    pub extra_projectile_definitions: Vec<FourCC>,
    pub mesh_effects: Vec<Option<crate::mesh_effects::MeshEffectDatum>>,
    pub projectile_records:
        crate::record_list::RecordList<Box<crate::projectiles::FlightProjectile>>,
    pub dormant_objects: Vec<crate::flight::DormantObject>,
    pub explosions: Vec<crate::explosions::Explosion>,
    pub scenery_damage: BTreeMap<i32, crate::explosions::SceneryDamage>,
    pub(crate) detonate_depth: u32,
    pub(crate) detonate_overflow: bool,
    pub(crate) area_scans: u32,
    pub(crate) relinked: Vec<(i32, u64)>,
    pub(crate) current_time: i32,
    pub(crate) solid_elsewhere: Vec<(u64, crate::pathfinding::ObjectView)>,
    pub fade_records: crate::record_list::RecordList<FadeRecord>,
    pub lightning: crate::lightning::LightningData,
    pub reserved_records: crate::record_list::RecordList<i32>,
    pub(crate) died_monsters_during_reserved: Vec<i16>,
    pub(crate) updating_record_depth: u32,
    pub unit_markers: Vec<crate::geometry_filter::UnitMarker>,
    pub sound_sources: Vec<crate::lightning_action::SoundSource>,
    pub launched_groups: Vec<(crate::projectile_groups::GroupDescriptor, i16)>,
    pub scenery_taken: Vec<i32>,
    pub scenery_moved: Vec<(i32, i32, i32, i32)>,
    pub group_events: Vec<crate::CombatEvent>,
    pub free_objects: std::collections::BTreeSet<i32>,
    pub object_history: crate::flight::ObjectHistoryMap,
    pub combat: Vec<crate::attack_ai::MonsterCombat>,
    pub movers: Vec<Option<EngineMover>>,
    pub(crate) active_mover_monster: Option<usize>,
    pub marker_creation: Option<std::sync::Arc<MarkerCreation>>,
    pub monster_def_index: crate::entities::TagIdMap<usize>,
    pub shown_monsters: Vec<usize>,
    pub(crate) recreated_monsters: Vec<usize>,
    pub(crate) next_creation_seq: u64,
    pub(crate) monster_creation_seq: Vec<u64>,
    pub marker_unplaced: BTreeMap<i16, bool>,
    pub marker_owners: BTreeMap<i16, i16>,
    pub marker_places: BTreeMap<i16, MarkerPlace>,
    pub renamed_monsters: Vec<(i16, i16)>,
    pub(crate) renames_applied: usize,
    pub ingame_fade: IngameFade,
}

impl EngineWorld {
    pub fn clone_for_checkpoint(&self) -> Self {
        Self {
            path_log: self.path_log.clone(),
            game_options: self.game_options,
            game: self.game.clone(),
            alliances: self.alliances,
            alliance_changes: self.alliance_changes.clone(),
            statistics: self.statistics.clone(),
            monster_initializers: self.monster_initializers.clone(),
            statistics_stop: self.statistics_stop.clone(),
            setup_options: self.setup_options,
            flag_data: self.flag_data.clone(),
            collections: Default::default(),
            key_points: Default::default(),
            equalized: self.equalized.clone(),
            collection_table0_cores: self.collection_table0_cores.clone(),
            collection_table0_raw: self.collection_table0_raw.clone(),
            monster_definitions: self.monster_definitions.clone(),
            monsters: self.monsters.clone(),
            scenery: self.scenery.clone(),
            scenery_index: self.scenery_index.clone(),
            monster_index: self.monster_index.clone(),
            projectiles: self.projectiles.clone(),
            difficulty: self.difficulty,
            game_type: self.game_type,
            mesh_cells: self.mesh_cells,
            cells: self.cells.clone(),
            models: self.models.clone(),
            model_datums: self.model_datums,
            model_effects: self.model_effects.clone(),
            geometry_surfaces: self.geometry_surfaces.clone(),
            model_animations: self.model_animations.clone(),
            cells_changed: self.cells_changed,
            connectors: self.connectors.clone(),
            impassability_updates: self.impassability_updates.clone(),
            map_actions: self.map_actions.clone(),
            monster_map_actions: self.monster_map_actions.clone(),
            pending_map_actions: self.pending_map_actions.clone(),
            pending_deleted_map_actions: self.pending_deleted_map_actions.clone(),
            pending_orders: self.pending_orders.clone(),
            pending_order_sources: self.pending_order_sources.clone(),
            attack_queue: self.attack_queue.clone(),
            pending_attacks: self.pending_attacks.clone(),
            target_log: self.target_log.clone(),
            fire_timer: self.fire_timer,
            fire: self.fire.clone(),
            wind: self.wind.clone(),
            particles: self.particles.clone(),
            monster_draws: self.monster_draws.clone(),
            next_object: self.next_object,
            monster_datums: self.monster_datums,
            object_datums: self.object_datums,
            cell_links: self.cell_links,
            copy_links: self.copy_links,
            formation_counter: self.formation_counter,
            formation_definition: self.formation_definition,
            player_formations: self.player_formations.clone(),
            formation_globals: self.formation_globals,
            spatial_groups: self.spatial_groups.clone(),
            players: self.players.clone(),
            unit_rows: self.unit_rows.clone(),
            artifact_units: self.artifact_units.clone(),
            morphed_units: self.morphed_units.clone(),
            ambient_local_groups: self.ambient_local_groups.clone(),
            local_player: self.local_player,
            mode: self.mode,
            local_selection: self.local_selection.clone(),
            replay: self.replay,
            mons_postprocess: self.mons_postprocess,
            heights: self.heights.clone(),
            media: Default::default(),
            mesh_flags: self.mesh_flags,
            mesh_ceiling: self.mesh_ceiling,
            media_splash: self.media_splash,
            catalog: Default::default(),
            extra_projectile_definitions: self.extra_projectile_definitions.clone(),
            mesh_effects: self.mesh_effects.clone(),
            projectile_records: self.projectile_records.clone(),
            dormant_objects: self.dormant_objects.clone(),
            explosions: self.explosions.clone(),
            scenery_damage: self.scenery_damage.clone(),
            detonate_depth: self.detonate_depth,
            detonate_overflow: self.detonate_overflow,
            area_scans: self.area_scans,
            relinked: self.relinked.clone(),
            current_time: self.current_time,
            solid_elsewhere: self.solid_elsewhere.clone(),
            fade_records: self.fade_records.clone(),
            lightning: self.lightning.clone(),
            reserved_records: self.reserved_records.clone(),
            died_monsters_during_reserved: self.died_monsters_during_reserved.clone(),
            updating_record_depth: self.updating_record_depth,
            unit_markers: self.unit_markers.clone(),
            sound_sources: self.sound_sources.clone(),
            launched_groups: self.launched_groups.clone(),
            scenery_taken: self.scenery_taken.clone(),
            scenery_moved: self.scenery_moved.clone(),
            group_events: self.group_events.clone(),
            free_objects: self.free_objects.clone(),
            object_history: self.object_history.clone(),
            combat: self.combat.clone(),
            movers: self.movers.clone(),
            active_mover_monster: None,
            marker_creation: self.marker_creation.clone(),
            monster_def_index: self.monster_def_index.clone(),
            shown_monsters: self.shown_monsters.clone(),
            recreated_monsters: self.recreated_monsters.clone(),
            next_creation_seq: self.next_creation_seq,
            monster_creation_seq: self.monster_creation_seq.clone(),
            marker_unplaced: self.marker_unplaced.clone(),
            marker_owners: self.marker_owners.clone(),
            marker_places: self.marker_places.clone(),
            renamed_monsters: self.renamed_monsters.clone(),
            renames_applied: self.renames_applied,
            ingame_fade: self.ingame_fade,
        }
    }

    pub fn next_creation_seq(&self) -> u64 {
        self.next_creation_seq
    }

    pub(crate) fn restore_map_actions(&mut self, actions: Option<MapActions>) {
        if let Some(mut a) = actions {
            a.drain_pending_deletions(&mut self.pending_deleted_map_actions);
            self.map_actions = Some(a);
        } else if let Some(a) = self.map_actions.as_mut() {
            a.drain_pending_deletions(&mut self.pending_deleted_map_actions);
        }
    }

    pub fn monster_creation_seq(&self, index: usize) -> u64 {
        self.monster_creation_seq.get(index).copied().unwrap_or(0)
    }

    pub(crate) fn bump_monster_creation_seq(&mut self, index: usize) -> u64 {
        self.next_creation_seq = self.next_creation_seq.wrapping_add(1);
        let seq = self.next_creation_seq;
        if self.monster_creation_seq.len() <= index {
            self.monster_creation_seq.resize(index + 1, 0);
        }
        self.monster_creation_seq[index] = seq;
        if self.active_mover_monster == Some(index) {
            self.active_mover_monster = None;
        }
        seq
    }

    pub fn register_projectile_definition(&mut self, tag: FourCC) -> i16 {
        let existing = self.projectile_definition_index(tag);
        if existing >= 0 {
            return existing;
        }
        let idx = self.catalog.projectile_order.len() + self.extra_projectile_definitions.len();
        self.extra_projectile_definitions.push(tag);
        i16::try_from(idx).unwrap_or(-1)
    }

    pub(crate) fn record_collection_table0_core(&mut self, collection: FourCC, core: FourCC) {
        if !self.collection_table0_raw.contains(&collection) {
            self.collection_table0_cores
                .entry(collection)
                .or_insert(core);
        }
    }

    pub fn collection_table0(
        &self,
        collection: FourCC,
    ) -> Option<crate::projectile_groups::CollectionTable0> {
        if let Some(&core) = self.collection_table0_cores.get(&collection) {
            Some(crate::projectile_groups::CollectionTable0::Core(core))
        } else if self.collection_table0_raw.contains(&collection) {
            Some(crate::projectile_groups::CollectionTable0::Raw)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IngameFade {
    pub duration: i32,
    pub ticks: i32,
    pub color: [u16; 3],
}

impl IngameFade {
    pub fn set(&mut self, color: [u16; 3], duration: i32, start: i32) {
        self.duration = duration;
        self.ticks = if duration > 0 {
            start.clamp(1, duration)
        } else if duration < 0 {
            start.clamp(duration, -1)
        } else {
            0
        };
        self.color = color;
    }

    pub fn update(&mut self) {
        if self.ticks < -1 {
            self.ticks += 1;
        } else if self.ticks > 0 {
            self.ticks -= 1;
        }
    }

    pub fn overlay(&self) -> Option<([f32; 3], f32)> {
        if self.ticks == 0 || self.duration == 0 {
            return None;
        }
        let ratio = if self.duration > 0 {
            self.ticks as f32 / self.duration as f32
        } else {
            self.duration.wrapping_sub(self.ticks) as f32 / self.duration as f32
        };
        let transparency = ((ratio * 65535.0_f32) as i32) as u16;
        let alpha8 = (!transparency >> 8) as u8;
        if alpha8 == 0 {
            return None;
        }
        let color = self.color.map(|c| f32::from((c >> 8) as u8) / 255.0);
        Some((color, f32::from(alpha8) / 255.0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveClick {
    Ground(i32, i32),
    LocalSprite,
}

pub type LocalCommand = (MovementHeader, Vec<(i32, i32)>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MovementHeader {
    pub flags: u16,
    pub formation: i16,
    pub facing: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormationCounter(pub i16);

impl Default for FormationCounter {
    fn default() -> Self {
        Self(-1)
    }
}

impl Default for crate::formations::FormationDefinition {
    fn default() -> Self {
        Self::STATIC_DEFAULT
    }
}

impl Default for crate::formations::FormationGlobals {
    fn default() -> Self {
        Self {
            game_options_high: 0,
            gameplay_version: crate::gameplay::GAMEPLAY_1_8_5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineWind {
    pub countdown: i32,
    pub period: i32,
    pub period_range: i32,
    pub rate: i32,
    pub base: [i32; 3],
    pub range: [i32; 3],
    pub velocity: [i32; 3],
    pub target: [i32; 3],
}

impl EngineWind {
    fn change(&mut self, rng: &mut EngineRng, site: u32) {
        let r = if self.period_range > 0 {
            (i32::from(rng.draw(site)) * self.period_range) >> 16
        } else {
            0
        };
        self.countdown = self.period + r;
        for (k, site) in [
            draw_site::WIND_TARGET_X,
            draw_site::WIND_TARGET_Y,
            draw_site::WIND_TARGET_Z,
        ]
        .into_iter()
        .enumerate()
        {
            let range = self.range[k] >> 8;
            let extra = if range > 0 {
                (range.wrapping_mul(i32::from(rng.draw(site)))) >> 16
            } else {
                0
            };
            self.target[k] = ((self.base[k] >> 8) + extra) << 8;
        }
    }

    fn approach(&mut self) {
        for k in 0..3 {
            let (t, v) = (self.target[k], self.velocity[k]);
            self.velocity[k] = if t < v {
                t.max(v - self.rate)
            } else if t > v {
                t.min(v + self.rate)
            } else {
                v
            };
        }
    }

    pub fn velocity_words(&self) -> [i16; 3] {
        self.velocity.map(|v| (v >> 16) as i16)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathCall {
    pub time: i32,
    pub monster: usize,
    pub site: u32,
    pub position: (i32, i32),
    pub path: Option<crate::pathfinding::Path>,
    pub target: (i32, i32),
    pub detour: bool,
    pub detour_side: bool,
    pub avoid: i16,
    pub obstacles: Vec<crate::pathfinding::Obstacle>,
}

impl crate::record_list::RecordIndex for FadeRecord {
    fn record_index(&self) -> i32 {
        self.index
    }
}

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;

use mandrake_common::FourCC;
use mandrake_math::Fixed16;
use mandrake_sim::attack_ai::AttackDefinition;
use mandrake_sim::engine_move::MoveMode;
use mandrake_sim::engine_rng::{GameParameters, TagSource};
use mandrake_sim::projectiles::FlightDefinition;
use mandrake_sim::setup::{MapSource, SetupRole};
use mandrake_sim::{Simulation, UnitState};
use mandrake_tag::MeshTag;
use mandrake_tag::object::{ObjectDefinition, ObjectPhysics};
use mandrake_tag::projectile::{
    DamageDefinition, ProjectileDefinition, ProjectileGroupDefinition, ProjectileGroupPart,
};

const UNIT: FourCC = FourCC::new(*b"utst");
const MONS: FourCC = FourCC::new(*b"mtst");
const CORE: FourCC = FourCC::new(*b"ctst");
const COLL: FourCC = FourCC::new(*b"2tst");
const OBJE: FourCC = FourCC::new(*b"otst");

const SPAWN_POS: (i32, i32) = (8192, 8192);
const MARKER_ID: i16 = 10001;

struct MemoryTags(HashMap<([u8; 4], FourCC), Vec<u8>>);

impl TagSource for MemoryTags {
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
    data[sh + 0x10..sh + 0x12].copy_from_slice(&0i16.to_be_bytes());
    data
}

fn synthetic_mesh_bytes() -> Vec<u8> {
    let cells_bytes = 32 * 32 * 12;
    let pal_offset = cells_bytes;
    let pal_bytes = 32;
    let mkr_offset = pal_offset + pal_bytes;
    let mkr_bytes = 64;
    let mut data = vec![0u8; 1024 + mkr_offset + mkr_bytes];

    data[0..4].copy_from_slice(b"00tm");
    data[4..8].copy_from_slice(b"wate");
    data[8..10].copy_from_slice(&1u16.to_be_bytes());
    data[10..12].copy_from_slice(&1u16.to_be_bytes());
    data[12..16].copy_from_slice(&0u32.to_be_bytes());
    data[16..20].copy_from_slice(&(cells_bytes as u32).to_be_bytes());

    data[36..40].copy_from_slice(&1u32.to_be_bytes());
    data[40..44].copy_from_slice(&(pal_offset as u32).to_be_bytes());

    data[52..56].copy_from_slice(&1u32.to_be_bytes());
    data[56..60].copy_from_slice(&(mkr_offset as u32).to_be_bytes());

    let pal = 1024 + pal_offset;
    data[pal..pal + 2].copy_from_slice(&3i16.to_be_bytes());
    data[pal + 2..pal + 4].copy_from_slice(&0i16.to_be_bytes());
    data[pal + 4..pal + 8].copy_from_slice(&UNIT.0);
    data[pal + 8..pal + 10].copy_from_slice(&0i16.to_be_bytes());

    let mkr = 1024 + mkr_offset;
    data[mkr..mkr + 4].copy_from_slice(&0u32.to_be_bytes());
    data[mkr + 4..mkr + 6].copy_from_slice(&3i16.to_be_bytes());
    data[mkr + 6..mkr + 8].copy_from_slice(&0i16.to_be_bytes());
    data[mkr + 8..mkr + 10].copy_from_slice(&MARKER_ID.to_be_bytes());
    data[mkr + 10..mkr + 12].copy_from_slice(&0i16.to_be_bytes());
    data[mkr + 12..mkr + 16].copy_from_slice(&SPAWN_POS.0.to_be_bytes());
    data[mkr + 16..mkr + 20].copy_from_slice(&SPAWN_POS.1.to_be_bytes());
    data[mkr + 20..mkr + 24].copy_from_slice(&0i32.to_be_bytes());
    data
}

fn synthetic_deathmatch_sim() -> (Simulation, usize, i16, u32) {
    synthetic_deathmatch_sim_of(0)
}

fn synthetic_deathmatch_sim_of(mons_flags: u32) -> (Simulation, usize, i16, u32) {
    let mut tags_map = HashMap::new();

    let mut unit = vec![0u8; 16];
    unit[0..4].copy_from_slice(&MONS.0);
    unit[4..8].copy_from_slice(&CORE.0);
    tags_map.insert((*b"unit", UNIT), unit);

    let mut core = vec![0u8; 8];
    core[0..4].copy_from_slice(&COLL.0);
    core[4..6].copy_from_slice(&1i16.to_be_bytes());
    tags_map.insert((*b"core", CORE), core);

    tags_map.insert((*b".256", COLL), synthetic_collection_bytes());

    let mut obje = vec![0u8; 64];
    obje[0x08..0x0a].copy_from_slice(&100i16.to_be_bytes());
    obje[0x0c..0x0e].copy_from_slice(&0x0100u16.to_be_bytes());
    for off in (0x10..0x22).step_by(2) {
        obje[off..off + 2].copy_from_slice(&0x0100i16.to_be_bytes());
    }
    tags_map.insert((*b"obje", OBJE), obje);

    let mut mons = vec![0u8; 0x224];
    mons[0x00..0x04].copy_from_slice(&mons_flags.to_be_bytes());
    mons[0x04..0x08].copy_from_slice(&COLL.0);
    mons[0x08..0x0a].copy_from_slice(&0i16.to_be_bytes());
    mons[0x0a..0x0c].copy_from_slice(&0i16.to_be_bytes());
    mons[0x0e..0x10].copy_from_slice(&(-1i16).to_be_bytes());
    mons[0x10..0x12].copy_from_slice(&0i16.to_be_bytes());
    mons[0x1c..0x1e].copy_from_slice(&(-1i16).to_be_bytes());
    mons[0x1e..0x20].copy_from_slice(&(-1i16).to_be_bytes());
    mons[0x20..0x22].copy_from_slice(&(-1i16).to_be_bytes());
    mons[0x22..0x24].copy_from_slice(&(-1i16).to_be_bytes());
    mons[0x2a..0x2c].copy_from_slice(&(-1i16).to_be_bytes());
    mons[0x5a..0x5c].copy_from_slice(&0x80i16.to_be_bytes());
    mons[0x7e..0x80].copy_from_slice(&0x40i16.to_be_bytes());
    mons[0x84..0x88].copy_from_slice(&OBJE.0);
    for off in [
        0x3c, 0x18c, 0x194, 0x1a0, 0x1a4, 0x1ac, 0x1e4, 0x1e8, 0x1ec, 0x208, 0x220,
    ] {
        mons[off..off + 4].fill(0xff);
    }
    tags_map.insert((*b"mons", MONS), mons);

    let tags = MemoryTags(tags_map);
    let mesh_bytes = synthetic_mesh_bytes();
    let mesh = MeshTag::from_bytes(&mesh_bytes).expect("synthetic mesh should parse");

    let mut sim = Simulation::command_line_game(1);
    sim.engine.game_options |= mandrake_common::game_options::DEATHMATCH;
    let setup = sim.set_up_map(
        &MapSource {
            mesh_data: &mesh_bytes,
            mesh: &mesh,
            tags: &tags,
            params: GameParameters::COMMAND_LINE,
        },
        SetupRole::Game { live: false },
    );
    setup.load.expect("synthetic map load should succeed");

    for _ in 0..5 {
        sim.step_with_commands();
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
    }

    let v = sim
        .engine
        .monster_index_by_identifier(MARKER_ID as u16)
        .expect("synthetic unit should spawn");
    let victim_key = sim.engine.monsters[v]
        .unit_key()
        .expect("spawned monster should have unit_key");
    assert!(sim.units[&victim_key].engine.is_some());
    (sim, v, MARKER_ID, victim_key)
}

fn insert_synthetic_detonate_at_creation_projectile(
    sim: &mut Simulation,
    tag_id: FourCC,
    damage: DamageDefinition,
) {
    let proj = ProjectileDefinition {
        tag_id,
        flags: 0x8000_0000,
        collection: None,
        sequences: [-1; 3],
        detonation_group: None,
        projectile_14: None,
        object: Some(OBJE),
        impact_frequency: 0,
        flight_sound: None,
        rebound_sound: None,
        projectile_5c: None,
        groups: [None; 3],
        damage,
        speed: 0,
        speed_delta: 0,
        velocity_error: 0,
        collision_chance: 0,
        lifetime: 0,
        lifetime_delta: 0,
        countdown: 0,
        countdown_delta: 0,
        byte_df: 0,
        raw: vec![0u8; 256],
    };
    let mut obje_raw = vec![0u8; 64];
    obje_raw[0x0c..0x0e].copy_from_slice(&0x0100u16.to_be_bytes());
    let obje = ObjectDefinition::from_bytes(OBJE, &obje_raw).expect("valid obje");
    sim.engine.catalog.objects.entry(OBJE).or_insert(obje);
    let flight = FlightDefinition::new(&proj, ObjectPhysics::default(), Default::default());
    sim.engine.catalog.flights.insert(tag_id, Arc::new(flight));
    sim.engine.catalog.projectiles.insert(tag_id, proj);
}

#[test]
fn a_loaded_leader_turns_on_leaders_experience() {
    let leaders = |mons_flags| {
        let (sim, ..) = synthetic_deathmatch_sim_of(mons_flags);
        sim.engine.game_options & mandrake_common::game_options::LEADERS != 0
    };
    assert!(leaders(0x800_0000));
    assert!(!leaders(0));
}

#[test]
fn attack_self_kill_deathmatch_respawn_keeps_mover_and_completes_mode1_reset() {
    let (mut sim, v, victim, victim_key) = synthetic_deathmatch_sim();

    let self_blast_tag = FourCC::new(*b"zsd1");
    insert_synthetic_detonate_at_creation_projectile(
        &mut sim,
        self_blast_tag,
        DamageDefinition {
            damage_type: 0,
            flags: mandrake_tag::projectile::DAMAGE_FLAG_AREA,
            damage_lower_bound: 5000,
            damage_delta: 0,
            radius_lower_bound: 2048,
            radius_delta: 0,
            word_0c: 0,
            word_0e: 0,
        },
    );

    let def_idx = sim.engine.monsters[v].definition;
    let attack_seq = 0i16;
    {
        let mut atk = AttackDefinition::at(&[0; 0x40], 0);
        atk.projectile = Some(self_blast_tag);
        atk.flags = 0;
        atk.miss_fraction = 0;
        atk.error = 0;
        atk.velocity = 0;
        atk.velocity_delta = 0;
        atk.mana = 0;
        atk.repetitions = 1;
        atk.sequences = [(0, attack_seq), (0, -1), (0, -1), (0, -1)];
        sim.engine.monster_definitions[def_idx].ai.attacks.push(atk);
    }

    let death_pos = (SPAWN_POS.0 + 4096, SPAWN_POS.1 + 4096);
    {
        let m = &mut sim.engine.monsters[v];
        m.position = death_pos;
        m.mode = 8;
        m.anim_state = 0;
        m.object.sequence = attack_seq as u8;
        m.object.frame = 0;
        m.object.ticks_per_frame = 1;
        m.object.tick = 0;
        m.object.anim_flags = 0;
    }
    {
        let u = sim.units.get_mut(&victim_key).unwrap();
        u.state = UnitState::Moving;
        let mv = u.engine.as_mut().unwrap();
        mv.x = death_pos.0;
        mv.y = death_pos.1;
        mv.mode = MoveMode::Attacking;
        mv.bump_count = 1;
    }

    let seq_before = sim.engine.monster_creation_seq(v);
    sim.step_with_commands();
    assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);

    let respawn_idx = sim
        .engine
        .monster_index_by_identifier(victim as u16)
        .expect("deathmatch self-killer should respawn");
    assert_eq!(respawn_idx, v);
    assert_ne!(sim.engine.monster_creation_seq(respawn_idx), seq_before);
    let m = &sim.engine.monsters[respawn_idx];
    assert_ne!(m.flags & 0x40, 0);
    assert_eq!(m.position, SPAWN_POS);

    let unit = sim
        .units
        .get(&victim_key)
        .expect("respawned unit should remain in sim.units");
    assert_eq!(unit.state, UnitState::Idle);
    assert!(unit.health > Fixed16::ZERO);
    let mv = unit
        .engine
        .as_ref()
        .expect("respawned unit should keep its fresh EngineMover");
    assert_eq!((mv.x, mv.y), SPAWN_POS);
    assert_eq!(mv.mode, MoveMode::Idle);

    let target_tick = sim.current_tick + 110;
    while sim.current_tick < target_tick {
        sim.step_with_commands();
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
    }

    let respawn_idx = sim
        .engine
        .monster_index_by_identifier(victim as u16)
        .expect("respawned monster should still be alive");
    let m = &sim.engine.monsters[respawn_idx];
    assert_eq!(m.flags & 0x4000_0000, 0);
    assert_eq!(m.flags & 0x40, 0);
    assert_eq!(m.position, SPAWN_POS);
    let mv = sim.units[&victim_key].engine.as_ref().unwrap();
    assert_eq!((mv.x, mv.y), SPAWN_POS);
}

#[test]
fn multipart_detonate_at_creation_deathmatch_respawn_preserves_mover() {
    let (mut sim, v, victim, victim_key) = synthetic_deathmatch_sim();

    let lethal_tag = FourCC::new(*b"zmp1");
    let followup_tag = FourCC::new(*b"zmp2");
    insert_synthetic_detonate_at_creation_projectile(
        &mut sim,
        lethal_tag,
        DamageDefinition {
            damage_type: 0,
            flags: mandrake_tag::projectile::DAMAGE_FLAG_AREA,
            damage_lower_bound: 5000,
            damage_delta: 0,
            radius_lower_bound: 2048,
            radius_delta: 0,
            word_0c: 0,
            word_0e: 0,
        },
    );
    insert_synthetic_detonate_at_creation_projectile(
        &mut sim,
        followup_tag,
        DamageDefinition {
            damage_type: -1,
            flags: 0,
            damage_lower_bound: 0,
            damage_delta: 0,
            radius_lower_bound: 0,
            radius_delta: 0,
            word_0c: 0,
            word_0e: 0,
        },
    );

    let make_part = |tag: FourCC| {
        let mut raw = vec![0u8; 0x20];
        raw[0x04..0x08].copy_from_slice(&1u32.to_be_bytes());
        raw[0x08..0x0a].copy_from_slice(&1i16.to_be_bytes());
        raw[0x14..0x16].copy_from_slice(&u16::MAX.to_be_bytes());
        ProjectileGroupPart {
            projectile: Some(tag),
            projectile_18: None,
            raw,
        }
    };
    let stunned_group_tag = FourCC::new(*b"in01");
    sim.engine.catalog.groups.insert(
        stunned_group_tag,
        ProjectileGroupDefinition {
            tag_id: stunned_group_tag,
            flags: 0,
            mesh_effect: None,
            sound: None,
            local_group: None,
            parts: vec![make_part(lethal_tag), make_part(followup_tag)],
        },
    );

    let death_pos = (SPAWN_POS.0 + 4096, SPAWN_POS.1 + 4096);
    {
        let m = &mut sim.engine.monsters[v];
        m.position = death_pos;
        m.mode = 12;
    }
    {
        let u = sim.units.get_mut(&victim_key).unwrap();
        u.state = UnitState::Moving;
        let mv = u.engine.as_mut().unwrap();
        mv.x = death_pos.0;
        mv.y = death_pos.1;
        mv.mode = MoveMode::Stunned;
        mv.pose_timer = 10;
    }

    let seq_before = sim.engine.monster_creation_seq(v);
    sim.step_with_commands();
    assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);

    let respawn_idx = sim
        .engine
        .monster_index_by_identifier(victim as u16)
        .expect("deathmatch victim should respawn");
    assert_eq!(respawn_idx, v);
    assert_ne!(sim.engine.monster_creation_seq(respawn_idx), seq_before);
    let m = &sim.engine.monsters[respawn_idx];
    assert_ne!(m.flags & 0x40, 0);
    assert_eq!(m.position, SPAWN_POS);

    let unit = sim
        .units
        .get(&victim_key)
        .expect("respawned unit should remain in sim.units");
    assert_eq!(unit.state, UnitState::Idle);
    let mv = unit
        .engine
        .as_ref()
        .expect("respawned unit should keep its fresh EngineMover");
    assert_eq!((mv.x, mv.y), SPAWN_POS);
    assert_eq!(mv.mode, MoveMode::Idle);

    let target_tick = sim.current_tick + 110;
    while sim.current_tick < target_tick {
        sim.step_with_commands();
        assert!(sim.engine_stop.is_none(), "{:?}", sim.engine_stop);
    }

    let respawn_idx = sim
        .engine
        .monster_index_by_identifier(victim as u16)
        .expect("respawned monster should still be alive");
    let m = &sim.engine.monsters[respawn_idx];
    assert_eq!(m.flags & 0x4000_0000, 0);
    assert_eq!(m.flags & 0x40, 0);
    assert_eq!(m.position, SPAWN_POS);
    let mv = sim.units[&victim_key].engine.as_ref().unwrap();
    assert_eq!((mv.x, mv.y), SPAWN_POS);
}

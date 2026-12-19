use mandrake_common::FourCC;
use mandrake_math::BungieRng;
use mandrake_sim::engine_rng::{
    EngineMonster, EngineObject, EngineRng, EngineWorld, MonsterFormation, MovementHeader,
    SiteCounts,
};
use mandrake_sim::formations::FormationDefinition;
use mandrake_sim::map_actions::{FLAG_ACTIVE, MapAction, MapActionContext, MapActions};
use mandrake_tag::MapActionParameter;

fn test_monster(index: usize, identifier: i16, position: (i32, i32)) -> EngineMonster {
    EngineMonster {
        index,
        identifier,
        first_draw: 0,
        definition: 0,
        object: EngineObject::new(index as i32, FourCC::new(*b"test")),
        mode: 1,
        anim_state: 0,
        speed: 0,
        position,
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
        formation: MonsterFormation::default(),
        cell_link: 0,
        flying_height: 0,
    }
}

#[test]
fn width_non_positive_formation_pads_destinations_without_panic_or_hang() {
    let mut world = EngineWorld::default();
    world.mesh_cells = (64, 64);
    world.local_player = 0;
    world.monsters = vec![
        test_monster(0, 10, (1000, 1000)),
        test_monster(1, 11, (1200, 1000)),
        test_monster(2, 12, (1400, 1000)),
        test_monster(3, 13, (1600, 1000)),
    ];

    for fields in [[0i16; 20], [-4i16; 20]] {
        world.set_formation_definition_for_player(0, FormationDefinition { fields });
        for formation in [0i16, 1, 2, 3, 5] {
            let header = MovementHeader {
                flags: 8,
                formation,
                facing: 0,
            };
            let target = (4096, 4096);
            let (dest, facings) = world
                .formation_destinations(4, &[target], header, (1200, 1000))
                .unwrap();
            assert_eq!(dest.len(), 1);
            assert_eq!(dest[0].len(), 4);
            assert_eq!(facings.len(), 4);
            if formation != 5 {
                assert!(dest[0].iter().all(|&p| p == target));
            }
            world
                .execute_movement_command(&[0, 1, 2, 3], &[target], header, -1, 0)
                .unwrap();
        }
    }
}

#[test]
fn scripted_moves_ignore_the_local_players_formation_definition() {
    let destinations = |custom: bool, scripted: bool| {
        let mut world = EngineWorld::default();
        world.mesh_cells = (64, 64);
        world.local_player = 0;
        world.formation_definition = FormationDefinition::STATIC_DEFAULT;
        world.monsters = (0..4)
            .map(|i| test_monster(i, 10 + i as i16, (1000 + 200 * i as i32, 1000)))
            .collect();
        for (slot, m) in world.monsters.iter_mut().enumerate() {
            m.formation.slot = slot as i16;
        }
        if custom {
            let mut wide = FormationDefinition::STATIC_DEFAULT;
            wide.fields[1] *= 2;
            world.set_formation_definition_for_player(0, wide);
        }
        let header = MovementHeader {
            flags: 8,
            formation: 0,
            facing: 0,
        };
        let (monsters, target) = ([0, 1, 2, 3], [(16384, 16384)]);
        if scripted {
            world.movement_command(&monsters, &target, header, 5)
        } else {
            world.execute_movement_command(&monsters, &target, header, -1, 0)
        }
        .unwrap();
        world
            .pending_orders
            .iter()
            .map(|o| o.waypoints.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(destinations(false, true).len(), 4);
    assert_eq!(destinations(true, true), destinations(false, true));
    assert_ne!(destinations(true, false), destinations(false, false));
}

#[test]
fn cyclic_map_actions_activate_and_deactivate_terminate() {
    let param = |name: &[u8; 4], ids: &[i32]| MapActionParameter {
        kind: 3,
        count: ids.len() as i16,
        name: FourCC::new(*name),
        values: ids.to_vec(),
    };
    let act = |id: u16, flags: u32, parameters: Vec<MapActionParameter>| MapAction {
        identifier: id,
        kind: 1,
        tag: u32::MAX,
        flags,
        delay: 0,
        delay_range: 0,
        time: 0,
        parameters,
    };

    let mut actions = MapActions::default();
    actions.actions = vec![
        act(1, 0, vec![param(b"acoa", &[2])]),
        act(2, 0, vec![param(b"acoa", &[1])]),
        act(3, 0, vec![param(b"deoa", &[4])]),
        act(4, FLAG_ACTIVE, vec![param(b"acod", &[3])]),
    ];
    let mut world = EngineWorld::default();
    let mut rng = BungieRng::new(1);
    let mut sites = SiteCounts::default();
    let mut ctx = MapActionContext {
        world: &mut world,
        rng: &mut EngineRng {
            rng: &mut rng,
            sites: &mut sites,
        },
        time: 0,
    };

    actions.activate(Some(0), &mut ctx).unwrap();
    assert_ne!(actions.actions[0].flags & FLAG_ACTIVE, 0);
    assert_ne!(actions.actions[1].flags & FLAG_ACTIVE, 0);

    actions.activate(Some(2), &mut ctx).unwrap();
    assert_ne!(actions.actions[2].flags & FLAG_ACTIVE, 0);
    assert_eq!(actions.actions[3].flags & FLAG_ACTIVE, 0);
}

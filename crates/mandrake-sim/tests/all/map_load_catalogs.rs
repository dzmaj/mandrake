#[test]
fn flag_0x1000000_raises_a_low_marker() {
    use mandrake_sim::engine_rng::{EngineRng, SiteCounts, new_monster_marker_height};
    let (mut rng, mut sites) = (mandrake_math::BungieRng::new(7), SiteCounts::default());
    let mut r = EngineRng {
        rng: &mut rng,
        sites: &mut sites,
    };
    assert_eq!(
        new_monster_marker_height(0x301, 0x100, 0x726, &mut r),
        0x301
    );
    assert_eq!(
        new_monster_marker_height(0x300, 0x100, 0x726, &mut r),
        0x900
    );
    assert_eq!(new_monster_marker_height(-5, 0x100, 0x726, &mut r), 0x900);
    assert_eq!(new_monster_marker_height(0, 0x1_0100, 0x726, &mut r), 0x900);
    assert_eq!(r.sites.total(), 0);
    let mut want = mandrake_math::BungieRng::new(7);
    let d = i32::from(want.next_u16()) >> 5;
    assert_eq!(
        new_monster_marker_height(0x300, 0x100, 0x5dc, &mut r),
        0x100 + 0x600 + d
    );
    assert_eq!(r.sites.total(), 1);
}

#[test]
fn films_of_1_8_3_to_1_8_5_load() {
    use mandrake_common::{FourCC, game_options};
    use mandrake_sim::engine_rng::{GameParameters, scenery_load};
    let no_tags = |_: [u8; 4], _: FourCC| None;
    let error = |gameplay_version| {
        let params = GameParameters {
            gameplay_version,
            ..GameParameters::COMMAND_LINE
        };
        // There is no mesh, so a version that is accepted fails later, at its header.
        scenery_load(&mut mandrake_math::BungieRng::new(1), &[], &no_tags, params)
            .expect_err("an empty mesh does not load")
            .to_string()
    };
    for version in [
        game_options::GAMEPLAY_1_8_3,
        game_options::GAMEPLAY_1_8_4,
        game_options::GAMEPLAY_1_8_5,
    ] {
        let e = error(version);
        assert!(e.contains("mesh"), "0x{version:x}: {e}");
    }
    let e = error(0x730);
    assert!(e.contains("gameplay version 0x730"), "{e}");
}

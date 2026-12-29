//! What a website shows of each map before it is chosen: its overhead map and pregame picture, and
//! the army each team starts with and may trade. `mandrake-server --map-details DIR` writes them for
//! every map the `maps` command lists.
//!
//! Each map gets `KEY.json`, which names its pictures. KEY is the map's tag as UTF-8 in hex, then each of
//! its plugins' checksums in hex, joined by `-`, and `-coop` for a campaign level, so a page that has the
//! map's entry from `maps` can find it without an index. A picture's file is named after what is in it,
//! since the maps of a plugin often share one.

use std::path::Path;

use anyhow::{Context, anyhow};
use mandrake_common::{FourCC, NativeVfs};
use mandrake_net::game_description::new_game_data;
use mandrake_net::player_data::PlayerData;
use mandrake_tag::{CollectionTag, MeshTag, TagArchive, engine_tag_files};
use serde_json::{Value, json};
use tracing::warn;

use crate::control::{GameChange, PluginChoice, maps};

/// Finds a tag by group and id in the map's tag files.
type TagLookup<'a> = &'a dyn Fn(&[u8; 4], FourCC) -> Option<Vec<u8>>;

/// The name file names are made of, as described above.
pub fn key(map: &str, checksums: &[u32], cooperative: bool) -> String {
    let mut key: String = map.bytes().map(|b| format!("{b:02x}")).collect();
    for c in checksums {
        key.push_str(&format!("-{c:08x}"));
    }
    if cooperative {
        key.push_str("-coop");
    }
    key
}

/// Writes every map's details into `out`. A map that fails is left out, with a warning.
pub fn write_all(game_dir: &Path, out: &Path) -> anyhow::Result<usize> {
    std::fs::create_dir_all(out).with_context(|| format!("making {}", out.display()))?;
    let list = maps(game_dir);
    let entries = list.as_array().cloned().unwrap_or_default();
    let mut written = 0;
    for entry in &entries {
        let name = entry["name"].as_str().unwrap_or_default();
        match write_one(game_dir, out, entry) {
            Ok(()) => written += 1,
            Err(e) => warn!("map details: {name}: {e:#}"),
        }
    }
    Ok(written)
}

fn write_one(game_dir: &Path, out: &Path, entry: &Value) -> anyhow::Result<()> {
    let map = entry["map"].as_str().ok_or_else(|| anyhow!("no map tag"))?;
    let plugins: Vec<(String, u32)> = entry["plugins"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            (
                p["name"].as_str().unwrap_or_default().to_owned(),
                p["checksum"].as_u64().unwrap_or_default() as u32,
            )
        })
        .collect();
    let checksums: Vec<u32> = plugins.iter().map(|(_, c)| *c).collect();
    let cooperative = entry["cooperative"].as_bool().unwrap_or(false);
    let key = key(map, &checksums, cooperative);

    let names: Vec<&str> = plugins.iter().map(|(n, _)| n.as_str()).collect();
    let files = engine_tag_files(game_dir, &names);
    if !files.missing_plugins.is_empty() {
        return Err(anyhow!("missing plugins {:?}", files.missing_plugins));
    }
    let vfs = NativeVfs::new(".");
    let archives: Vec<TagArchive> = files
        .paths
        .iter()
        .filter_map(|p| TagArchive::open(&vfs, &p.to_string_lossy()).ok())
        .collect();
    let tag = |group: &[u8; 4], id: FourCC| {
        archives.iter().rev().find_map(|a| {
            a.find_tag_by_id(FourCC::new(*group), id)
                .and_then(|e| a.get_tag_data(e).ok())
        })
    };
    let mesh_id = FourCC::new(
        mandrake_common::mac_roman::encode(map)
            .try_into()
            .map_err(|_| anyhow!("map tag {map:?}"))?,
    );
    let mesh_data = tag(b"mesh", mesh_id).ok_or_else(|| anyhow!("no mesh {mesh_id}"))?;
    let mesh = MeshTag::from_bytes(&mesh_data).map_err(|e| anyhow!("mesh {mesh_id}: {e}"))?;

    let mut pictures = serde_json::Map::new();
    for (what, id) in [
        ("overhead", mesh.overhead_tag),
        ("pregame", mesh.pregame_story_tag),
    ] {
        let Some(id) = id else { continue };
        let Some(raw) = tag(b".256", id) else {
            continue;
        };
        match picture(&raw) {
            Some((w, h, rgba)) => {
                let mut named = rgba.clone();
                named.extend_from_slice(&w.to_be_bytes());
                named.extend_from_slice(&h.to_be_bytes());
                let file = format!(
                    "{:08x}{:08x}.png",
                    mandrake_tag::myth_crc32(&named),
                    named.len()
                );
                let path = out.join(&file);
                if !path.exists() {
                    std::fs::write(&path, png_bytes(w, h, &rgba)?)
                        .with_context(|| format!("writing {file}"))?;
                }
                pictures.insert(
                    what.to_owned(),
                    json!({ "file": file, "width": w, "height": h }),
                );
            }
            None => warn!("map details: {map}: the {what} picture {id} doesn't decode"),
        }
    }

    let game_type = entry["game_types"]
        .as_array()
        .and_then(|t| t.first())
        .and_then(Value::as_i64)
        .unwrap_or(0) as i16;
    let teams = entry["max_teams"].as_i64().unwrap_or(0).clamp(0, 16) as usize;
    let armies = if cooperative || teams == 0 {
        Vec::new()
    } else {
        match armies(game_dir, map, &plugins, game_type, teams, &tag) {
            Ok(a) => a,
            Err(e) => {
                warn!("map details: {map}: no armies: {e:#}");
                Vec::new()
            }
        }
    };

    let details = json!({
        "map": map,
        "name": entry["name"],
        "plugins": entry["plugins"],
        "pictures": pictures,
        "game_type": game_type,
        "teams": armies,
    });
    std::fs::write(out.join(format!("{key}.json")), details.to_string())
        .with_context(|| format!("writing {key}.json"))
}

/// A PNG of the picture, with a palette when it has at most 256 colours, as Myth's pictures do.
fn png_bytes(w: u32, h: u32, rgba: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut colors: Vec<[u8; 4]> = Vec::new();
    let mut index = std::collections::HashMap::new();
    let mut pixels = Vec::with_capacity(rgba.len() / 4);
    for &c in rgba.as_chunks::<4>().0 {
        let i = *index.entry(c).or_insert_with(|| {
            colors.push(c);
            colors.len() - 1
        });
        if i > 255 {
            break;
        }
        pixels.push(i as u8);
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w, h);
    encoder.set_compression(png::Compression::High);
    if colors.len() <= 256 {
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_palette(
            colors
                .iter()
                .flat_map(|c| [c[0], c[1], c[2]])
                .collect::<Vec<_>>(),
        );
        if colors.iter().any(|c| c[3] != 255) {
            encoder.set_trns(colors.iter().map(|c| c[3]).collect::<Vec<_>>());
        }
        encoder.write_header()?.write_image_data(&pixels)?;
    } else {
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(rgba)?;
    }
    Ok(out)
}

/// A collection's first bitmap as RGBA.
fn picture(raw: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let coll = CollectionTag::from_bytes(raw).ok()?;
    let frame = coll.frame(0)?;
    let (w, h) = (u32::from(frame.width), u32::from(frame.height));
    let rgba = frame.to_rgba(&coll.palette);
    (w > 0 && h > 0 && rgba.len() == (w * h * 4) as usize).then_some((w, h, rgba))
}

/// What each team starts with and may trade, in a game with one player per start location.
fn armies(
    game_dir: &Path,
    map: &str,
    plugins: &[(String, u32)],
    game_type: i16,
    teams: usize,
    tag: TagLookup<'_>,
) -> anyhow::Result<Vec<Value>> {
    let base = mandrake_session::net::host_description(
        &mandrake_session::Text(b"Map details".to_vec()),
        &mandrake_session::Text::default(),
        0,
    );
    let change = GameChange {
        map: Some(map.to_owned()),
        plugins: Some(
            plugins
                .iter()
                .map(|(name, checksum)| PluginChoice {
                    name: name.clone(),
                    checksum: Some(*checksum),
                })
                .collect(),
        ),
        game_type: Some(game_type),
        teams: Some(true),
        unit_trading: Some(true),
        ..GameChange::default()
    };
    let mut d = change.apply(&base, game_dir).map_err(|e| anyhow!(e))?;
    d.parameters.options &= !mandrake_common::game_options::HOST_OBSERVER;
    // The gameplay version is in the parameters; as a plugin it would be looked for on disk.
    d.plugins.remove_gameplay_versions();
    d.parameters.plugin_count = d.plugins.0.len() as u16;
    let players: Vec<PlayerData> = (0..teams)
        .map(|i| {
            let mut p = PlayerData::new(format!("Player {}", i + 1).as_bytes(), b"", [0; 8]);
            p.team = i as i32;
            p.net_id = i as i32;
            p
        })
        .collect();
    let game = new_game_data(&d, &players, 0).map_err(|e| anyhow!("{e:?}"))?;
    let film = mandrake_net::client::film(game, &[], 0, b"Map details");
    let mut sim = crate::game::start_sim(&film, game_dir)?;
    let unit_name = |unit: FourCC| -> String {
        let source = |g: [u8; 4], id: FourCC| tag(&g, id);
        tag(b"unit", unit)
            .filter(|u| u.len() >= 4)
            .map(|u| u32::from_be_bytes([u[0], u[1], u[2], u[3]]))
            .and_then(|mons| mandrake_sim::statistics::monster_spelling(&source, mons, 1))
            .map(|b| mandrake_common::mac_roman::decode(&b))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| unit.to_string())
    };
    let mut out = Vec::new();
    for team in 0..teams as i16 {
        let rows = sim.team_unit_trading(team).unwrap_or_default();
        out.push(Value::Array(
            rows.iter()
                .map(|r| {
                    json!({
                        "unit": unit_name(r.unit),
                        "tradable": r.adjustable,
                        "count": r.placed,
                        "minimum": r.minimum,
                        "maximum": r.maximum,
                        "cost": r.cost,
                    })
                })
                .collect(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_the_tag_in_hex_then_the_checksums() {
        assert_eq!(key("00`a", &[], false), "30306061");
        assert_eq!(
            key("52ro", &[0x2a, 0xa0b1_c2d3], false),
            "3532726f-0000002a-a0b1c2d3"
        );
        assert_eq!(key("01cr", &[], true), "30316372-coop");
    }

    #[test]
    fn a_picture_of_few_colours_gets_a_palette() {
        let rgba: Vec<u8> = (0..16u8)
            .flat_map(|i| [i * 16, 0, 0, if i == 0 { 0 } else { 255 }])
            .collect();
        let bytes = png_bytes(4, 4, &rgba).unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        let reader = decoder.read_info().unwrap();
        let info = reader.info();
        assert_eq!(info.color_type, png::ColorType::Indexed);
        assert!(info.trns.is_some());
    }
}

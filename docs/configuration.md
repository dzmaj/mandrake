# Configuration

The client has no Preferences screen. Its settings live in one TOML file, `mandrake.toml`,
with one table per kind of setting. Shared parsing, typed presets, controls, and format-preserving
TOML patching live in the pure-Rust crate `mandrake-conf` (`crates/mandrake-conf`), used by both
`mandrake-client` and `mandrake-launcher`. The shipped values are
`crates/mandrake-client/mandrake.default.toml`, compiled in via `mandrake_conf::DEFAULT_CONF_TOML`;
each module takes its table of it (`conf::shipped_table`). The player's file is merged over the
shipped one, so it only needs the keys it changes, and a table left out keeps the shipped values. A
bad value or an unknown key is logged as a warning and skipped. It is never fatal.

| Table | What | Loaded by | Read again |
|---|---|---|---|
| `[game]` | default game (`soulblighter`/`tfl`/`myth3`) and data folders (`myth2_data`, `tfl_data`, `myth3_data`) | `conf::parse_game` (`GameTable`) | at the start |
| `[display]` (+ `[display.tfl]`, `[display.m3]`) | loose settings and the command-line settings of a setup | `settings`, `conf::parse_args` (`mandrake_conf::preset_flags`, `m3_display_preset_flags`) | at the start |
| `[experimental]` | opt-in experimental flags (all `false` by default) | `mandrake_conf::read_experimental_config` | at the start |
| `[net]` (+ `[net.metaserver]`, `[net.tfl]`, `[net.tfl.metaserver]`, `[net.m3]`, `[net.m3.metaserver]`) | multiplayer player identity and Myth II / TFL / Myth III metaserver settings (persisted in `net_profile.toml`, with legacy `mandrake.toml` fallback) | `settings::load_net_settings_from_profile`, `load_metaserver_settings`, `load_tfl_metaserver_settings` | at the start |
| `[hosting]` | automatic port forwarding while hosting | `mandrake_conf::parse_hosting_table`, `conf::parse_args` (`--upnp`) | at the start |
| `[plugins]` | curated plugin registry URL, missing-plugin auto-fetch toggle, download host allowlist, and opt-in host-to-joiner peer uploads | `mandrake_conf::plugin_settings`, `conf::parse_args` (`--plugin-registry`, `--plugin-auto-fetch`, `--allow-peer-plugin-uploads`) | at the start & on `plugins.registry` / `plugins.peer_uploads` |
| `[sound]` | master volume, 3D spatial sound, HRTF binaural headphone mode, and EAX reverb mode | `settings`, `conf::parse_args` (`mandrake_conf::sound_preset_flags`) | at the start |
| `[interface]` | windows, menus, cutscenes, TFL status bar and selection | `interface_config::load` | at the start |
| `[controls]` (+ `controls.left_handed.toml`) | Myth II's key bindings and mouse options (`mandrake_conf::controls`) | `controls::load` | at the start |
| `[fog]` | the height fog | `fog_config::load_native` | live |
| `[lighting]` | real-time lighting, point-light shadows, and directional sun per map | `lighting::load_native` | live |
| `[projectile_lighting]` | per-projectile, per-lightning, and per-plugin dynamic light, bloom, spark, shockwave, and ambient-pulse rules | `lighting::projectiles` | live |
| `[water]` | the enhanced water (Myth II `[water.map.*]` and TFL `[water.tfl.map.*]`) | `water_config::load` | at a map's load |
| `[tfl.controls]` | TFL's key bindings (built-in presets in `mandrake_conf::controls_tfl`) | `controls::tfl::load` | at the start |

A table's text is cut out of the file line by line (`conf::table_text`, `mandrake_conf::slice_table`),
so a diagnostic names the file's own line.

**Which file.** `--conf FILE` picks it: a bare name (`--conf mandrake.modernretro.toml`) is looked
up beside the executable first (when present) and then in the OS config folder, a path with a folder
is used as it is, and a named file that doesn't exist is an error. Without `--conf` it is
`mandrake.toml` beside the `mandrake` executable (or beside `Mandrake.app` on macOS) when that
directory is writable (`conf::default_path`), otherwise `<base>/mandrake/mandrake.toml`
(`user_dirs::config_dir`, where `<base>` is `$XDG_CONFIG_HOME`, else `$HOME/.config`, else
`%APPDATA%` on Windows; existing files in the legacy `<base>/myth2-sourceport/` folder are migrated
once by `mandrake_common::legacy_config`). On first native windowed launch with no `mandrake.toml`,
the client creates it from the Modern-Retro template (`conf::ensure_default_conf`). Headless runs
read only a file given with `--conf`, so their pictures don't depend on the machine. Two setups ship
as templates: `mandrake.original.toml` and `mandrake.modernretro.toml`.

**What the client writes** goes to the file in use (`conf::set_values`), each value replaced where
it stands, so the player's comments and order survive: `[interface]` `control_bar` at quit,
`[display]` `ui_zoom` (Ctrl +/-, also keeping an existing `[display]` `ui_scale` value in sync so it
does not override the new zoom on the next launch, without inserting `ui_scale` if absent),
`[display]` `night_brightness` (`[` / `]` hotkeys), and any modified config-backed cvars persisted
via the in-game settings console's `save` command (`Shift+Backquote` (`~`), with `F8` also closing the
console or toggling it when `F8` is not bound to `show_key_bindings`; see
[client.md](client.md#in-game-settings-console-dev_console)). Multiplayer identity and metaserver settings
(`[net]`, `[net.metaserver]`, `[net.tfl]`, `[net.tfl.metaserver]`, `[net.m3]`, `[net.m3.metaserver]`) are persisted separately in
`net_profile.toml` beside the active config file (`settings::user_net_profile_path`) so switching
between graphics presets (`mandrake.toml`, `mandrake.original.toml`, etc.) keeps the player's
multiplayer profile intact. On Unix, `net_profile.toml` is written atomically with mode `0600`
(`config_store::write_replacing_private`, `ensure_private_permissions`).

**Writing a starting file & validating presets.** `--write-default-conf PATH` writes the shipped
file, every table with its comments, and exits. `--check-preset PATH... [--strict]` validates
unified `*.preset.toml` and legacy `*.lighting.toml` plugin sidecars headlessly (`conf/presets.rs`),
reporting unknown keys, invalid ranges, and (with `--strict`) strict community-registry checks and
warning-as-error exit codes.

**Unified plugin preset sidecars (`conf/presets.rs`).** Plugins can ship or sync unified
`*.preset.toml` sidecars (schema version 1, `SCHEMA_VERSION = 1`, max `256 KiB`) combining
`[lighting]` (including directional sun keys), `[fog]`, `[water]`, and `[projectile_lighting]` in
one file (legacy `*.lighting.toml` and shorthand `[map.*]` / `[proj.*]` / `[ligh.*]` / `[tfl.*]`
tables remain supported). `mandrake-ballistic` (`--game myth2`) provides a live WYSIWYG Preset Studio
for authoring, strict-validating, preserving untouched sections on sidecar re-export, and testing
`*.preset.toml` files in `mandrake`. Sidecars are discovered from:

1. `<config_dir>/presets/synced/*.toml` (community presets synced by `mandrake-launcher`),
2. plugin-bundled sidecars (`plugins/<plugin>.preset.toml`, `plugins/<plugin>.lighting.toml`,
   `plugins/presets/*.toml`, `plugins/lighting/*.toml`, plus `<tfl_dir>/tags/plugins/` and its
   `presets/` and `lighting/` subdirectories for TFL `.gor` plugins, watched live alongside
   `mandrake.toml`), and
3. user local sidecars (`<config_dir>/presets/*.toml`, `<config_dir>/lighting/*.toml`),

layered between shipped defaults and the user's `mandrake.toml` (with CLI flags winning over all
layers). Presets scope to active plugins by plugin name and/or archive checksum (`ActivePlugin`),
and maps configured under `[water.map.*]` / `[water.tfl.map.*]` in an active preset automatically
opt into configured-maps enhanced water mode.

**The old files.** Before the single settings file each table was a file of its own (`controls.toml`,
`interface.toml`, `fog.toml`, `lighting.toml`, `water.toml`, `settings.toml`, `tfl/controls.toml`).
When `mandrake.toml` doesn't exist and any of them does, the client builds `mandrake.toml` from them
once (`conf::migrate`), says so on stdout, and leaves them in place; they are no longer read.

**Order of precedence, lowest first:** the shipped file, the player's file, the command-line flags.

---

## Controls (`[controls]`)

These are the original game's "Configure Controls" dialog with its built-in "Right Handed" set.
Shared types live in `crates/mandrake-conf/src/controls.rs` (`Controls`, `ControlAction`, `Binding`,
`MythKey`, `ControlOptions`), re-exported and loaded by `crates/mandrake-client/src/controls.rs`.

### Top level

- `preset`: only in a user file. `"right_handed"` (the default) or `"left_handed"`. With
  `"left_handed"`, `controls.left_handed.toml` (the original "Left Handed" set) is applied first
  and the user's bindings go over it. The left-handed set changes only the camera keys, which move
  to the keypad: `Keypad 8/5/1/3` move, `Keypad 4/6` turn, `Keypad 7/9` orbit, `Keypad Plus/Minus`
  zoom. `controls::PRESETS` lists the names.

### `[controls.bindings]`

The forms are `action = "Key"` and `action = ["Key", "Key"]`. `[]` unbinds the action. Key names
are the original dialog's: `"W"`, `"Backquote"`, `"Return"`, `"Up Arrow"`, `"Keypad 8"`, `"F1"`.
`MythKey::from_name` parses them, and its table is `KEY_NAMES` in `controls.rs`. A binding can
require modifiers: `"Ctrl+Q"`, `"Shift+X"`, `"Alt+X"`. The modifier keys themselves are named
`"Control"`, `"Shift"`, `"Option"` and `"Alt/Command"`. `Controls::duplicate_warnings` reports a
key bound twice.

| Key | Default | Meaning |
|---|---|---|
| `move_forward` / `move_backward` | `W` / `S` | camera moves forward/back |
| `move_left` / `move_right` | `Z` / `X` | camera moves sideways |
| `turn_left` / `turn_right` | `A` / `D` | camera turns |
| `orbit_left` / `orbit_right` | `Q` / `E` | camera orbits the view centre |
| `zoom_in` / `zoom_out` | `C` / `V` | zoom; with Shift, jump to the next zoom preset |
| `clear_selection` | `Backquote` | deselect all |
| `rotate_preset` | `F` | cycle the selection's formation |
| `stop_units` | `Space` | stop |
| `select_all` | `Return` | select every unit of the same type on screen |
| `clear_preset` | `Delete` | clear a numbered group |
| `recall_set_preset` | `Alt/Command` | modifier: hold it with a number key to store a group |
| `center_selection` | `H` | centre the camera on the selection |
| `scatter_units` | `B` | scatter |
| `retreat_units` | `R` | retreat |
| `attack_ground` | `Control` | modifier: hold it while clicking the ground |
| `special_ability` | `T` | special ability |
| `rename_units` | `N` | rename |
| `chat_message` | `Y` | open the chat line |
| `detach_units` | `Backslash` | give the selection to a teammate (network games) |
| `guard_units` | `G` | guard |
| `overhead_map` | `Tab` | overhead map |
| `pause_game` | `Escape` | pause dialog |
| `display_chat` | `Up Arrow` | show the chat backlog |
| `taunt` | `U` | taunt |
| `rotate_units_right` / `rotate_units_left` | `Right Arrow` / `Left Arrow` | turn the selection's facing |
| `inventory` | `I` | use an inventory item |
| `preset_selection_1` ... `preset_selection_0` | `1` ... `0` | recall a numbered group |
| `form_break_alliance` | `Plus` | form or break an alliance (bound in the original game, hidden from its dialog) |
| `orbit_zoom_modifier` | `Keypad 0` | modifier for orbit/zoom (bound in the original game, hidden from its dialog) |
| `quit` | `Ctrl+Q` | quit the client (this port only: Escape pauses, as in the original game) |
| `game_speed_down` / `game_speed_up` | `F1` / `F2` | game speed; with Shift, normal speed or stopped |
| `screenshot` | `F13`, `Alt+F12` | save a PNG and a text file with the camera to the pictures folder's `Screenshots` |
| `toggle_fps_display` | `Forward Delete`, `Shift+Delete` | frame-rate display at the top right |
| `toggle_fullscreen` | `Alt+F11` | switch between borderless fullscreen and a window for this run |
| `quicksave` | `F5`, `F12` | write "Quicksave 1".."Quicksave 5" in turn, in a game that can be saved |
| `toggle_status_bar` | `F6` | show or hide the top status bar; the 3D view takes its space |
| `toggle_control_bar` | `Shift+F6` | show or hide the control bar; the 3D view takes its space |
| `show_scores` | `F7` (held) | the score table while held |
| `toggle_scores` | `Shift+F7` | keep the score table on or off |
| `show_key_bindings` | `F8` (held) | every key binding while held (TFL 1.5's F8 list; when `F8` is unbound from this action, `F8` also toggles the in-game settings console alongside `Shift+Backquote`) |
| `toggle_replay_hud` | `F10` | toggle the Film Theater replay HUD during film playback |
| `darken_lighting` / `brighten_lighting` | `Left Brace` (`[`) / `Right Brace` (`]`) | adjust `[display] night_brightness` in 10% steps (`-50%` to `+100%`) |

The fixed keys at the end of the table are hard-wired in the original game. Here they can be
rebound like any other action.

### `[options]`

These are the dialog's pop-ups and check boxes (`ControlOptions`).

| Key | Default | Values / meaning |
|---|---|---|
| `right_click` | `"gesture_move"` | `ignored`, `gesture_move` (drag to set facing), `attack_ground`, `deselect_units` |
| `mouse_wheel` | `"zoom"` | `ignored`, `move`, `zoom`, `cycle_presets`, `cycle_inventory`. The original game defaults to `ignored`; this port ships `zoom` |
| `caps_lock` | `"selection_boxes"` | `ignored`, `selection_boxes` (every unit's frame and bar), `health_bars`, `player_stats` (score table), `chat_backlog` |
| `horiz_mouse_movement` | `"move"` | what the left and right screen edges do: `ignored`, `move`, `rotate`, `orbit` |
| `enable_mouse_movement` | `true` | edge scrolling |
| `confine_cursor` | `true` | in fullscreen, a mouse that leaves the game's window is put back on the edge it crossed, so the edge keeps scrolling beside another monitor (not part of the original dialog; Myth II, The Fallen Lords, and Myth III) |
| `top_corners_rotate_camera` | `false` | the top corners rotate the camera |
| `bottom_corners_orbit_camera` | `false` | the bottom corners orbit the camera |
| `left_click_doesnt_gesture` | `false` | a left drag never becomes a facing gesture |
| `modern_mouse_controls` | `false` | modern RTS mouse controls: left click/drag selects and band-selects units (and confirms explicit Attack Ground / Special Ability targeting), right click moves or attacks, and right drag sets facing; overrides `right_click` and `left_click_doesnt_gesture` |
| `tfl_mouse_actions` | `false` | The Fallen Lords' mouse behaviour |
| `alternate_preset_recall` | `false` | the original game's alternate group-recall behaviour |
| `reverse_axis`, `use_control_bar_inventory`, `right_click_through_ui`, `tilde_ignores_inventory`, `system_keyboard_layout` (`true`), `alternate_unit_selection` | `false` unless noted | read and kept, but **no client code acts on them yet** |

### Importing Myth II `preferences/input`

`mandrake_conf::myth2_input_prefs::parse_myth2_input_prefs` parses Myth II's binary
`preferences/input` tag file read-only (`Myth2InputPrefs`, `Myth2InputSet`), extracting all five
control sets (*Right Handed*, *Left Handed*, *User 1*–*User 3*), key bindings, and mouse/control
options. `mandrake-launcher`'s Controls tab uses this parser (with a `64 KiB` file-size cap and
regular-file check in `mandrake_launcher::controls::load_myth2_input_prefs_file`) to import an
existing Myth II installation's controls directly into `[controls]` in `mandrake.toml`.

### TFL controls

The Fallen Lords uses the same `Controls` type. It starts from TFL's own built-in sets:
`controls::TFL_PRESETS` = `tfl_right_handed`, `tfl_left_handed`, in `controls_tfl.rs`. The player's
table is `[tfl.controls]`, and in it `preset = "left_handed"` selects TFL's left-handed set.

---

## Interface (`[interface]`)

Module `interface_config.rs`, type `InterfaceConfig`.

| Key | Default | Meaning |
|---|---|---|
| `fullscreen` | `true` | Open borderless fullscreen on the current monitor (on macOS, simple fullscreen with the Dock and the menu bar hidden, not auto-hidden, so the screen edges scroll). The display mode doesn't change. `false` opens a `--width` x `--height` window. `Alt+F11` toggles for one run. Headless runs, `--screenshot` and `--frame-budget` always use a window. |
| `status_bar_visible` | `true` | Show the status bar at the top. With `false` the 3D view takes the strip. `F6` toggles it. At quit the client writes this key back to the settings file in use (`interface_config::save_at_exit`) and keeps the file's other lines. A headless run writes nothing. |
| `control_bar` | `true` | Show the control bar at the bottom. With `false` the 3D view takes the strip and the bar's keys still work. `Shift+F6` toggles it. At quit the client writes this key back to the settings file in use (`interface_config::save_at_exit`) and keeps the file's other lines. A headless run writes nothing. |
| `menu_filter` | `"sharp"` | How the menus and pregame screens are scaled up to the window: `"sharp"` or `"lanczos2"`. `--ui-filter` wins. |
| `lanczos_sharpen` | `0.4` | Sharpening of the `lanczos2` filter, 0 (none) to 1. |
| `cutscene_filter` | `"fsr1"` | How cutscenes are scaled up: `"fsr1"` (FidelityFX Super Resolution 1: an edge-adaptive upscale, then sharpening), `"sharp"`, `"lanczos2"`, `"linear"` or `"nearest"`. `--cutscene-filter` wins. |
| `cutscene_hd` | `true` | Play a player-supplied HD version of a cutscene when one exists (see [audio.md](audio.md#cutscenes)). `--cutscene-hd` wins. |
| `fsr_sharpness` | `0.5` | FSR1 sharpening in stops, 0 (sharpest) to 2. Each stop halves it. |
| `menu_art` | `"800x600"` | Myth II interface plugin for menus and in-game HUD art: `"800x600"` (the "Myth II Interface (800x600)" plugin), `"stock"` (the 640x480 stock art), or the file name of any installed type-5 interface plugin in `plugins/` (e.g. `"Expansive Interface 1024x768"`). `--menu-art` wins for a run. Never enters the simulation's tags or network sync. |
| `status_bar` | `"original"` | The Fallen Lords' status bar: `"original"` (640 pixels, centred) or `"fit_width"` (both ends at the screen edges, the middle tiled between them). |
| `selection` | `"myth2"` | How The Fallen Lords selects and orders units: `"myth2"` (Myth II 1.8.5's rules) or `"tfl"` (TFL 1.5's rules). `--selection` wins for a run. |

---

## Height fog (`[fog]`)

Module `fog_config.rs` (`FogConfig`, `FogLayer`, `FogSettings`), drawn by `crate::fog`. This applies
with `--fog on`, which is the default unless `--sampling linear` is used. With `--fog engine` the
original game's depth fog is drawn instead and this table is ignored.

The values are resolved lowest first: the shipped `[fog.default]`, the shipped `[fog.map.<mesh>]`,
the player's `[fog.default]`, the player's `[fog.map.<mesh>]`, then the `--fog-*` flags. `FogConfig::resolve_in`
does this. `<mesh>` is the map's four-character mesh tag id, for example `cr01`. A map whose mesh
tag has a fog density gets height fog. An explicit `[map.<mesh>]` table, or any `--fog-*` flag,
turns fog on for a map without one. The Fallen Lords' maps use `[tfl.map.<mesh>]`, because the two
games' tag ids overlap. TFL maps have fog only when such a table names them.

Keys of `[default]`, `[map.*]` and `[tfl.map.*]`:

| Key | Default | Meaning | Flag |
|---|---|---|---|
| `opacity` | `0.5` | How much the fog hides, looking straight down at its base height, 0 to below 1 | `--fog-opacity` |
| `falloff` | `0.25` | The height over which the fog thins to about a third, as a share of the map's lowest-to-high ground (> 0) | `--fog-falloff` |
| `base` | `0.0` | The fog's base, in cells above the map's lowest ground | `--fog-base` |
| `color` | map tag's colour | `[r, g, b]`, each 0 to 1. A black tag colour falls back to a mist colour | `--fog-color R,G,B` |
| `patchiness` | `0.7` | 0 is even fog, 1 leaves clear gaps | `--fog-patchiness` |
| `patch_size` | `6.0` | Patch size in cells (> 0) | `--fog-patch-size` |
| `speed` | `0.35` | Patch drift, cells per second | `--fog-speed` |
| `coverage` | `0.5` | Share of the ground under the patches, 0 to 1 | `--fog-coverage` |
| `softness` | `0.5` | Edge softness of a patch, above 0 up to 1 | `--fog-softness` |

Shipped per-map tables: Myth II `cr01`, `84fd`, `12mp`, `13td`, `89sn`; TFL `balo`. `--fog-time SECONDS`
sets the patch clock, so a headless frame is reproducible.

---

## Lighting (`[lighting]`)

Module `lighting.rs` (`LightingConfig`, `LightingLayer`, `MapLighting`, `DirectionalSun`). Real-time
lighting is on by default in both games (`--lighting off` disables it). The original maps are lit in
their textures, so a map without a `[map.<mesh>]` table (in shipped defaults, an active plugin
preset sidecar, or `mandrake.toml`) stays unlit unless `--lighting-darkness` or
`--lighting-ambient-color` is given. TFL maps use `[tfl.map.<mesh>]`.

| Key | Meaning | Flag |
|---|---|---|
| `darkness` | Ambient darkness factor, 0 to 1. Lower is darker | `--lighting-darkness` |
| `ambient_color` | `[r, g, b]` ambient tint, each 0 to 1 | `--lighting-ambient-color R,G,B` |
| `light_intensity` | Point-light intensity of projectiles and fire (>= 0) | `--lighting-light-intensity` |
| `sun_elevation` | Directional sun elevation in degrees (`3.0..=89.0`, default `25.0`; lower casts longer shadows) | — |
| `sun_azimuth` | Directional sun compass azimuth in degrees (`-360.0..=360.0`, default `-134.3`; same frame as water light) | — |
| `sun_color` | `[r, g, b]` directional sunlight tint (`0.0..=1.0`, default `[1.0, 0.85, 0.65]`) | — |
| `sun_intensity` | Directional sunlight boost on lit surfaces (`0.0..=3.0`, default `0.0`) | — |
| `sun_shadow_strength` | Cast orthographic sun shadow darkening (`0.0..=1.0`, default `0.0`; sun pass stays inactive unless `sun_intensity > 0` or `sun_shadow_strength > 0`) | — |
| `sun_softness` | Contact-hardening PCSS penumbra softness (`0.0..=3.0`, default `1.0`; `0.0` uses fixed-radius contact PCF) | `--lighting-sun-softness` |

Shipped per-map tables: Myth II `cr01` (Salvation), `19it` (The Summoner), `20sc` (A Murder of
Crows), `11an` (Through the Ermine), `85tl`/`85tn` (Tarn), and `sg10` (Culture Shock); TFL `03di`
(The Siege of Madrigal), `2mll` (Across the Gjol), and `3mll` (The Road North). On lit maps, point
lights (up to `MAX_ACTIVE_LIGHTS = 16`, with up to 6 casting 4-face shadows) come from fire and
magic projectiles, explosions, lightning, static torches/braziers, and dynamic animating scenery
(`lighting::extract_torch_lights_into`); with `--fire enhanced`, dynamic firelight also scales by
map darkness (from `[lighting]` and the map's baked landscape shading).

---

## Projectile & magic lighting (`[projectile_lighting]`)

Module `lighting/projectiles.rs` (`ProjectileLightingConfig`, `ProjectileLightPatch`,
`ProjectileLightSpec`, `LightningLightSpec`, `GlowMode`, `SparkStyle`). Live-reloaded with
`mandrake.toml` and unified plugin preset sidecars.

Tables are keyed by 4-character `proj` or `ligh` tag ID:

- Myth II: `[projectile_lighting.proj.<tag>]`, `[projectile_lighting.ligh.<tag>]`, and optional
  plugin scoping `[projectile_lighting.plugin."Plugin Name".proj.<tag>]` / `.ligh.<tag>`.
- TFL: `[projectile_lighting.tfl.proj.<tag>]`, `[projectile_lighting.tfl.ligh.<tag>]`, and
  `[projectile_lighting.tfl.plugin."Plugin Name".*]`.

Key fields per rule:

- `enabled` (`bool`): set `false` to suppress lighting and HDR glow (including built-in heuristics).
- `color` (`[r, g, b]`), `radius` (cells), `intensity`, `daytime_intensity` (defaults to
  `intensity * 0.25`), `flicker`, `blast_color`, `blast_radius`, `blast_intensity`,
  `blast_lifetime`. Negative `intensity` / `daytime_intensity` / `blast_intensity` values produce
  **subtractive darkness/void lights** that drain light in their `color` channels.
- `glow` (`"none"`, `"fire"`, `"magic"`, `"lightning"`): selects color-preserving HDR bloom under
  `--fire enhanced`.
- `spark_style`, `blast_spark_style` (`"none"`, `"fire"`, `"electric"`, `"arcane"`),
  `blast_shockwave` (`bool`), `shockwave_radius`, `shockwave_strength`.
- `blast_ambient_darkness` (`0.0..=1.0`), `blast_ambient_color` (`[r, g, b]`, default
  `[0.42, 0.50, 0.78]`), `blast_ambient_lifetime` (`> 0` s, default `1.6`): transient global
  ambient darkening/tinting pulse on detonation (e.g. Dispersal Dreams).

Precedence (lowest to highest): built-in heuristics, shipped base, synced presets, plugin-bundled
sidecars, user local sidecars, shipped plugin overrides, user base, user plugin overrides.

---

## Enhanced water (`[water]`)

Module `water_config.rs` merges the table into `mandrake_render::water::WaterSettings`. It applies only
with `--water enhanced` (or `[display]` `water = "enhanced"`), and `--water-maps 85tl,...` limits
that to the listed meshes; `[water.map.<mesh>]` (Myth II) and `[water.tfl.map.<mesh>]` (TFL) tables
set keys for one map (in `mandrake.toml` or unified plugin preset sidecars). See [rendering.md](rendering.md#enhanced-water) for
what each stage draws. All lengths are in cells (512 world units) unless they say metres.

**Colour**
| Key | Default | Meaning |
|---|---|---|
| `color_mode` | `"map"` | `"map"`: each cell's colour is the depth²-weighted average of the map's painted water within `color_radius`. `"color"`: `water_color` everywhere |
| `color_scale` | `1.0` | Scale of the map's colour (below 1 is darker) |
| `color_radius` | `4.0` | Averaging radius, cells |
| `water_color` | `[0.06, 0.12, 0.14]` | The colour for `color_mode = "color"` |

**Physical model** (`physical = true`)
| Key | Default | Meaning |
|---|---|---|
| `physical` | `true` | Colour from absorption and in-scattering. `false` uses the hand-tuned curve below |
| `meters_per_cell` | `1.589` | Scale: a human unit is about 1.8 m |
| `pure_absorption` | `[0.45, 0.07, 0.02]` | Pure water's absorption per metre, RGB |
| `turbidity` | `1.0` | Particle scattering per metre (0 pure, 0.1 clear sea, 1 coastal, 5 murky) |
| `dissolved_absorption` | `[0.0, 0.0, 0.0]` | Dissolved organic matter absorption per metre, RGB (e.g. peat/tannin water) |
| `turbidity_absorption` | `0.05` | Particle absorption per metre per unit of turbidity |
| `backscatter_ratio` | `0.019` | Share of particle scattering that goes back toward the eye |
| `scatter_tint` | `true` | Tint the backscatter with the map's water hue |
| `bed_blur` | `0.25` | Blur of the bed seen through the water, cells per cell of path |
| `shore_swash` | `1.0` | How much waves move the waterline (0 is a still line) |
| `min_depth` | `0.03` | Water thinner than this (metres) counts as dry |

**Refraction and ripples**
| Key | Default | Meaning |
|---|---|---|
| `refraction` | `true` | Refract the eye ray at the surface (index 1.33) |
| `refraction_strength` | `1.0` | Scale of the refracted displacement |
| `ripples` | `true` | Interactive wave-equation ripples from units and splashes (client-side only) |
| `ripple_strength` | `1.0` | Disturbance height scale |
| `ripple_damping` | `0.8` | Share of a ripple's height lost per second |

**Wind waves, gusts, shelter** (generated; one of the three named exceptions to the art rule)
| Key | Default | Meaning |
|---|---|---|
| `wind_ripples` | `true` | FFT wind-wave cascades in the surface normal |
| `ripple_wind_scale` | `1.5` | Ripple wind, m/s per m/s of the game's wind |
| `ripple_calm` | `1.5` | Ripple wind with no game wind, m/s |
| `ripple_min_wavelength` / `ripple_max_wavelength` | `0.03` / `6.0` | Spectrum's soft cuts, metres |
| `gusts` | `true` | Drifting gust patches that scale the ripples |
| `gust_scale` | `12.0` | Patch size, metres |
| `gust_strength` | `0.7` | 0 is none, 1 goes from glassy to double |
| `gust_speed` | `0.5` | Drift, m/s per m/s of ripple wind |
| `shelter` | `true` | Fetch-limited waves: small water has short waves |

**Bed and shore**
| Key | Default | Meaning |
|---|---|---|
| `river_bed` | `true` | Repaint the painted water in the colour map as a bed of the map's own dry ground (cached on disk, see below) |
| `wet_sand` | `true` | Darken the terrain just above the waterline and give it some sheen |
| `wet_height` | `0.1` | Height of the wet band, cells |
| `wet_darken` | `0.35` | Darkening at the waterline (0 none, 1 black) |
| `wet_specular` | `0.5` | Wet sheen as a share of the water's |
| `wet_distance` | `1.5` | Sideways fade of the wet band, cells (at most 2) |

**Hand-tuned curve** (only with `physical = false`, except where noted)
| Key | Default | Meaning |
|---|---|---|
| `absorption` | `[1.2, 0.9, 0.7]` | Absorption per cell of eye path, RGB |
| `shallow_tint` | `0.3` | Water-colour share in the shallows |
| `deep_max` | `0.85` | Largest water-colour share |
| `surface_opacity` | `0.15` | Opacity of the surface's own colour |
| `shore_fade` | `0.15` | Depth over which reflections fade in |
| `surface_fade` | `0.3` | Depth over which surface colour and sheen fade in (all modes) |
| `wave_depth` | `0.5` | Depth at which the original wobble reaches full height (all modes) |
| `swell` | `0.1` | Share of the original z wobble kept (all modes) |
| `normal_strength` | `1.0` | Wobble slope in per-pixel normals (all modes) |

**Reflections and glint**
| Key | Default | Meaning |
|---|---|---|
| `reflection_strength` | `1.0` | Scale of reflections over the Fresnel term |
| `reflection_distortion` | `1.0` | How far waves shift a reflection |
| `reflection_blur` | `0.05` | Blur of reflections on rough water |
| `reflection_min` | `0.55` | (`physical = false`) Reflection share looking straight down |
| `fresnel_power` | `2.0` | (`physical = false`) Fresnel exponent |
| `specular` | `0.25` | Sun glint strength (0 is off) |
| `glint_sparkle` | `0.25` | Sparkle points at the highlight's fringe (0 is off) |
| `glint_facet` | `0.03` | Wave facet size, metres |
| `glint_lifetime` | `1.2` | Sparkle lifetime, seconds |
| `glint_size` | `1.5` | Sparkle radius, pixels |
| `shininess` | `64.0` | Specular exponent |
| `sheen_tint` | `0.0` | Tint of the glint by the map's light colour (0 white, 1 the light colour) |
| `light_fit_min_r2` | `0.5` | The light direction is fitted from the map's baked shading. Below this R², `light_fallback` is used |
| `light_fallback` | `[26.1, -134.3]` | `[elevation, azimuth]` in degrees, or `"off"` |
| `light_direction` | unset | An explicit `[x, y, z]` toward the light, in render space (y up). Overrides the fit |

Shipped per-map water tables: `[water.map.85tl]` and `[water.map.85tn]` (peat lake tannins).
The river-bed repaint is cached at `$XDG_CACHE_HOME/myth2/water-bed/` (else `~/.cache/...`),
keyed by a hash of its inputs (`water_bed.rs`).

---

## Sound (`[sound]`)

Read at startup (`settings.rs` and `mandrake_conf::sound_preset_flags`), shared across Myth II, The
Fallen Lords, and Myth III:

| Key | Default | Meaning | Flag that wins |
|---|---|---|---|
| `volume` | `1.0` | Master volume multiplier (0.0 silent, 1.0 original level) | `--master-volume` |
| `sound_3d` | `true` | 3D spatial panning and Doppler (overrides legacy `preferences/sound`). `false` uses 2D software panning and disables reverb; `"hrtf"` enables both 3D sound and binaural HRTF | `--3d-sound` (`on`/`off`/`hrtf`, `true`/`false`) |
| `hrtf` | `false` | Binaural HRTF headphone spatialization when `sound_3d` is on (inter-aural time delay, spherical head shadowing, and elevation/front-back pinna cues) | `--hrtf` (`on`/`off`, `true`/`false`), or `--3d-sound hrtf` |
| `reverb` | `"auto"` | EAX reverb when `sound_3d` is on: `"auto"` enables EAX reverb only for indoor/enclosed presets (`1..=14`, `21`), skipping unconfigured `0` and outdoor presets (`15..=20`) in both Myth II and Myth III; `"on"` enables full engine EAX reverb; `"off"` disables reverb while keeping 3D panning | `--reverb` (`auto`/`on`/`off`) |

---

## Client settings (`[display]` and `[net]`)

Module `settings.rs` (backed by `mandrake_conf::toml_patch`). The client writes these values itself,
and the player may edit them. Values are spliced into the existing text, so hand edits survive. The
client never writes the original game's preference files, and `settings::save_progress` refuses to
write inside the game directory.

| Key | Meaning | Flag that wins |
|---|---|---|
| `ui_zoom` | Interface zoom in percent: 100, 125, 150, 175, 200, 250, 300 or 400. Written by Ctrl +/- (which also updates an existing `[display] ui_scale` key in place so the new zoom persists on next launch) | `--ui-scale` |
| `resolution_scale` | 3D scene resolution scale (`25..=200`, `0.25..=2.0`, or `"native"`; default `100`). HUD and menus stay at native resolution | `--resolution-scale` |
| `fire` | `"enhanced"` or `"off"` (default `"off"`): opt-in HDR fire and explosion shader enhancement (bloom, heat ripple, embers/sparks, darkness-scaled world firelight) for Myth II and Myth III | `--fire` |
| `ao` | `"off"`, `"low"` (default; `"off"` when `sampling = "linear"`), or `"high"`: half-resolution depth-only terrain and model-base GTAO across Myth II, TFL, and Myth III (`"off"` in Original template, `"low"` in Modern-Retro). Live console cvars: `render.ao`, `render.ao_radius`, `render.ao_strength` | `--ao` |
| `detail_textures` | `true` draws a plugin's landscape detail textures (default off) | `--detail-textures` |
| `hd_sprites` | `true` substitutes a plugin's high-resolution sprite collections (`d256` tags; default off) | `--hd-sprites` |
| `async_streaming` | `true` (default) decodes terrain detail textures, HD sprites, and Myth III `txst` textures in background worker threads (chunked step fallback on `wasm32`) and schedules budgeted per-frame GPU uploads; `false` forces synchronous load-time/headless uploads. Configurable in launcher Display controls and live console cvar: `stream.enabled` | `--async-streaming` (`on`/`off`) |
| `stream_budget_mb` | Per-frame GPU upload budget in MiB for async asset streaming (`0.5..=64.0`, default `4.0`). Configurable in launcher Display controls and live console cvar: `stream.budget_mb` | `--stream-budget-mb` |
| `enhancement_packs` | Explicit list (or single string) of type-6 enhancement packs in precedence order, overriding automatic discovery and ranking (default `[]`: auto-discovers installed packs and auto-resolves conflicting detail texture packs against active plugins) | `--enhancement-packs` |
| `vsync` | `true` waits for the display refresh (default off) | `--vsync` |
| `ten_bit` | `true` requests a 10-bit surface (`Rgb10a2Unorm`) where offered (default on; browser always 8-bit) | `--ten-bit` |
| `hdr` | `"auto"` (default), `"on"`, or `"off"`: scRGB HDR surface output (`Rgba16Float`) on Windows HDR displays | `--hdr` |
| `fps_cap` | `"auto"` (default: monitor refresh minus 1, or 240 if unknown), a number, or `"off"` | `--fps-cap` |
| `fog`, `lighting` | Both games' look switches, as `--fog` (`on`, `off`, `engine`; `true`/`false`) and `--lighting`. Left out, each game keeps its default: Myth II fog by `--sampling` (on, `engine` with `linear`), TFL fog on (`engine` in TFL is TFL 1.5's fog: none), and lighting on in both games (maps without a `[lighting]` table remain unlit) | `--fog`, `--lighting` |
| `night_brightness` | Live night-map ambient brightness adjustment (`-50..=100`, step `10`, default `0`) while keeping real-time lights and cast shadows active. Persisted by `[` / `]` hotkeys and launcher Display controls | `--night-brightness` |
| `detail_shadows` | TFL only: `false` draws TFL 1.5's shadow bitmaps instead of Myth II 1.8.5's detail shadows (default on). Myth II always draws its detail shadows, as 1.8.5 does | `--detail-shadows` |
| `[display.tfl]` `smoothing` | `false` draws TFL tick by tick, as TFL 1.5 does. The default interpolates as Myth II does | none |
| `[display.tfl]` `sprite_interpolation` | `false` steps TFL locomotion frames as TFL 1.5 does. The default draws cached RIFE in-between frames (`F9` toggles in game; `M2_SPRITE_INTERP=0|1` overrides) | none |
| `[display.tfl]` `hover_frames` | `false` frames only the selection in TFL. The default also frames the unit under the pointer | none |
| `[display.tfl]` `sound_rules` | `"myth2"` (default: 5 one-shot channels, stereo background ambient, listener at camera) or `"tfl"` (TFL 1.5's 4 one-shot channels and 10-cell forward listener) | none |
| `[display.m3]` `ragdolls` | Myth III only: `true` (or `"on"`) enables opt-in client-side 6-DOF ragdoll death physics, detached tumbling weapons and shields, and blast physics on corpses (default `false`; off in Original, on in Modern-Retro). Does not affect simulation state, RNG, replays, or multiplayer | `--m3-ragdolls` (`on`/`off`, `true`/`false`, or bare `--m3-ragdolls`) |
| `allow_downloads` | `false` never downloads a game's missing plugins from a dedicated server (default `true`) | none |
| `plugin_download_max_mb` | Largest plugin download, MB (default 512) | none |
| `[plugins]` `auto_fetch` | `true` (default) resolves missing plugins against the curated registry in Saved Films, direct/LAN `MissingPlugins`, and `MetaserverRoom` joins (always asks for confirmation before downloading) | `--plugin-auto-fetch` (`on`/`off`) |
| `[plugins]` `registry_url` | HTTPS URL of a curated JSON or TOML plugin registry manifest (`schema_version = 1`; default `""`, disabling remote registry fetches; optional local `<config_dir>/plugin-registry.toml` sidecar still works) | `--plugin-registry` |
| `[plugins]` `allowed_hosts` | Host allowlist for registry manifests, plugin downloads, and HTTP redirects (default `["tain.totalcodex.net", "github.com", "objects.githubusercontent.com", "raw.githubusercontent.com"]`) | none |
| `[plugins]` `allow_peer_uploads` | `false` (default): opt-in toggle allowing a hosting Myth II lobby to offer and transfer active third-party `TYPE_PLUGIN` files to connecting Mandrake joiners over `M2PT` | `--allow-peer-plugin-uploads` (`on`/`off`) |
| `[hosting]` `upnp` | `true` (default; off in headless runs unless set): while hosting a Myth II, TFL or Myth III game, ask the router over UPnP to forward the game's TCP port to this machine ([networking.md](networking.md#automatic-port-forwarding)) | `--upnp` (`on`/`off`) |
| Invite & room CLI options | Direct invite deep-link and browser room entry (`mandrake_conf::invite_url`): `--open-url <mandrake://...>` (explicit confirmation before resolving over HTTPS and joining), `--room <CODE>` (browser `?room=CODE` launch) | `--open-url`, `--room` |
| In-game settings console startup | Start with the drop-down settings console (`dev_console/`) already open (`Shift+Backquote` (`~`) toggles interactively; also drawn in `--headless --screenshot` captures) | `--console-open` |
| `mandrake_conf::PRESET_KEYS` | All 22 `[display]` preset keys mapped to CLI flags (`ui_filter`, `ui_scale`, `resolution_scale`, `sprite_filter`, `sampling`, `lighting`, `night_brightness`, `fog`, `detail_shadows`, `water`, `water_maps`, `fire`, `ao`, `detail_textures`, `hd_sprites`, `async_streaming`, `stream_budget_mb`, `enhancement_packs`, `vsync`, `ten_bit`, `hdr`, `fps_cap`), plus `SOUND_PRESET_KEYS` and `M3_DISPLAY_PRESET_KEYS` | the flag of that name |
| `[experimental]` `m3_maps_in_myth2` | Off-by-default experimental option (`false`) enabling Myth III multiplayer maps inside Myth II (Mandrake-to-Mandrake only) | `--experimental-m3-maps` |
| `[net]` `name`, `team`, `address`, `port`, `icon`, `colors` | The player's network identity (and `[net.tfl]` for TFL, `[net.m3]` for Myth III): name and team (Latin-1, up to 31 bytes), last address and port, icon number, eight colour numbers. Stored in `net_profile.toml` (`settings::save_net_settings_to_profile`) | `--net-name` |
| `[net.metaserver]` / `[net.tfl.metaserver]` / `[net.m3.metaserver]` | Myth II, TFL, and Myth III metaserver settings stored in `net_profile.toml` (`settings::load_metaserver_settings` / `load_tfl_metaserver_settings`, plus `mandrake_conf::read_metaserver_host_overrides_from_dir`): `plugin` (Myth II type-7 metaserver plugin name), `login`, `save_password`, `password` (hex-encoded saved password when `save_password = true`, redacted in `Debug` output), `update_appearance`, `last_room`, `host_override` (optional `host[:port]` override, also editable in `mandrake-launcher` under the Advanced tab; when unset, TFL and Myth III default to `meta.bagrada.net`, and Myth II uses the active metaserver plugin or falls back to `meta.bagrada.net`) | `--metaserver-plugin`, `--metaserver-host` |

**Persistent multiplayer profile (`net_profile.toml`) & first-run import.** Multiplayer tables
(`[net]`, `[net.metaserver]`, `[net.tfl]`, `[net.tfl.metaserver]`, `[net.m3]`, `[net.m3.metaserver]`) are resolved in order:
`net_profile.toml` beside the active config file, then legacy tables in `mandrake.toml` (migrated
into `net_profile.toml` by `settings::migrate_legacy_net_profile_files`), then read-only first-run
import from Myth II's `preferences/networking`, `preferences/metaserver plugin`, and
`preferences/<plugin>` / `preferences/metaserver` (`mandrake_conf::myth2_net_prefs`). Preference
reads enforce filename traversal checks and bounded read limits, credentials are redacted from
`Debug` formatting (`Myth2MetaserverPrefs`, `MetaserverSettings`), and `net_profile.toml` is
written atomically with `0600` permissions on Unix (`config_store::write_replacing_private`).

In the config folder, `plugins.toml` (`mandrake_conf::PluginProfilesConfig`) stores named launcher
plugin profiles per game (`[myth2.profiles.<name>]`, `[tfl.profiles.<name>]`, and
`[myth3.profiles.<name>]`). Under `[tfl.profiles.<name>]`, `external_plugin` names an optional
single TFL external plugin `.gor` archive from `tags/plugins/` (omitted when unset/blank); when set,
the launcher passes `--tfl-plugin <NAME>` to activate that external plugin at startup for Single
Player (New Game, saves, films, HUD, and pause dialogs) and as the default Multiplayer plugin.

In the config folder, `progress.txt` holds the Myth II campaign progress
(`mandrake_session::Progress::to_text`), `m3-progress.txt` (`mandrake_session::m3::M3_PROGRESS_FILE`)
holds Myth III campaign progress (imported once from Myth III's `preferences/game`, read-only), and
TFL progress lives in its own file. On a first Myth II run with no `progress.txt`, progress is
imported once from the original game's `preferences/game 2`, read-only. Plugin downloads go to
`<config>/mandrake/downloads/`.

---

## Companion tool files (`launcher.toml` and `ballistic.toml`)

### Pre-game launcher (`launcher.toml` and `mandrake-launcher` CLI)

`mandrake-launcher` stores its own UI preferences and last-used game/preset state in
`<config_dir>/launcher.toml` under `[launcher]` (`crates/mandrake-launcher/src/launcher_state.rs`,
format-preservingly patched so comments and unknown keys survive):

| Key | Default | Values / meaning | Flag that wins |
|---|---|---|---|
| `ui_scale` | `100` | Launcher UI scale in percent (`75..=200`). Accepts an integer (`75`–`200`), percentage string (`"75%"`–`"200%"`), or decimal factor (`0.75`–`2.0`), with header/Advanced presets (`75, 100, 125, 150, 175, 200`) and `Ctrl`+`+`/`=` / `Ctrl`+`-` / `Ctrl`+`0` shortcuts | `--scale` |
| `theme` | `"system"` | Launcher color palette: `"system"`, `"light"`, or `"dark"` | `--theme` |
| `game` | `"soulblighter"` | Active game tab: `"soulblighter"` (Myth II), `"tfl"`, or `"myth3"` | — |
| `preset` | `"shipped:modernretro"` | Fallback selected preset (`"shipped:modernretro"`, `"shipped:original"`, or `"custom:<name>"`; bare `"modernretro"`, `"original"`, or `"<name>"` and legacy `last_preset` are also accepted on load) | — |
| `myth2_preset`, `tfl_preset`, `myth3_preset` | unset | Optional per-game default presets (`"shipped:..."` or `"custom:<name>"`) overriding `preset` when switching games | — |
| `extra_args` | `""` | Extra command-line flags appended when launching `mandrake` (one-off `Join Invite...` `--net-join` and `Replay Film...` `--replay` quick-launches append temporary session flags without modifying `extra_args`) | — |
| `report_url` | unset | Optional custom `mandrake-reports` HTTP(S) endpoint URL for opt-in bug/crash report submissions | — |
| `check_updates_on_startup` | `true` | Check GitHub Releases silently on launcher startup (`false` disables automatic checks) | — |
| `dismissed_update_tag` | unset | Optional release tag dismissed from the startup update banner | — |
| `bagrada_api_title` | `"mandrake"` | Bagrada Metaserver API v1 title slug (`^[a-z0-9][a-z0-9_-]{0,31}$`) used for device-code linking and room chat (`<config_dir>/bagrada_keys/<slug>.key`, written atomically with mode `0600` on Unix) | — |
| `bagrada_api_base` | unset (`"https://bagrada.net/rank-server"`) | Optional custom HTTPS Bagrada rank-server base URL override (omitted from `launcher.toml` when equal to the default) | — |
| `bagrada_last_instance` | unset | Last selected Bagrada room server `instance_id` in the Bagrada tab | — |
| `bagrada_account_collapsed` | unset (auto: `true` when linked, `false` when unlinked) | Explicit collapsed (`true`) or expanded (`false`) state of the Bagrada tab's *Account Link & Room Connection* card (omitted until manually toggled or account linking completes) | — |

`mandrake-launcher` command-line options (`crates/mandrake-launcher/src/lib.rs`):

- `--config-dir <DIR>`: use `<DIR>` as the configuration directory (housing `mandrake.toml`,
  `launcher.toml`, `net_profile.toml`, and custom `mandrake.<name>.toml` presets).
- `--scale <PCT>`: override the launcher UI scale for the session (`75%`–`200%`, `75`–`200`, or
  `0.75`–`2.0`).
- `--theme <system|light|dark>`: override the launcher theme for the session.
- `--report-crash <PATH>`: open the launcher directly into the crash-report review modal for a
  pending crash bundle written by `mandrake`.
- `--capture-tabs <DIR>`: render diagnostic PNG snapshots of launcher tabs into `<DIR>` and exit.

`mandrake-launcher` also discovers `mandrake-ballistic` (`MANDRAKE_BALLISTIC_BIN`, beside
`mandrake-launcher`, inside `Mandrake Ballistic.app` / `Mandrake.app` on macOS, or on `PATH`) so
Myth II Studio / Preset Studio and Myth III Editor can be opened from Games & Folders, Per-Map
Options, or the Plugins inspector (forwarding `--game`, `--m2-data`, `--m3-data`, `--theme`, and
optional `--plugin`). Its Bagrada tab (`bagrada_api/`) provides a live multi-title Bagrada
Metaserver API v1 lobby for browsing rooms, linking an account via device code, chatting/whispering,
and launching straight into Myth II, TFL, or Myth III rooms and hosted games while staying
connected in companion mode, and its footer and Advanced tab also provide one-off `Join Invite...`
(`mandrake://join/...`, `mandrake://tcp/...`, `https://<host>/join/<room>`, `https://<host>/?room=<room>`,
or direct `<host>:<port>`, with explicit confirmation and SSRF-safe HTTPS `/api/rooms/<room>`
resolution) and `Replay Film...` quick-launching without altering `extra_args`.

### Map, preset, and tag editor (`ballistic.toml`)

`ballistic.toml` stores `mandrake-ballistic` workspace preferences under `[ballistic]` (`theme`,
`editor_game` = `"myth3"` | `"myth2"`, `m2_target_mode`, `myth2_dir`; overridden per invocation by
`--game`, `--m2-data`, `--m2-target`, `--theme`).

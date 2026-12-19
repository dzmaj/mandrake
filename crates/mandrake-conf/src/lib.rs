pub mod controls;
pub mod controls_tfl;
pub mod invite_url;
pub mod myth2_input_prefs;
pub mod myth2_net_prefs;
pub mod per_map;
pub mod plugin_settings;
pub mod plugins;
pub mod preferences;
pub mod toml_patch;

pub const DEFAULT_CONF_TOML: &str = include_str!("../../mandrake-client/mandrake.default.toml");
pub const ORIGINAL_TEMPLATE_TOML: &str =
    include_str!("../../mandrake-client/mandrake.original.toml");
pub const MODERNRETRO_TEMPLATE_TOML: &str =
    include_str!("../../mandrake-client/mandrake.modernretro.toml");
pub const LEFT_HANDED_TOML: &str = include_str!("../../mandrake-client/controls.left_handed.toml");

pub use controls::{
    ActionGroup, Binding, CapsLock, ControlAction, ControlOptions, Controls, ControlsConfig,
    ControlsProfile, ControlsSet, DEFAULT_CONTROLS_TOML, Diagnostic, HeldKeys, HorizMouseMovement,
    KEY_NAMES, LEFT_HANDED_CAMERA_BINDINGS, LayoutPreset, Modifiers, MouseWheel, MythKey, PRESETS,
    RIGHT_HANDED_CAMERA_BINDINGS, RightClick, TFL_PRESETS, format_binding_list, line_of,
    read_controls_profile, read_controls_set, write_controls_profile, write_controls_set,
};
pub use invite_url::{
    INVITE_SCHEME, InviteTarget, InviteUrlError, MAX_INVITE_URL_LEN, MAX_ROOM_CODE_LEN,
    MIN_ROOM_CODE_LEN, RoomApiResolution, format_authority, format_host_port,
    format_room_invite_links, parse_room_api_error_message, parse_room_api_json,
    validate_invite_host, validate_room_code,
};
pub use myth2_input_prefs::{Myth2InputPrefs, Myth2InputSet, parse_myth2_input_prefs};
pub use myth2_net_prefs::{
    Myth2MetaserverPrefs, Myth2NetworkingPrefs, parse_myth2_metaserver_prefs,
    parse_myth2_networking_prefs,
};
pub use per_map::{
    ALLOWED_PER_MAP_TABLES, AppendBlockResult, MapEntry, PerMapBlockKind, PerMapError, PerMapGame,
    SHIPPED_DEFAULT_CONF_TOML, append_map_block, extract_per_map_toml, fallback_maps,
    generate_map_block, has_map_block, merge_per_map_toml, shipped_per_map_defaults,
    sort_map_entries, validate_per_map_toml,
};
pub use plugin_settings::{
    PluginsSettings, parse_plugin_registry_manifest, parse_plugins_table, read_plugins_settings,
    write_plugins_settings,
};
#[cfg(not(target_arch = "wasm32"))]
pub use plugin_settings::{read_plugins_settings_file, write_plugins_settings_file};
pub use plugins::{
    AddonChoice, DEFAULT_PROFILE_NAME, EnhancementMode, M3PluginProfile, Myth2PluginProfile,
    PLUGINS_CONFIG_FILENAME, PluginGame, PluginProfilesConfig, TflPluginProfile,
};
pub use preferences::{
    ASYNC_STREAMING_DEFAULT, AoPref, CutsceneFilterPref, EnhancedWaterPref, FirePref, FogPref,
    FpsCapPref, HRTF_DEFAULT, HdrPref, MenuArtPref, NIGHT_BRIGHTNESS_DEFAULT, NIGHT_BRIGHTNESS_MAX,
    NIGHT_BRIGHTNESS_MIN, NIGHT_BRIGHTNESS_STEP, PreferencesPreset, PreferencesState, PresetId,
    RESOLUTION_SCALE_DEFAULT, RESOLUTION_SCALE_MAX, RESOLUTION_SCALE_MIN, ReverbPref,
    SOUND_3D_DEFAULT, STREAM_BUDGET_TENTHS_DEFAULT, STREAM_BUDGET_TENTHS_MAX,
    STREAM_BUDGET_TENTHS_MIN, SamplingPref, ShippedPreset, SpriteFilterPref, TflSelectionPref,
    TflSoundRulesPref, TflStatusBarPref, UI_ZOOM_LEVELS, UiFilterPref, UiScalePref,
    clamp_night_brightness, compute_configured_water_maps, custom_preset_filename,
    extract_display_water_maps, extract_water_map_ids, format_night_brightness_label,
    is_launcher_shipped_preset_path, parse_custom_preset_filename, parse_night_brightness_item,
    parse_night_brightness_str, parse_resolution_scale_item, parse_resolution_scale_str,
    parse_stream_budget_tenths_item, read_preferences, read_resolution_scale,
    shipped_base_preferences, shipped_preset_for_path, shipped_water_map_ids, snap_zoom_pct,
    step_night_brightness, sync_configured_water_maps_after_per_map, validate_custom_name,
    write_preferences, write_resolution_scale,
};
pub use toml_patch::{
    ConfiguredGamePaths, ExperimentalConfig, Header, HostingConfig, M3_DISPLAY_PRESET_KEYS,
    MetaserverHostOverrides, Moved, NET_PROFILE_HEADER, NET_PROFILE_NAME, NEW_FILE_HEADER,
    OLD_LOOK_KEYS, PRESET_KEYS, SOUND_PRESET_KEYS, TablePath, TableSlice, Value, header_line,
    key_repr, line_number_at, lines_by_header, m3_display_preset_flags, merge_missing_tables,
    nested, parse_experimental_table, parse_hosting_table, preset_flags, read_experimental_config,
    read_game_paths, read_metaserver_host_overrides, remove_keys, shipped_table, slice_table,
    sorted_headers, sound_preset_flags, split_table, table_at, table_text, toml_string,
    validate_metaserver_host_override, with_new_look_keys, with_table_of, with_values,
    write_experimental_config, write_metaserver_host_overrides, written_inline,
};

#[cfg(not(target_arch = "wasm32"))]
pub use toml_patch::{
    read_experimental_config_file, read_metaserver_host_overrides_from_dir, remove_file_keys,
    set_file_values, write_experimental_config_file, write_metaserver_host_overrides_file,
    write_replacing, write_replacing_private,
};

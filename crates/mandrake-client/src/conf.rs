use crate::args::Args;
use clap::Parser;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

#[cfg(test)]
pub use mandrake_conf::with_table_of;
pub use mandrake_conf::{
    DEFAULT_CONF_TOML, MODERNRETRO_TEMPLATE_TOML as MODERNRETRO_CONF_TOML, Moved, TablePath, Value,
    m3_display_preset_flags, nested, preset_flags, shipped_table, sound_preset_flags, with_values,
};

pub const DEFAULT_NAME: &str = "mandrake.toml";

pub fn portable_config_dir() -> Option<PathBuf> {
    if cfg!(test) || cfg!(target_arch = "wasm32") {
        return None;
    }
    mandrake_common::data_dirs::portable_exe_dir()
}

pub fn default_path() -> Option<PathBuf> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        mandrake_common::user_dirs::resolve_portable_or_os_config_dir(
            crate::user_dirs::config_dir(),
            !cfg!(test),
        )
        .map(|dir| dir.join(DEFAULT_NAME))
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::user_dirs::config_file(DEFAULT_NAME)
    }
}

pub fn plugins_settings_path(conf_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = conf_path {
        if let Some(dir) = mandrake_common::user_dirs::config_dir_from_conf_path(path) {
            return Some(dir.join(DEFAULT_NAME));
        }
        return Some(path.to_path_buf());
    }
    default_path()
}

pub fn resolve_in(conf: &Path, folder: Option<&Path>) -> PathBuf {
    let bare = conf.parent().is_some_and(|p| p.as_os_str().is_empty());
    match folder {
        Some(folder) if bare => folder.join(conf),
        _ => conf.to_path_buf(),
    }
}

pub fn resolve(conf: &Path) -> PathBuf {
    let bare = conf.parent().is_some_and(|p| p.as_os_str().is_empty());
    if bare && let Some(dir) = portable_config_dir() {
        let beside = dir.join(conf);
        if crate::config_store::is_file(&beside) {
            return beside;
        }
    }
    resolve_in(conf, crate::user_dirs::config_dir().as_deref())
}

pub fn ensure_default_conf(conf: Option<&Path>, headless: bool) {
    if conf.is_some() || headless || cfg!(test) || cfg!(target_arch = "wasm32") {
        return;
    }
    let Some(path) = default_path() else {
        return;
    };
    if crate::config_store::is_file(&path) {
        return;
    }
    migrate(None);
    if crate::config_store::is_file(&path) {
        return;
    }
    if let Err(e) = crate::config_store::write(&path, MODERNRETRO_CONF_TOML) {
        eprintln!("settings: cannot create {}: {e}", path.display());
    }
}

pub fn to_read(conf: Option<&Path>, headless: bool) -> Option<PathBuf> {
    match conf {
        Some(path) => Some(path.to_path_buf()),
        None if headless => None,
        None => default_path().filter(|p| crate::config_store::is_file(p)),
    }
}

static IN_USE: RwLock<Option<PathBuf>> = RwLock::new(None);
static HEADLESS_NO_CONF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_in_use(conf: Option<PathBuf>) {
    if conf.is_some() {
        set_headless_no_conf(false);
    }
    if let Ok(mut in_use) = IN_USE.write() {
        *in_use = conf;
    }
}

pub fn set_headless_no_conf(headless_no_conf: bool) {
    HEADLESS_NO_CONF.store(headless_no_conf, std::sync::atomic::Ordering::Relaxed);
}

pub fn persist_imported_profile(conf: Option<&Path>, headless: bool) -> bool {
    !(headless && conf.is_none())
}

pub fn allows_profile_import_persistence() -> bool {
    !HEADLESS_NO_CONF.load(std::sync::atomic::Ordering::Relaxed)
        || IN_USE.read().ok().is_some_and(|c| c.is_some())
}

pub fn in_use() -> Option<PathBuf> {
    IN_USE
        .read()
        .ok()
        .and_then(|c| c.clone())
        .or_else(default_path)
}

#[cfg(test)]
pub(crate) struct TestInUseGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: Option<PathBuf>,
    prev_headless_no_conf: bool,
}

#[cfg(test)]
impl TestInUseGuard {
    pub(crate) fn set(path: Option<PathBuf>) -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = IN_USE.read().ok().and_then(|c| c.clone());
        let prev_headless_no_conf = HEADLESS_NO_CONF.load(std::sync::atomic::Ordering::Relaxed);
        set_in_use(path);
        Self {
            _lock: lock,
            prev,
            prev_headless_no_conf,
        }
    }
}

#[cfg(test)]
impl Drop for TestInUseGuard {
    fn drop(&mut self) {
        if let Ok(mut in_use) = IN_USE.write() {
            *in_use = self.prev.take();
        }
        set_headless_no_conf(self.prev_headless_no_conf);
    }
}

pub fn table_text(text: &str, table: TablePath) -> String {
    match mandrake_conf::slice_table(text, table) {
        mandrake_conf::TableSlice::Text(out) => out,
        mandrake_conf::TableSlice::InlineTable => {
            eprintln!(
                "settings: `{}` is written inline or with dotted keys; write it as a [{}] table. \
                 Its shipped values are used",
                table.join("."),
                table.join(".")
            );
            String::new()
        }
    }
}

pub fn read_table(path: &Path, table: TablePath) -> std::io::Result<String> {
    crate::config_store::read_to_string(path).map(|text| table_text(&text, table))
}

pub fn load_table<T>(
    path: Option<PathBuf>,
    table: TablePath,
    defaults: impl FnOnce() -> T,
    parse: impl FnOnce(&str, &str) -> (T, Vec<crate::controls::Diagnostic>),
) -> (T, Option<PathBuf>, Vec<crate::controls::Diagnostic>) {
    let Some(path) = path else {
        return (defaults(), None, Vec::new());
    };
    match read_table(&path, table) {
        Ok(text) => {
            let (settings, diags) = parse(&text, &path.display().to_string());
            (settings, Some(path), diags)
        }
        Err(e) => (
            defaults(),
            None,
            vec![crate::controls::Diagnostic {
                source: path.display().to_string(),
                line: None,
                message: format!("cannot read settings file: {e}; using the defaults"),
            }],
        ),
    }
}

const NEW_FILE_HEADER: &str = "# Myth II source port settings, merged over the shipped ones \
(mandrake --write-default-conf FILE writes them all,\n# with their comments). The client writes \
the control bar, Ctrl +/- zoom and the multiplayer name here.\n";

pub fn patch_file(
    path: &Path,
    edit: impl FnOnce(&str) -> Result<String, String>,
) -> Result<(), String> {
    let (text, exists) = match crate::config_store::read_to_string(path) {
        Ok(text) => (text, true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (NEW_FILE_HEADER.to_owned(), false),
        Err(e) => return Err(e.to_string()),
    };
    let new = edit(&text)?;
    if exists && new == text {
        return Ok(());
    }
    crate::config_store::write_replacing(path, "toml.new", &new).map_err(|e| e.to_string())
}

pub fn set_values(path: &Path, table: TablePath, values: &[(&str, Value)]) -> Result<(), String> {
    patch_file(path, |text| with_values(text, table, values))
}

pub fn with_new_look_keys(text: &str) -> Option<(String, Vec<Moved>)> {
    match mandrake_conf::with_new_look_keys(text) {
        Ok(result) => result,
        Err(e) => {
            eprintln!("settings: the old keys can't be converted ({e}); they are not read");
            None
        }
    }
}

pub fn validate_open_url_argv(words: &[OsString]) -> Result<(), String> {
    let has_open_url = words.iter().skip(1).any(|arg| {
        let s = arg.to_string_lossy();
        s == "--open-url" || s.starts_with("--open-url=")
    });
    if !has_open_url {
        return Ok(());
    }
    let valid_two = words.len() == 2
        && words[1]
            .to_str()
            .is_some_and(|s| s.starts_with("--open-url=") && s.len() > "--open-url=".len());
    let valid_three = words.len() == 3
        && words[1].to_str() == Some("--open-url")
        && words[2].to_str().is_some_and(|s| !s.is_empty());
    if valid_two || valid_three {
        Ok(())
    } else {
        Err("--open-url must be passed as the sole command-line option".to_owned())
    }
}

pub fn parse_args(words: Vec<OsString>) -> Result<Args, clap::Error> {
    use clap::{CommandFactory, FromArgMatches};
    if let Err(msg) = validate_open_url_argv(&words) {
        return Err(clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            msg + "\n",
        ));
    }
    let fail =
        |message: String| clap::Error::raw(clap::error::ErrorKind::ValueValidation, message + "\n");
    let matches = Args::command().try_get_matches_from(&words)?;
    let mut args = Args::from_arg_matches(&matches)?;
    if args.check_preset_requested() {
        if args.check_preset_paths().is_empty() {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::MissingRequiredArgument,
                "--check-preset requires at least one preset file path\n",
            ));
        }
        return Ok(args);
    }
    args.conf = args.conf.as_deref().map(resolve);
    if let Some(path) = &args.conf
        && !crate::config_store::is_file(path)
    {
        return Err(fail(format!("--conf: {}: no such file", path.display())));
    }
    let headless = args.is_headless();
    set_headless_no_conf(headless && args.conf.is_none());
    ensure_default_conf(args.conf.as_deref(), headless);
    let Some(path) = to_read(args.conf.as_deref(), headless) else {
        mandrake_common::data_dirs::set_from_settings(None, None);
        apply_plugin_cli_overrides(&mut args);
        return Ok(args);
    };
    let text = crate::config_store::read_to_string(&path)
        .map_err(|e| fail(format!("--conf: {}: {e}", path.display())))?;
    let text = match with_new_look_keys(&text) {
        Some((new, moved)) => {
            let written = !headless
                && match crate::config_store::write_replacing(&path, "toml.new", &new) {
                    Ok(()) => true,
                    Err(e) => {
                        eprintln!("settings: cannot rewrite {}: {e}", path.display());
                        false
                    }
                };
            println!("{}", old_keys_notice(&path, &moved, written));
            new
        }
        None => text,
    };
    let (game, problems) = parse_game(&table_text(&text, &["game"]), path.parent());
    for p in problems {
        eprintln!("game: {}: {p}; left out", path.display());
    }
    let (experimental, exp_problems) =
        mandrake_conf::parse_experimental_table(&table_text(&text, &["experimental"]));
    for p in exp_problems {
        eprintln!("experimental: {}: {p}; left out", path.display());
    }
    let (hosting, hosting_problems) =
        mandrake_conf::parse_hosting_table(&table_text(&text, &["hosting"]));
    for p in hosting_problems {
        eprintln!("hosting: {}: {p}; left out", path.display());
    }
    let plugins_slice = table_text(&text, &["plugins"]);
    let plugins_table_empty = toml_edit::Document::parse(plugins_slice.clone())
        .ok()
        .is_some_and(|doc| doc.as_table().is_empty());
    let (plugins_cfg, plugins_problems, plugins_source) = if !plugins_table_empty {
        let (cfg, problems) = mandrake_conf::parse_plugins_table(&plugins_slice);
        (cfg, problems, path.clone())
    } else if let Some(fallback_path) =
        plugins_settings_path(Some(&path)).filter(|p| p != &path && crate::config_store::is_file(p))
        && let Ok(fallback_text) = crate::config_store::read_to_string(&fallback_path)
    {
        let (cfg, problems) =
            mandrake_conf::parse_plugins_table(&table_text(&fallback_text, &["plugins"]));
        (cfg, problems, fallback_path)
    } else {
        let (cfg, problems) = mandrake_conf::parse_plugins_table(&plugins_slice);
        (cfg, problems, path.clone())
    };
    for p in plugins_problems {
        eprintln!("plugins: {}: {p}; left out", plugins_source.display());
    }
    mandrake_common::data_dirs::set_from_settings(game.myth2_data.clone(), game.tfl_data.clone());
    mandrake_common::data_dirs::set_myth3_from_settings(game.myth3_data.clone());
    let display = table_text(&text, &["display"]);
    let (flags, problems) = preset_flags(&display);
    for p in problems {
        eprintln!("display: {}: {p}; left out", path.display());
    }
    let m3_display = table_text(&text, &["display", "m3"]);
    let (m3_flags, m3_problems) = m3_display_preset_flags(&m3_display);
    for p in m3_problems {
        eprintln!("display.m3: {}: {p}; left out", path.display());
    }
    let sound = table_text(&text, &["sound"]);
    let (sound_flags, sound_problems) = sound_preset_flags(&sound);
    for p in sound_problems {
        eprintln!("sound: {}: {p}; left out", path.display());
    }
    let program = words.first().cloned().unwrap_or_else(|| "mandrake".into());
    let mut taken: Vec<OsString> = Vec::new();
    let mut from_conf = Vec::new();
    for (section, section_flags) in [
        ("display", flags),
        ("display.m3", m3_flags),
        ("sound", sound_flags),
    ] {
        for (id, [flag, word]) in section_flags {
            if matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine)
                || (id == "enhancement_packs"
                    && matches.value_source("enhancement_pack")
                        == Some(clap::parser::ValueSource::CommandLine))
                || (id == "hrtf"
                    && matches.value_source("sound_3d")
                        == Some(clap::parser::ValueSource::CommandLine)
                    && matches.get_one::<crate::args::Sound3d>("sound_3d")
                        == Some(&crate::args::Sound3d::Hrtf))
            {
                continue;
            }
            let one = [program.clone(), flag.clone().into(), word.clone().into()];
            match Args::try_parse_from(one) {
                Ok(_) => {
                    taken.extend([flag.into(), word.into()]);
                    from_conf.push(id);
                }
                Err(e) => eprintln!(
                    "{section}: {}: `{id}` = {word:?}: {}; left out",
                    path.display(),
                    e.kind()
                ),
            }
        }
    }
    if !taken.is_empty() {
        let conf = args.conf.take();
        let mut all = vec![program];
        all.extend(taken);
        all.extend(words.into_iter().skip(1));
        args = Args::try_parse_from(all)?;
        args.conf = conf;
        args.from_conf = from_conf;
    }
    let given = |id| matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine);
    if !given("experimental_m3_maps") && experimental.m3_maps_in_myth2 {
        args.experimental_m3_maps = true;
    }
    if !given("game") && game.game.is_some() {
        args.game = game.game;
    }
    if !given("archive") {
        args.archive = crate::args::default_archive();
    }
    args.plugins_settings = plugins_cfg;
    args.hosting = hosting;
    apply_plugin_cli_overrides(&mut args);
    Ok(args)
}

fn apply_plugin_cli_overrides(args: &mut Args) {
    if let Some(url) = &args.plugin_registry {
        args.plugins_settings.registry_url = url.trim().to_owned();
    }
    if let Some(auto) = args.plugin_auto_fetch {
        args.plugins_settings.auto_fetch = auto == crate::args::PluginAutoFetch::On;
    }
    if let Some(peer_uploads) = args.allow_peer_plugin_uploads {
        args.plugins_settings.allow_peer_uploads = peer_uploads == crate::args::PluginAutoFetch::On;
    }
}

pub fn old_keys_notice(path: &Path, moved: &[Moved], written: bool) -> String {
    let what: Vec<String> = moved
        .iter()
        .map(|(old, new)| match new {
            Some(new) => format!("{old} is now {new}"),
            None => format!("{old} is dropped (the new key is set)"),
        })
        .collect();
    let done = if written {
        "rewritten in place"
    } else {
        "read so; the file is rewritten the next time the client starts in a window with it"
    };
    format!(
        "settings: {}: old keys: {} ([display] fog, lighting and detail_shadows are both games'; \
         [display.tfl] smoothing and hover_frames TFL's); {done}",
        path.display(),
        what.join(", ")
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GameTable {
    pub game: Option<mandrake_tag::tfl::Game>,
    pub myth2_data: Option<PathBuf>,
    pub tfl_data: Option<PathBuf>,
    pub myth3_data: Option<PathBuf>,
}

pub fn game_folder(value: &str, folder: Option<&Path>, home: Option<&Path>) -> PathBuf {
    mandrake_common::user_dirs::expand_path_value(value, folder, home)
}

pub fn parse_game(text: &str, folder: Option<&Path>) -> (GameTable, Vec<String>) {
    let mut table = GameTable::default();
    let mut problems = Vec::new();
    let doc = match toml_edit::Document::parse(text.to_owned()) {
        Ok(doc) => doc,
        Err(e) => {
            problems.push(format!("not TOML: {}", e.message().trim()));
            return (table, problems);
        }
    };
    let home = crate::user_dirs::pictures_home_from(|name| std::env::var_os(name), cfg!(windows))
        .map(PathBuf::from);
    let dir = |value: &str| game_folder(value, folder, home.as_deref());
    for (key, item) in doc.as_table().iter() {
        let word = item.as_str().filter(|w| !w.is_empty());
        match (key, word) {
            ("game", Some(w)) => match crate::args::parse_game(w) {
                Ok(game) => table.game = Some(game),
                Err(e) => problems.push(format!("`game`: {e}")),
            },
            ("myth2_data", Some(w)) => table.myth2_data = Some(dir(w)),
            ("tfl_data", Some(w)) => table.tfl_data = Some(dir(w)),
            ("myth3_data", Some(w)) => table.myth3_data = Some(dir(w)),
            ("game" | "myth2_data" | "tfl_data" | "myth3_data", None) => {
                problems.push(format!("`{key}` must be a non-empty string"))
            }
            _ => problems.push(format!(
                "unknown key `{key}` (expected game, myth2_data, tfl_data or myth3_data)"
            )),
        }
    }
    (table, problems)
}

const OLD_FILES: [(&str, TablePath); 7] = [
    ("interface.toml", &["interface"]),
    ("controls.toml", &["controls"]),
    ("fog.toml", &["fog"]),
    ("lighting.toml", &["lighting"]),
    ("water.toml", &["water"]),
    ("settings.toml", &["display"]),
    ("tfl/controls.toml", &["tfl", "controls"]),
];

pub fn migrated(folder: &Path) -> Option<(String, Vec<&'static str>)> {
    let mut out = String::from(
        "# Myth II source port settings, built once from the old files of this folder,\n\
         # which are no longer read. mandrake --write-default-conf FILE writes every setting with\n\
         # its shipped value and comments.\n",
    );
    let mut taken = Vec::new();
    for (name, table) in OLD_FILES {
        let path = folder.join(name);
        let Ok(text) = crate::config_store::read_to_string(&path) else {
            continue;
        };
        match nested(&text, table) {
            Some(part) => {
                out.push_str(&format!("\n# From {name}.\n"));
                out.push_str(&part);
                taken.push(name);
            }
            None => eprintln!(
                "settings: {}: not TOML; left out of {DEFAULT_NAME}",
                path.display()
            ),
        }
    }
    if taken.is_empty() {
        return None;
    }
    if toml_edit::Document::parse(out.clone()).is_err() {
        eprintln!("settings: the old files don't make one {DEFAULT_NAME}; not built");
        return None;
    }
    Some((out, taken))
}

pub fn migrate(conf: Option<&Path>) {
    if conf.is_some() {
        return;
    }
    let (Some(path), Some(folder)) = (default_path(), crate::user_dirs::config_dir()) else {
        return;
    };
    if crate::config_store::is_file(&path) {
        return;
    }
    let Some((text, taken)) = migrated(&folder) else {
        return;
    };
    match crate::config_store::write(&path, &text) {
        Ok(()) => println!(
            "settings: built {} from {} (they are no longer read; they stay where they are)",
            path.display(),
            taken.join(", ")
        ),
        Err(e) => eprintln!("settings: cannot write {}: {e}", path.display()),
    }
}

pub fn write_defaults(path: &Path) -> std::io::Result<()> {
    crate::config_store::write(path, DEFAULT_CONF_TOML)
}

pub(crate) mod layered;
pub(crate) mod presets;

#[cfg(test)]
mod tests;

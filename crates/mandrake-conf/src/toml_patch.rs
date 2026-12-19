use std::path::{Path, PathBuf};

use crate::DEFAULT_CONF_TOML;

pub const NEW_FILE_HEADER: &str = "# Mandrake settings, merged over the shipped defaults.\n";
pub const NET_PROFILE_NAME: &str = "net_profile.toml";
pub const NET_PROFILE_HEADER: &str =
    "# Multiplayer profile and metaserver credentials, shared across presets.\n";

pub type TablePath<'a> = &'a [&'a str];

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Ints(Vec<i64>),
    Strs(Vec<String>),
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::Str(v.to_owned())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::Str(v)
    }
}

impl Value {
    pub fn repr(&self) -> String {
        match self {
            Self::Bool(b) => b.to_string(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => {
                let normalized = if *f == 0.0 { 0.0 } else { *f };
                let mut s = format!("{normalized:.4}");
                while s.ends_with('0') && s.split_once('.').is_some_and(|(_, frac)| frac.len() > 2)
                {
                    s.pop();
                }
                s
            }
            Self::Str(s) => toml_string(s),
            Self::Ints(v) => {
                let items: Vec<String> = v.iter().map(i64::to_string).collect();
                format!("[{}]", items.join(", "))
            }
            Self::Strs(v) => {
                let items: Vec<String> = v.iter().map(|s| toml_string(s)).collect();
                format!("[{}]", items.join(", "))
            }
        }
    }
}

pub fn toml_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn key_repr(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare {
        key.to_owned()
    } else {
        toml_string(key)
    }
}

pub fn header_line(path: &[String], array: bool) -> String {
    let keys: Vec<String> = path.iter().map(|k| key_repr(k)).collect();
    if array {
        format!("[[{}]]", keys.join("."))
    } else {
        format!("[{}]", keys.join("."))
    }
}

pub fn written_inline(doc: &toml_edit::Table, table: TablePath) -> bool {
    let mut at = doc;
    for key in table {
        match at.get(key) {
            Some(toml_edit::Item::Table(t)) => {
                if t.is_dotted() {
                    return true;
                }
                at = t;
            }
            Some(toml_edit::Item::Value(_)) => return true,
            _ => return false,
        }
    }
    false
}

pub struct Header {
    pub start: usize,
    pub end: usize,
    pub path: Vec<String>,
    pub array: bool,
}

fn collect_headers(table: &toml_edit::Table, path: &mut Vec<String>, out: &mut Vec<Header>) {
    for (key, item) in table.iter() {
        path.push(key.to_owned());
        match item {
            toml_edit::Item::Table(t) => {
                if let Some(span) = t.span().filter(|_| !t.is_implicit() && !t.is_dotted()) {
                    out.push(Header {
                        start: span.start,
                        end: span.end,
                        path: path.clone(),
                        array: false,
                    });
                }
                collect_headers(t, path, out);
            }
            toml_edit::Item::ArrayOfTables(a) => {
                for t in a.iter() {
                    if let Some(span) = t.span() {
                        out.push(Header {
                            start: span.start,
                            end: span.end,
                            path: path.clone(),
                            array: true,
                        });
                    }
                    collect_headers(t, path, out);
                }
            }
            _ => {}
        }
        path.pop();
    }
}

pub fn sorted_headers(doc: &toml_edit::Table) -> Vec<Header> {
    let mut found = Vec::new();
    collect_headers(doc, &mut Vec::new(), &mut found);
    found.sort_by_key(|h| h.start);
    found
}

pub fn lines_by_header<'t, 'h>(
    text: &'t str,
    found: &'h [Header],
) -> impl Iterator<Item = (&'t str, Option<&'h Header>, bool)> {
    let mut next = 0;
    let mut offset = 0;
    let mut current: Option<&Header> = None;
    text.split_inclusive('\n').map(move |line| {
        let end = offset + line.len();
        let mut own = false;
        while next < found.len() && found[next].start < end {
            current = Some(&found[next]);
            own = true;
            next += 1;
        }
        offset = end;
        (line, current, own)
    })
}

pub fn line_number_at(text: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(text.len());
    text[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

pub fn table_at<'a>(
    doc: &'a toml_edit::Document<String>,
    path: &[&str],
) -> Option<&'a toml_edit::Table> {
    let mut at = doc.as_table();
    for seg in path {
        at = at.get(seg)?.as_table()?;
    }
    Some(at)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableSlice {
    Text(String),
    InlineTable,
}

pub fn slice_table(text: &str, table: TablePath) -> TableSlice {
    let Ok(doc) = toml_edit::Document::parse(text.to_owned()) else {
        return TableSlice::Text(text.to_owned());
    };
    if written_inline(doc.as_table(), table) {
        return TableSlice::InlineTable;
    }
    let found = sorted_headers(doc.as_table());
    let ours =
        |path: &[String]| path.len() >= table.len() && path.iter().zip(table).all(|(a, b)| a == b);
    let mut out = String::with_capacity(text.len());
    for (line, header, own) in lines_by_header(text, &found) {
        let newline = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let keep = header.map_or(table.is_empty(), |h| ours(&h.path));
        match header {
            Some(h) if own => {
                if keep && h.path.len() > table.len() {
                    out.push_str(&header_line(&h.path[table.len()..], h.array));
                }
            }
            _ if keep => out.push_str(line.trim_end_matches(['\r', '\n'])),
            _ => {}
        }
        out.push_str(newline);
    }
    TableSlice::Text(out)
}

pub fn table_text(text: &str, table: TablePath) -> String {
    match slice_table(text, table) {
        TableSlice::Text(out) => out,
        TableSlice::InlineTable => String::new(),
    }
}

pub fn shipped_table(table: TablePath) -> String {
    table_text(DEFAULT_CONF_TOML, table)
}

pub fn split_table(text: &str, table: &str) -> Option<(String, String)> {
    let doc = toml_edit::Document::parse(text.to_owned()).ok()?;
    let found = sorted_headers(doc.as_table());
    let (mut ours, mut rest) = (String::new(), String::new());
    for (line, header, _) in lines_by_header(text, &found) {
        let ours_line = header.is_some_and(|h| h.path.first().is_some_and(|k| k == table));
        let to = if ours_line { &mut ours } else { &mut rest };
        to.push_str(line);
        if !line.ends_with('\n') {
            to.push('\n');
        }
    }
    Some((ours, rest))
}

fn table_like_at<'a>(
    doc: &'a toml_edit::Document<String>,
    path: TablePath,
) -> Option<&'a dyn toml_edit::TableLike> {
    let mut at: &dyn toml_edit::TableLike = doc.as_table();
    for seg in path {
        at = at.get(seg)?.as_table_like()?;
    }
    Some(at)
}

fn table_has_direct_values(table: &dyn toml_edit::TableLike) -> bool {
    table.iter().any(|(_, item)| !item.is_table_like())
}

fn path_matches(header_path: &[String], target: TablePath) -> bool {
    header_path.len() == target.len() && header_path.iter().zip(target).all(|(a, b)| a == b)
}

fn extract_table_section(
    text: &str,
    doc: &toml_edit::Document<String>,
    headers: &[Header],
    path: TablePath,
) -> Option<String> {
    let mut out = String::new();
    for (line, header, _) in lines_by_header(text, headers) {
        if header.is_some_and(|h| !h.array && path_matches(&h.path, path)) {
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    if !out.trim().is_empty() {
        return Some(out);
    }
    let table = table_like_at(doc, path)?;
    let header_path: Vec<String> = path.iter().map(|k| (*k).to_owned()).collect();
    let mut synthesized = format!("{}\n", header_line(&header_path, false));
    let mut wrote = false;
    for (key, item) in table.iter() {
        if let toml_edit::Item::Value(val) = item
            && let Some(span) = val.span()
            && let Some(raw) = text.get(span)
        {
            synthesized.push_str(&format!("{} = {}\n", key_repr(key), raw.trim()));
            wrote = true;
        }
    }
    wrote.then_some(synthesized)
}

pub fn merge_missing_tables(existing: &str, from: &str, tables: &[TablePath]) -> Option<String> {
    let from_doc = toml_edit::Document::parse(from.to_owned()).ok()?;
    let existing_doc = toml_edit::Document::parse(existing.to_owned()).ok()?;
    let from_headers = sorted_headers(from_doc.as_table());

    let mut sections: Vec<(TablePath, String)> = Vec::new();
    for &path in tables {
        let Some(from_table) = table_like_at(&from_doc, path) else {
            continue;
        };
        if !table_has_direct_values(from_table) {
            continue;
        }
        if written_inline(existing_doc.as_table(), path) {
            continue;
        }
        if table_like_at(&existing_doc, path).is_some_and(table_has_direct_values) {
            continue;
        }
        if let Some(section) = extract_table_section(from, &from_doc, &from_headers, path) {
            sections.push((path, section));
        }
    }
    if sections.is_empty() {
        return None;
    }

    let existing_headers = sorted_headers(existing_doc.as_table());
    let mut out = String::with_capacity(existing.len() + 256);
    for (line, header, _) in lines_by_header(existing, &existing_headers) {
        let replacing_empty = header.is_some_and(|h| {
            !h.array && sections.iter().any(|(path, _)| path_matches(&h.path, path))
        });
        if !replacing_empty {
            out.push_str(line);
        }
    }
    for (_, section) in sections {
        let gap = if out.is_empty() || out.ends_with("\n\n") {
            ""
        } else if out.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        out.push_str(gap);
        out.push_str(&section);
    }
    toml_edit::Document::parse(out.clone()).ok()?;
    Some(out)
}

pub fn with_table_of(text: &str, from: &str, table: &str) -> Result<String, String> {
    let Some((theirs, _)) = split_table(from, table).filter(|(t, _)| !t.is_empty()) else {
        return Ok(text.to_owned());
    };
    let (_, rest) = split_table(text, table).ok_or("the shipped file is not TOML")?;
    let gap = if rest.is_empty() || rest.ends_with("\n\n") {
        ""
    } else {
        "\n"
    };
    let out = format!("{rest}{gap}{theirs}");
    toml_edit::Document::parse(out.clone()).map_err(|e| e.message().to_owned())?;
    Ok(out)
}

pub fn nested(text: &str, table: TablePath) -> Option<String> {
    let doc = toml_edit::Document::parse(text.to_owned()).ok()?;
    let found = sorted_headers(doc.as_table());
    let owned: Vec<String> = table.iter().map(|k| (*k).to_owned()).collect();
    let mut out = format!("{}\n", header_line(&owned, false));
    let mut offset = 0;
    for (line, header, own) in lines_by_header(text, &found) {
        let end = offset + line.len();
        match header {
            Some(h) if own => {
                let path = if table == ["display"] && h.path.first().is_some_and(|k| k == "net") {
                    h.path.clone()
                } else {
                    owned.iter().chain(&h.path).cloned().collect()
                };
                let after = text.get(h.end.min(end)..end).unwrap_or("");
                out.push_str(&header_line(&path, h.array));
                out.push_str(after.trim_end_matches(['\r', '\n']));
            }
            _ => out.push_str(line.trim_end_matches(['\r', '\n'])),
        }
        out.push('\n');
        offset = end;
    }
    toml_edit::Document::parse(out.clone()).ok()?;
    Some(out)
}

pub fn with_values(
    text: &str,
    table: TablePath,
    values: &[(&str, Value)],
) -> Result<String, String> {
    let message = |e: toml_edit::TomlError| e.message().to_owned();
    let doc = toml_edit::Document::parse(text.to_owned()).map_err(message)?;
    if written_inline(doc.as_table(), table) {
        return Err(format!(
            "`{}` is written inline or with dotted keys; left as it is",
            table.join(".")
        ));
    }
    let mut at = Some(doc.as_table());
    for key in table {
        at = at.and_then(|t| t.get(key)).and_then(|i| i.as_table());
    }
    let header = at.filter(|t| !t.is_implicit()).and_then(|t| t.span());
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut added = String::new();
    for (key, value) in values {
        match at.and_then(|t| t.get(key)) {
            Some(toml_edit::Item::Value(old)) if header.is_some() => {
                let span = old.span().ok_or("a value without a place")?;
                edits.push((span, value.repr()));
            }
            Some(toml_edit::Item::Value(_)) | None => {
                added.push_str(&format!("{} = {}\n", key_repr(key), value.repr()));
            }
            Some(_) => return Err(format!("`{key}` is a table")),
        }
    }
    let mut out = text.to_owned();
    if !added.is_empty() {
        match &header {
            Some(span) => {
                let line_end = text[span.end..]
                    .find('\n')
                    .map_or(text.len(), |i| span.end + i + 1);
                let lead = if line_end == text.len() && !text.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                edits.push((line_end..line_end, format!("{lead}{added}")));
            }
            None => {
                let gap = if text.is_empty() || text.ends_with("\n\n") {
                    ""
                } else if text.ends_with('\n') {
                    "\n"
                } else {
                    "\n\n"
                };
                let path: Vec<String> = table.iter().map(|k| (*k).to_owned()).collect();
                let at_end = text.len();
                edits.push((
                    at_end..at_end,
                    format!("{gap}{}\n{added}", header_line(&path, false)),
                ));
            }
        }
    }
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    for (range, what) in edits {
        out.replace_range(range, &what);
    }
    toml_edit::Document::parse(out.clone()).map_err(message)?;
    Ok(out)
}

pub fn remove_keys(text: &str, table: TablePath, keys: &[&str]) -> Result<String, String> {
    let message = |e: toml_edit::TomlError| e.message().to_owned();
    let doc = toml_edit::Document::parse(text.to_owned()).map_err(message)?;
    if written_inline(doc.as_table(), table) {
        return Err(format!(
            "`{}` is written inline or with dotted keys; left as it is",
            table.join(".")
        ));
    }
    let mut at = Some(doc.as_table());
    for key in table {
        at = at.and_then(|t| t.get(key)).and_then(|i| i.as_table());
    }
    let Some(t) = at else {
        return Ok(text.to_owned());
    };
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for key in keys {
        if let Some(toml_edit::Item::Value(val)) = t.get(key)
            && let Some(span) = val.span()
        {
            let line_start = text[..span.start].rfind('\n').map_or(0, |i| i + 1);
            let line_end = text[span.end..]
                .find('\n')
                .map_or(text.len(), |i| span.end + i + 1);
            ranges.push(line_start..line_end);
        }
    }
    if ranges.is_empty() {
        return Ok(text.to_owned());
    }
    ranges.sort_by_key(|r| std::cmp::Reverse(r.start));
    let mut out = text.to_owned();
    for r in ranges {
        out.replace_range(r, "");
    }
    toml_edit::Document::parse(out.clone()).map_err(message)?;
    Ok(out)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn write_replacing(path: &Path, text: &str) -> Result<(), String> {
    mandrake_common::desktop::write_replacing(path, text)
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn write_replacing_private(path: &Path, text: &str) -> Result<(), String> {
    mandrake_common::desktop::write_replacing_private(path, text)
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn set_file_values(
    path: &Path,
    table: TablePath,
    values: &[(&str, Value)],
) -> Result<(), String> {
    let (text, exists) = match std::fs::read_to_string(path) {
        Ok(text) => (text, true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (NEW_FILE_HEADER.to_owned(), false),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let next = with_values(&text, table, values)?;
    if exists && next == text {
        return Ok(());
    }
    write_replacing(path, &next)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn remove_file_keys(path: &Path, table: TablePath, keys: &[&str]) -> Result<(), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let next = remove_keys(&text, table, keys)?;
    if next == text {
        return Ok(());
    }
    write_replacing(path, &next)
}

pub const PRESET_KEYS: [(&str, &str); 22] = [
    ("ui_filter", "--ui-filter"),
    ("ui_scale", "--ui-scale"),
    ("resolution_scale", "--resolution-scale"),
    ("sprite_filter", "--sprite-filter"),
    ("sampling", "--sampling"),
    ("lighting", "--lighting"),
    ("night_brightness", "--night-brightness"),
    ("fog", "--fog"),
    ("ao", "--ao"),
    ("detail_shadows", "--detail-shadows"),
    ("water", "--water"),
    ("water_maps", "--water-maps"),
    ("fire", "--fire"),
    ("detail_textures", "--detail-textures"),
    ("hd_sprites", "--hd-sprites"),
    ("enhancement_packs", "--enhancement-packs"),
    ("async_streaming", "--async-streaming"),
    ("stream_budget_mb", "--stream-budget-mb"),
    ("vsync", "--vsync"),
    ("ten_bit", "--ten-bit"),
    ("hdr", "--hdr"),
    ("fps_cap", "--fps-cap"),
];

pub const SOUND_PRESET_KEYS: [(&str, &str); 3] = [
    ("sound_3d", "--3d-sound"),
    ("hrtf", "--hrtf"),
    ("reverb", "--reverb"),
];

pub const M3_DISPLAY_PRESET_KEYS: [(&str, &str, &str); 1] =
    [("ragdolls", "m3_ragdolls", "--m3-ragdolls")];

fn flag_word(item: &toml_edit::Item) -> Option<String> {
    let value = item.as_value()?;
    match value {
        toml_edit::Value::String(s) => Some(s.value().clone()),
        toml_edit::Value::Integer(i) => Some(i.value().to_string()),
        toml_edit::Value::Float(f) => Some(f.value().to_string()),
        toml_edit::Value::Boolean(b) => Some(if *b.value() { "on" } else { "off" }.to_owned()),
        toml_edit::Value::Array(a) => a
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .map(|v| v.join(",")),
        _ => None,
    }
}

fn table_preset_flags(
    table: &str,
    keys: &[(&'static str, &'static str)],
) -> (Vec<(&'static str, [String; 2])>, Vec<String>) {
    let mut flags = Vec::new();
    let mut problems = Vec::new();
    let Ok(doc) = toml_edit::Document::parse(table.to_owned()) else {
        return (flags, problems);
    };
    for &(key, flag) in keys {
        let Some(item) = doc.as_table().get(key) else {
            continue;
        };
        if item.as_array().is_some_and(|a| a.is_empty()) {
            continue;
        }
        match flag_word(item) {
            Some(word) => flags.push((key, [flag.to_owned(), word])),
            None => problems.push(format!("`{key}` must be what {flag} takes")),
        }
    }
    (flags, problems)
}

fn table_preset_flags_mapped(
    table: &str,
    keys: &[(&'static str, &'static str, &'static str)],
) -> (Vec<(&'static str, [String; 2])>, Vec<String>) {
    let mut flags = Vec::new();
    let mut problems = Vec::new();
    let Ok(doc) = toml_edit::Document::parse(table.to_owned()) else {
        return (flags, problems);
    };
    for &(key, id, flag) in keys {
        let Some(item) = doc.as_table().get(key) else {
            continue;
        };
        if item.as_array().is_some_and(|a| a.is_empty()) {
            continue;
        }
        match flag_word(item) {
            Some(word) => flags.push((id, [flag.to_owned(), word])),
            None => problems.push(format!("`{key}` must be what {flag} takes")),
        }
    }
    (flags, problems)
}

pub fn preset_flags(display: &str) -> (Vec<(&'static str, [String; 2])>, Vec<String>) {
    table_preset_flags(display, &PRESET_KEYS)
}

pub fn sound_preset_flags(sound: &str) -> (Vec<(&'static str, [String; 2])>, Vec<String>) {
    table_preset_flags(sound, &SOUND_PRESET_KEYS)
}

pub fn m3_display_preset_flags(
    m3_display: &str,
) -> (Vec<(&'static str, [String; 2])>, Vec<String>) {
    table_preset_flags_mapped(m3_display, &M3_DISPLAY_PRESET_KEYS)
}

pub const OLD_LOOK_KEYS: [(&str, &str, bool); 5] = [
    ("tfl_fog", "fog", false),
    ("tfl_lighting", "lighting", false),
    ("tfl_detail_shadows", "detail_shadows", false),
    ("tfl_smoothing", "smoothing", true),
    ("tfl_hover_frames", "hover_frames", true),
];

pub type Moved = (&'static str, Option<String>);

pub fn with_new_look_keys(text: &str) -> Result<Option<(String, Vec<Moved>)>, String> {
    let Ok(doc) = toml_edit::Document::parse(text.to_owned()) else {
        return Ok(None);
    };
    if written_inline(doc.as_table(), &["display"]) {
        return Ok(None);
    }
    let Some(display) = doc.as_table().get("display").and_then(|i| i.as_table()) else {
        return Ok(None);
    };
    let Some(display_span) = display.span() else {
        return Ok(None);
    };
    let line_of = |span: &std::ops::Range<usize>| {
        let start = text[..span.start].rfind('\n').map_or(0, |i| i + 1);
        let end = text[span.end..]
            .find('\n')
            .map_or(text.len(), |i| span.end + i + 1);
        start..end
    };
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut to_tfl = String::new();
    let mut moved = Vec::new();
    for (old, new, tfl_only) in OLD_LOOK_KEYS {
        let Some(toml_edit::Item::Value(value)) = display.get(old) else {
            continue;
        };
        let Some(span) = value.span() else {
            return Ok(None);
        };
        let line = line_of(&span);
        let tfl = display.get("tfl").and_then(|t| t.as_table());
        let taken = if tfl_only {
            tfl.is_some_and(|t| t.contains_key(new))
        } else {
            display.contains_key(new)
        };
        if taken {
            edits.push((line, String::new()));
            moved.push((old, None));
            continue;
        }
        if tfl_only {
            let rest = text[span.start..line.end].trim_end_matches(['\r', '\n']);
            to_tfl.push_str(&format!("{new} = {rest}\n"));
            edits.push((line, String::new()));
            moved.push((old, Some(format!("[display.tfl] {new}"))));
        } else {
            let head = &text[line.start..span.start];
            let Some(at) = head.find(old) else {
                return Ok(None);
            };
            let from = line.start + at;
            let off = value.as_bool() == Some(false) || value.as_str() == Some("off");
            let linear = display.get("sampling").and_then(|v| v.as_str()) == Some("linear");
            if old == "tfl_fog" && off && linear {
                edits.push((from..span.end, format!("{new} = \"engine\"")));
                moved.push((old, Some(format!("[display] {new} = \"engine\""))));
            } else {
                edits.push((from..from + old.len(), new.to_owned()));
                moved.push((old, Some(format!("[display] {new}"))));
            }
        }
    }
    if moved.is_empty() {
        return Ok(None);
    }
    if !to_tfl.is_empty() {
        let tfl_header = display
            .get("tfl")
            .and_then(|t| t.as_table())
            .filter(|t| !t.is_implicit())
            .and_then(|t| t.span());
        match tfl_header {
            Some(span) => {
                let at = line_of(&span).end;
                let lead = if at == text.len() && !text.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                edits.push((at..at, format!("{lead}{to_tfl}")));
            }
            None => {
                let found = sorted_headers(doc.as_table());
                let at = found
                    .iter()
                    .find(|h| {
                        h.start > display_span.start
                            && h.path.first().is_none_or(|k| k != "display")
                    })
                    .map_or(text.len(), |h| line_of(&(h.start..h.end)).start);
                let lead = if at == text.len() && !text.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                let gap = if at == text.len() { "\n" } else { "" };
                let tail = if at == text.len() { "" } else { "\n" };
                edits.push((at..at, format!("{lead}{gap}[display.tfl]\n{to_tfl}{tail}")));
            }
        }
    }
    edits.sort_by_key(|(range, _)| std::cmp::Reverse((range.start, range.end)));
    let mut out = text.to_owned();
    for (range, what) in edits {
        out.replace_range(range, &what);
    }
    match toml_edit::Document::parse(out.clone()) {
        Ok(_) => Ok(Some((out, moved))),
        Err(e) => Err(e.message().trim().to_owned()),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExperimentalConfig {
    pub m3_maps_in_myth2: bool,
}

pub fn parse_experimental_table(text: &str) -> (ExperimentalConfig, Vec<String>) {
    let mut cfg = ExperimentalConfig::default();
    let mut problems = Vec::new();
    let doc = match toml_edit::Document::parse(text.to_owned()) {
        Ok(doc) => doc,
        Err(e) => {
            problems.push(format!("not TOML: {}", e.message().trim()));
            return (cfg, problems);
        }
    };
    for (key, item) in doc.as_table().iter() {
        match key {
            "m3_maps_in_myth2" => match item.as_bool() {
                Some(v) => cfg.m3_maps_in_myth2 = v,
                None => problems.push("`m3_maps_in_myth2` must be true or false".to_owned()),
            },
            _ => problems.push(format!("unknown key `{key}` (expected m3_maps_in_myth2)")),
        }
    }
    (cfg, problems)
}

pub fn read_experimental_config(text: &str) -> ExperimentalConfig {
    let section = table_text(text, &["experimental"]);
    parse_experimental_table(&section).0
}

pub fn write_experimental_config(text: &str, cfg: &ExperimentalConfig) -> Result<String, String> {
    with_values(
        text,
        &["experimental"],
        &[("m3_maps_in_myth2", Value::Bool(cfg.m3_maps_in_myth2))],
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_experimental_config_file(path: &Path) -> ExperimentalConfig {
    std::fs::read_to_string(path)
        .map(|text| read_experimental_config(&text))
        .unwrap_or_default()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn write_experimental_config_file(path: &Path, cfg: &ExperimentalConfig) -> Result<(), String> {
    set_file_values(
        path,
        &["experimental"],
        &[("m3_maps_in_myth2", Value::Bool(cfg.m3_maps_in_myth2))],
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostingConfig {
    /// `None` leaves the client's default.
    pub upnp: Option<bool>,
}

pub fn parse_hosting_table(text: &str) -> (HostingConfig, Vec<String>) {
    let mut cfg = HostingConfig::default();
    let mut problems = Vec::new();
    let doc = match toml_edit::Document::parse(text.to_owned()) {
        Ok(doc) => doc,
        Err(e) => {
            problems.push(format!("not TOML: {}", e.message().trim()));
            return (cfg, problems);
        }
    };
    for (key, item) in doc.as_table().iter() {
        match key {
            "upnp" => match item.as_bool() {
                Some(v) => cfg.upnp = Some(v),
                None => problems.push("`upnp` must be true or false".to_owned()),
            },
            _ => problems.push(format!("unknown key `{key}` (expected upnp)")),
        }
    }
    (cfg, problems)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfiguredGamePaths {
    pub myth2_data: Option<PathBuf>,
    pub tfl_data: Option<PathBuf>,
    pub myth3_data: Option<PathBuf>,
}

pub fn read_game_paths(
    text: &str,
    base_dir: Option<&Path>,
    home: Option<&Path>,
) -> ConfiguredGamePaths {
    let Ok(doc) = toml_edit::Document::parse(text.to_owned()) else {
        return ConfiguredGamePaths::default();
    };
    let Some(game) = table_at(&doc, &["game"]) else {
        return ConfiguredGamePaths::default();
    };
    let get_dir = |key: &str| {
        game.get(key)
            .and_then(|i| i.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| mandrake_common::user_dirs::expand_path_value(s, base_dir, home))
    };
    ConfiguredGamePaths {
        myth2_data: get_dir("myth2_data"),
        tfl_data: get_dir("tfl_data"),
        myth3_data: get_dir("myth3_data"),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetaserverHostOverrides {
    pub myth2: Option<String>,
    pub tfl: Option<String>,
    pub m3: Option<String>,
}

const MYTH2_METASERVER_TABLE: TablePath<'static> = &["net", "metaserver"];
const TFL_METASERVER_TABLE: TablePath<'static> = &["net", "tfl", "metaserver"];
const M3_METASERVER_TABLE: TablePath<'static> = &["net", "m3", "metaserver"];
const HOST_OVERRIDE_KEY: &str = "host_override";

fn validate_port(port_str: &str) -> Result<(), String> {
    if port_str.is_empty() {
        return Err("Port number is missing after ':'.".to_owned());
    }
    if !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Invalid port `{port_str}` (expected 1-65535)."));
    }
    match port_str.parse::<u16>() {
        Ok(port) if port != 0 => Ok(()),
        _ => Err(format!("Port `{port_str}` must be between 1 and 65535.")),
    }
}

pub fn validate_metaserver_host_override(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || (c as u32) < 0x20 || c == '\x7f' || c.is_control())
    {
        return Err("Host cannot contain spaces or control characters.".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, after)) = rest.split_once(']') else {
            return Err("Missing closing ']' in bracketed host.".to_owned());
        };
        if host.is_empty() {
            return Err("Host name cannot be empty inside '[]'.".to_owned());
        }
        if host.contains('[') {
            return Err("Unexpected '[' in host name.".to_owned());
        }
        if !after.is_empty() {
            let Some(port_str) = after.strip_prefix(':') else {
                return Err("Expected ':port' after ']'.".to_owned());
            };
            validate_port(port_str)?;
        }
        return Ok(Some(trimmed.to_owned()));
    }
    if trimmed.contains(['[', ']']) {
        return Err("Invalid brackets in host name.".to_owned());
    }
    if let Some((host, port_str)) = trimmed.split_once(':') {
        if port_str.contains(':') {
            if trimmed.parse::<std::net::Ipv6Addr>().is_ok() {
                return Ok(Some(trimmed.to_owned()));
            }
            return Err(
                "Invalid host:port (wrap IPv6 addresses in brackets, e.g. [::1]:6321).".to_owned(),
            );
        }
        if host.is_empty() {
            return Err("Host name cannot be empty before ':'.".to_owned());
        }
        validate_port(port_str)?;
    }
    Ok(Some(trimmed.to_owned()))
}

fn read_host_override_key_at(
    doc: &toml_edit::Document<String>,
    path: TablePath,
) -> Option<Option<String>> {
    let s = table_like_at(doc, path)?.get(HOST_OVERRIDE_KEY)?.as_str()?;
    let trimmed = s.trim();
    Some((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

#[derive(Default)]
struct MetaserverHostOverrideKeys {
    myth2: Option<Option<String>>,
    tfl: Option<Option<String>>,
    m3: Option<Option<String>>,
}

fn read_metaserver_host_override_keys(text: &str) -> MetaserverHostOverrideKeys {
    let Ok(doc) = toml_edit::Document::parse(text.to_owned()) else {
        return MetaserverHostOverrideKeys::default();
    };
    MetaserverHostOverrideKeys {
        myth2: read_host_override_key_at(&doc, MYTH2_METASERVER_TABLE),
        tfl: read_host_override_key_at(&doc, TFL_METASERVER_TABLE),
        m3: read_host_override_key_at(&doc, M3_METASERVER_TABLE),
    }
}

pub fn read_metaserver_host_overrides(text: &str) -> MetaserverHostOverrides {
    let keys = read_metaserver_host_override_keys(text);
    MetaserverHostOverrides {
        myth2: keys.myth2.flatten(),
        tfl: keys.tfl.flatten(),
        m3: keys.m3.flatten(),
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_metaserver_host_overrides_from_dir(config_dir: &Path) -> MetaserverHostOverrides {
    let profile = std::fs::read_to_string(config_dir.join(NET_PROFILE_NAME))
        .map(|text| read_metaserver_host_override_keys(&text))
        .unwrap_or_default();
    let mut myth2 = profile.myth2.clone().flatten();
    let mut tfl = profile.tfl.clone().flatten();
    let mut m3 = profile.m3.clone().flatten();
    if (profile.myth2.is_none() || profile.tfl.is_none() || profile.m3.is_none())
        && let Ok(legacy_text) = std::fs::read_to_string(config_dir.join("mandrake.toml"))
    {
        let legacy = read_metaserver_host_overrides(&legacy_text);
        if profile.myth2.is_none() {
            myth2 = legacy.myth2;
        }
        if profile.tfl.is_none() {
            tfl = legacy.tfl;
        }
        if profile.m3.is_none() {
            m3 = legacy.m3;
        }
    }
    MetaserverHostOverrides { myth2, tfl, m3 }
}

fn normalize_host_overrides(
    overrides: &MetaserverHostOverrides,
) -> Result<MetaserverHostOverrides, String> {
    let myth2 = match overrides.myth2.as_deref() {
        Some(raw) => validate_metaserver_host_override(raw)?,
        None => None,
    };
    let tfl = match overrides.tfl.as_deref() {
        Some(raw) => validate_metaserver_host_override(raw)?,
        None => None,
    };
    let m3 = match overrides.m3.as_deref() {
        Some(raw) => validate_metaserver_host_override(raw)?,
        None => None,
    };
    Ok(MetaserverHostOverrides { myth2, tfl, m3 })
}

pub fn write_metaserver_host_overrides(
    text: &str,
    overrides: &MetaserverHostOverrides,
) -> Result<String, String> {
    let normalized = normalize_host_overrides(overrides)?;
    let out = match normalized.myth2 {
        Some(val) => with_values(
            text,
            MYTH2_METASERVER_TABLE,
            &[(HOST_OVERRIDE_KEY, Value::Str(val))],
        )?,
        None => remove_keys(text, MYTH2_METASERVER_TABLE, &[HOST_OVERRIDE_KEY])?,
    };
    let out = match normalized.tfl {
        Some(val) => with_values(
            &out,
            TFL_METASERVER_TABLE,
            &[(HOST_OVERRIDE_KEY, Value::Str(val))],
        )?,
        None => remove_keys(&out, TFL_METASERVER_TABLE, &[HOST_OVERRIDE_KEY])?,
    };
    match normalized.m3 {
        Some(val) => with_values(
            &out,
            M3_METASERVER_TABLE,
            &[(HOST_OVERRIDE_KEY, Value::Str(val))],
        ),
        None => remove_keys(&out, M3_METASERVER_TABLE, &[HOST_OVERRIDE_KEY]),
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn write_metaserver_host_overrides_file(
    path: &Path,
    overrides: &MetaserverHostOverrides,
) -> Result<(), String> {
    let normalized = normalize_host_overrides(overrides)?;
    let (text, exists) = match std::fs::read_to_string(path) {
        Ok(text) => (text, true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if normalized.myth2.is_none() && normalized.tfl.is_none() && normalized.m3.is_none() {
                return Ok(());
            }
            (NET_PROFILE_HEADER.to_owned(), false)
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let next = write_metaserver_host_overrides(&text, &normalized)?;
    if exists && next == text {
        return Ok(());
    }
    write_replacing_private(path, &next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_values_and_remove_keys_preserve_comments_and_order() {
        let initial = "\
# Header comment
[display]
# Sampling comment
sampling = \"software\" # keep inline
fire = \"off\" # fire inline

[other]
keep = true
";
        let patched = with_values(
            initial,
            &["display"],
            &[
                ("sampling", Value::from("sharp")),
                ("fire", Value::from("enhanced")),
                ("resolution_scale", Value::Int(150)),
            ],
        )
        .expect("patch display");
        assert!(patched.contains("# Header comment"));
        assert!(patched.contains("# Sampling comment"));
        assert!(patched.contains("sampling = \"sharp\" # keep inline"));
        assert!(patched.contains("fire = \"enhanced\" # fire inline"));
        assert!(patched.contains("resolution_scale = 150"));
        assert!(patched.contains("[other]\nkeep = true\n"));

        let removed = remove_keys(&patched, &["display"], &["resolution_scale"]).expect("remove");
        assert!(!removed.contains("resolution_scale"));
        assert!(removed.contains("fire = \"enhanced\" # fire inline"));
    }

    #[test]
    fn value_repr_handles_all_variants() {
        assert_eq!(Value::Bool(true).repr(), "true");
        assert_eq!(Value::Int(42).repr(), "42");
        assert_eq!(Value::Float(1.25).repr(), "1.25");
        assert_eq!(
            Value::Str("a\"b\\c\n".to_owned()).repr(),
            "\"a\\\"b\\\\c\\u000A\""
        );
        assert_eq!(Value::Ints(vec![1, 2, 3]).repr(), "[1, 2, 3]");
        assert_eq!(
            Value::Strs(vec!["85tl".to_owned(), "85tk".to_owned()]).repr(),
            "[\"85tl\", \"85tk\"]"
        );
    }

    #[test]
    fn slice_table_preserves_line_numbers_and_flags_inline() {
        let text =
            "# top\n[display]\nui_zoom = 150\n\n[fog]\n# mine\n[fog.default]\nopacity = 0.2\n";
        assert_eq!(
            slice_table(text, &["fog"]),
            TableSlice::Text("\n\n\n\n\n# mine\n[default]\nopacity = 0.2\n".to_owned())
        );
        assert_eq!(
            slice_table("fog = { opacity = 0.2 }\n", &["fog"]),
            TableSlice::InlineTable
        );
    }

    #[test]
    fn preset_flags_includes_fire_resolution_scale_and_sound_keys() {
        let display = "ao = \"high\"\nfire = \"enhanced\"\nresolution_scale = 150\nnight_brightness = -30\nasync_streaming = false\nstream_budget_mb = 8.5\n";
        let (flags, problems) = preset_flags(display);
        assert!(problems.is_empty());
        assert!(flags.contains(&("ao", ["--ao".to_owned(), "high".to_owned()])));
        assert!(flags.contains(&("fire", ["--fire".to_owned(), "enhanced".to_owned()])));
        assert!(flags.contains(&(
            "resolution_scale",
            ["--resolution-scale".to_owned(), "150".to_owned()]
        )));
        assert!(flags.contains(&(
            "night_brightness",
            ["--night-brightness".to_owned(), "-30".to_owned()]
        )));
        assert!(flags.contains(&(
            "async_streaming",
            ["--async-streaming".to_owned(), "off".to_owned()]
        )));
        assert!(flags.contains(&(
            "stream_budget_mb",
            ["--stream-budget-mb".to_owned(), "8.5".to_owned()]
        )));

        let sound = "sound_3d = false\nhrtf = true\nreverb = \"on\"\n";
        let (sflags, sproblems) = sound_preset_flags(sound);
        assert!(sproblems.is_empty());
        assert!(sflags.contains(&("sound_3d", ["--3d-sound".to_owned(), "off".to_owned()])));
        assert!(sflags.contains(&("hrtf", ["--hrtf".to_owned(), "on".to_owned()])));
        assert!(sflags.contains(&("reverb", ["--reverb".to_owned(), "on".to_owned()])));
    }

    #[test]
    fn hosting_table_parses_upnp() {
        let of = |text: &str| parse_hosting_table(&table_text(text, &["hosting"]));
        assert_eq!(of(DEFAULT_CONF_TOML), (HostingConfig::default(), vec![]));
        assert_eq!(of("[hosting]\nupnp = false\n").0.upnp, Some(false));
        assert_eq!(of("[hosting]\nupnp = true\n").0.upnp, Some(true));
        let (bad, problems) = parse_hosting_table("upnp = \"yes\"\nextra = 1\n");
        assert_eq!(bad.upnp, None);
        assert_eq!(problems.len(), 2);
    }

    #[test]
    fn experimental_config_defaults_false_and_parses_bool() {
        assert!(!read_experimental_config("").m3_maps_in_myth2);
        assert!(!read_experimental_config(DEFAULT_CONF_TOML).m3_maps_in_myth2);
        assert!(
            read_experimental_config("[experimental]\nm3_maps_in_myth2 = true\n").m3_maps_in_myth2
        );
        assert!(
            !read_experimental_config("[experimental]\nm3_maps_in_myth2 = false\n")
                .m3_maps_in_myth2
        );
        let (bad, problems) = parse_experimental_table("m3_maps_in_myth2 = \"yes\"\nextra = 1\n");
        assert!(!bad.m3_maps_in_myth2);
        assert_eq!(problems.len(), 2);
    }

    #[test]
    fn experimental_config_write_and_file_round_trip_preserve_comments() {
        let initial = "\
# Global settings
[game]
myth2_data = \"/games/myth2\"

[experimental]
# Keep experimental note
m3_maps_in_myth2 = false # inline note
";
        let enabled = write_experimental_config(
            initial,
            &ExperimentalConfig {
                m3_maps_in_myth2: true,
            },
        )
        .expect("enable experimental");
        assert!(enabled.contains("# Global settings"));
        assert!(enabled.contains("# Keep experimental note"));
        assert!(enabled.contains("m3_maps_in_myth2 = true # inline note"));
        assert!(read_experimental_config(&enabled).m3_maps_in_myth2);

        let disabled = write_experimental_config(
            &enabled,
            &ExperimentalConfig {
                m3_maps_in_myth2: false,
            },
        )
        .expect("disable experimental");
        assert!(disabled.contains("m3_maps_in_myth2 = false # inline note"));
        assert!(!read_experimental_config(&disabled).m3_maps_in_myth2);

        let created = write_experimental_config(
            "[game]\nmyth2_data = \"/games/myth2\"\n",
            &ExperimentalConfig {
                m3_maps_in_myth2: true,
            },
        )
        .expect("create [experimental] table");
        assert!(created.contains("[experimental]"));
        assert!(read_experimental_config(&created).m3_maps_in_myth2);

        let tmp =
            std::env::temp_dir().join(format!("mandrake-conf-exp-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        assert!(!read_experimental_config_file(&tmp).m3_maps_in_myth2);
        write_experimental_config_file(
            &tmp,
            &ExperimentalConfig {
                m3_maps_in_myth2: true,
            },
        )
        .expect("write file true");
        assert!(read_experimental_config_file(&tmp).m3_maps_in_myth2);
        write_experimental_config_file(
            &tmp,
            &ExperimentalConfig {
                m3_maps_in_myth2: false,
            },
        )
        .expect("write file false");
        assert!(!read_experimental_config_file(&tmp).m3_maps_in_myth2);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn merge_missing_tables_preserves_existing_and_handles_malformed() {
        let tables: &[TablePath] = &[
            &["net"],
            &["net", "metaserver"],
            &["net", "tfl"],
            &["net", "tfl", "metaserver"],
            &["net", "m3"],
        ];
        let legacy = "\
[display]
vsync = true

[net]
name = \"OldM2\"

[net.metaserver]
login = \"OldMeta\"

[net.tfl]
name = \"OldTfl\"

[net.tfl.metaserver]
login = \"OldTflMeta\"

[net.m3]
name = \"OldM3\"
";
        let existing = "[net.tfl]\nname = \"NewTfl\"\n";
        let merged = merge_missing_tables(existing, legacy, tables).expect("merged");
        let doc = toml_edit::Document::parse(merged.clone()).expect("valid toml");
        assert!(doc.get("display").is_none(), "{merged}");
        assert_eq!(doc["net"]["name"].as_str(), Some("OldM2"));
        assert_eq!(doc["net"]["metaserver"]["login"].as_str(), Some("OldMeta"));
        assert_eq!(doc["net"]["tfl"]["name"].as_str(), Some("NewTfl"));
        assert_eq!(
            doc["net"]["tfl"]["metaserver"]["login"].as_str(),
            Some("OldTflMeta")
        );
        assert_eq!(doc["net"]["m3"]["name"].as_str(), Some("OldM3"));

        assert_eq!(merge_missing_tables(&merged, legacy, tables), None);
        assert_eq!(merge_missing_tables(existing, "[net\nbroken", tables), None);
        assert_eq!(
            merge_missing_tables("[net]\n", "[net]\nname = \"Filled\"\n", tables)
                .and_then(|s| toml_edit::Document::parse(s).ok())
                .and_then(|d| d["net"]["name"].as_str().map(str::to_owned)),
            Some("Filled".to_owned())
        );
    }

    #[test]
    fn validate_metaserver_host_override_checks_formats_and_edge_cases() {
        assert_eq!(validate_metaserver_host_override(""), Ok(None));
        assert_eq!(validate_metaserver_host_override("   \t  "), Ok(None));
        assert_eq!(
            validate_metaserver_host_override("  myserver.local:6321  "),
            Ok(Some("myserver.local:6321".to_owned()))
        );
        assert_eq!(
            validate_metaserver_host_override("metaserver.example"),
            Ok(Some("metaserver.example".to_owned()))
        );
        assert_eq!(
            validate_metaserver_host_override("127.0.0.1:6321"),
            Ok(Some("127.0.0.1:6321".to_owned()))
        );
        assert_eq!(
            validate_metaserver_host_override("[::1]"),
            Ok(Some("[::1]".to_owned()))
        );
        assert_eq!(
            validate_metaserver_host_override("[::1]:6321"),
            Ok(Some("[::1]:6321".to_owned()))
        );
        assert_eq!(
            validate_metaserver_host_override("[2001:db8::1]:65535"),
            Ok(Some("[2001:db8::1]:65535".to_owned()))
        );
        assert_eq!(
            validate_metaserver_host_override("::1"),
            Ok(Some("::1".to_owned()))
        );

        for invalid in [
            "my server.local:6321",
            "myserver.local\t:6321",
            "myserver.local\nnext",
            "myserver.local\x00",
            "myserver.local\x1f",
            "myserver.local\x7f",
            ":6321",
            "myserver.local:",
            "myserver.local:0",
            "myserver.local:65536",
            "myserver.local:abc",
            "myserver.local:+6321",
            "myserver.local:-1",
            "[]",
            "[]:6321",
            "[::1",
            "::1]",
            "[::1]extra",
            "[::1]:",
            "[::1]:0",
            "[::1]:70000",
            "http://myserver.local:6321",
            "a:b:c",
        ] {
            assert!(
                validate_metaserver_host_override(invalid).is_err(),
                "expected invalid: {invalid:?}"
            );
        }
    }

    #[test]
    fn metaserver_host_overrides_patch_preserves_credentials_and_comments() {
        let initial = "\
# Multiplayer profile and metaserver credentials, shared across presets.
[net]
name = \"PlayerOne\"

[net.metaserver]
# Keep Myth II credentials
login = \"player_one\"
password = \"deadbeef0102\"
save_password = true
host_override = \"old.example:6321\" # keep inline comment

[net.tfl.metaserver]
login = \"tfl_player\"
password = \"cafebabe\"

[net.m3]
# Keep Myth III sibling keys
name = \"WolfPlayer\"
team = \"Heron Guard\"

[net.m3.metaserver]
login = \"m3_player\"
password = \"feedface\"
";
        let loaded = read_metaserver_host_overrides(initial);
        assert_eq!(
            loaded,
            MetaserverHostOverrides {
                myth2: Some("old.example:6321".to_owned()),
                tfl: None,
                m3: None,
            }
        );

        let updated = write_metaserver_host_overrides(
            initial,
            &MetaserverHostOverrides {
                myth2: Some("myserver.local:6321".to_owned()),
                tfl: Some("[::1]:6322".to_owned()),
                m3: Some("m3server.local:6323".to_owned()),
            },
        )
        .expect("update all three");
        assert!(updated.contains("# Keep Myth II credentials"));
        assert!(updated.contains("login = \"player_one\""));
        assert!(updated.contains("password = \"deadbeef0102\""));
        assert!(updated.contains("host_override = \"myserver.local:6321\" # keep inline comment"));
        assert!(updated.contains("login = \"tfl_player\""));
        assert!(updated.contains("password = \"cafebabe\""));
        assert!(updated.contains("# Keep Myth III sibling keys"));
        assert!(updated.contains("name = \"WolfPlayer\""));
        assert!(updated.contains("team = \"Heron Guard\""));
        assert!(updated.contains("login = \"m3_player\""));
        assert!(updated.contains("password = \"feedface\""));
        assert_eq!(
            read_metaserver_host_overrides(&updated),
            MetaserverHostOverrides {
                myth2: Some("myserver.local:6321".to_owned()),
                tfl: Some("[::1]:6322".to_owned()),
                m3: Some("m3server.local:6323".to_owned()),
            }
        );

        let cleared = write_metaserver_host_overrides(
            &updated,
            &MetaserverHostOverrides {
                myth2: None,
                tfl: None,
                m3: None,
            },
        )
        .expect("clear all three");
        assert!(!cleared.contains("host_override"));
        assert!(cleared.contains("login = \"player_one\""));
        assert!(cleared.contains("password = \"deadbeef0102\""));
        assert!(cleared.contains("login = \"tfl_player\""));
        assert!(cleared.contains("password = \"cafebabe\""));
        assert!(cleared.contains("name = \"WolfPlayer\""));
        assert!(cleared.contains("team = \"Heron Guard\""));
        assert!(cleared.contains("login = \"m3_player\""));
        assert!(cleared.contains("password = \"feedface\""));
        assert_eq!(
            read_metaserver_host_overrides(&cleared),
            MetaserverHostOverrides::default()
        );

        let m3_only_sibling = "\
[net.m3]
name = \"Connacht\"
port = 3453
";
        let added_m3 = write_metaserver_host_overrides(
            m3_only_sibling,
            &MetaserverHostOverrides {
                myth2: None,
                tfl: None,
                m3: Some("m3.example:6321".to_owned()),
            },
        )
        .expect("append [net.m3.metaserver] preserving [net.m3]");
        assert!(added_m3.contains("[net.m3]\nname = \"Connacht\"\nport = 3453\n"));
        assert!(added_m3.contains("[net.m3.metaserver]\nhost_override = \"m3.example:6321\"\n"));
        assert_eq!(
            read_metaserver_host_overrides(&added_m3),
            MetaserverHostOverrides {
                myth2: None,
                tfl: None,
                m3: Some("m3.example:6321".to_owned()),
            }
        );
    }

    #[test]
    fn metaserver_host_overrides_file_and_legacy_fallback_respect_permissions_and_absent_files() {
        let dir = std::env::temp_dir().join(format!(
            "mandrake-conf-metaserver-overrides-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let profile_path = dir.join(NET_PROFILE_NAME);
        let legacy_path = dir.join("mandrake.toml");

        assert_eq!(
            read_metaserver_host_overrides_from_dir(&dir),
            MetaserverHostOverrides::default()
        );

        write_metaserver_host_overrides_file(&profile_path, &MetaserverHostOverrides::default())
            .expect("clearing absent file is a no-op");
        assert!(
            !profile_path.exists(),
            "net_profile.toml must not be created when all overrides are None"
        );

        std::fs::write(
            &legacy_path,
            "[net.metaserver]\nhost_override = \"legacy-m2.example:6321\"\n\n[net.tfl.metaserver]\nhost_override = \"legacy-tfl.example:6322\"\n\n[net.m3.metaserver]\nhost_override = \"legacy-m3.example:6323\"\n",
        )
        .expect("write legacy mandrake.toml");
        assert_eq!(
            read_metaserver_host_overrides_from_dir(&dir),
            MetaserverHostOverrides {
                myth2: Some("legacy-m2.example:6321".to_owned()),
                tfl: Some("legacy-tfl.example:6322".to_owned()),
                m3: Some("legacy-m3.example:6323".to_owned()),
            }
        );

        write_metaserver_host_overrides_file(
            &profile_path,
            &MetaserverHostOverrides {
                myth2: Some("myserver.local:6321".to_owned()),
                tfl: None,
                m3: None,
            },
        )
        .expect("write profile");
        assert!(profile_path.exists());
        let text = std::fs::read_to_string(&profile_path).expect("read profile");
        assert!(text.starts_with(NET_PROFILE_HEADER));
        assert!(text.contains("[net.metaserver]"));
        assert!(!text.contains("[net.tfl.metaserver]"));
        assert!(!text.contains("[net.m3.metaserver]"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&profile_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        assert_eq!(
            read_metaserver_host_overrides_from_dir(&dir),
            MetaserverHostOverrides {
                myth2: Some("myserver.local:6321".to_owned()),
                tfl: Some("legacy-tfl.example:6322".to_owned()),
                m3: Some("legacy-m3.example:6323".to_owned()),
            }
        );

        std::fs::write(
            &profile_path,
            "[net.metaserver]\nhost_override = \"\"\n[net.tfl.metaserver]\nhost_override = \"tfl.example:6321\"\n[net.m3.metaserver]\nhost_override = \"\"\n",
        )
        .expect("write explicit empty myth2 and m3");
        assert_eq!(
            read_metaserver_host_overrides_from_dir(&dir),
            MetaserverHostOverrides {
                myth2: None,
                tfl: Some("tfl.example:6321".to_owned()),
                m3: None,
            }
        );

        assert!(
            write_metaserver_host_overrides_file(
                &profile_path,
                &MetaserverHostOverrides {
                    myth2: Some("bad host:0".to_owned()),
                    tfl: None,
                    m3: None,
                },
            )
            .is_err()
        );
        assert!(
            write_metaserver_host_overrides_file(
                &profile_path,
                &MetaserverHostOverrides {
                    myth2: None,
                    tfl: None,
                    m3: Some("bad m3:0".to_owned()),
                },
            )
            .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn float_value_repr_preserves_four_decimals_and_trims_trailing_zeros() {
        let patched = with_values(
            "[water]\n",
            &["water"],
            &[
                ("scale", Value::Float(1.25)),
                ("whole", Value::Float(12.5)),
                ("backscatter_ratio", Value::Float(0.019)),
                ("fine", Value::Float(0.0025)),
                ("neg_zero", Value::Float(-0.0)),
            ],
        )
        .unwrap();
        assert!(patched.contains("scale = 1.25\n"), "{patched}");
        assert!(patched.contains("whole = 12.50\n"), "{patched}");
        assert!(patched.contains("backscatter_ratio = 0.019\n"), "{patched}");
        assert!(patched.contains("fine = 0.0025\n"), "{patched}");
        assert!(patched.contains("neg_zero = 0.00\n"), "{patched}");
    }
}

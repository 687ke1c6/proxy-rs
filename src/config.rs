//! The config file: one TOML file per node, named (`--config <name>` for
//! `~/.proxy-rs/<name>.toml`) or given by path, holding its secret key, what it runs
//! (`[run]`), the servers it knows (client side) and the clients it admits (server side).
//!
//! Nothing is written unless `--save` is given: without `--config` a node gets a new,
//! temporary key on every run, and a `--config` that doesn't exist is an error unless
//! `--save` creates it.
//!
//! Edits go through `toml_edit`, so comments and hand edits survive a rewrite.

use anyhow::{Context, Result};
use iroh::{EndpointId, SecretKey};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::OnceLock;
use toml_edit::DocumentMut;
use tracing::info;

use crate::identity::short_id;

/// What this node runs when started with just `--config`: a server mode or a client, as
/// `<long-flag-name> = <value>` pairs (`mode` is the subcommand; absent = client).
pub const RUN: &str = "run";
/// Table of servers this node connects to as a client: `<node-id> = "<name>"`.
pub const SERVERS: &str = "servers";
/// Table of clients admitted when this node runs as a server: `<node-id> = "<label>"`.
pub const CLIENTS: &str = "clients";
const SECRET_KEY: &str = "secret-key";
const MODE: &str = "mode";
const EXTENSION: &str = "toml";

/// The node's identity for this process, chosen once at startup by `select`.
enum Selection {
    /// No `--config`: a key that lives only as long as this process.
    Temporary(SecretKey),
    /// A config file; `save` is `--save` (the only thing that permits writing it).
    File { path: PathBuf, save: bool },
}

static SELECTION: OnceLock<Selection> = OnceLock::new();

/// What a `--config` value refers to.
#[derive(Debug, PartialEq)]
enum ConfigArg<'a> {
    /// A named config in the config directory: `<dir>/<name>.toml`.
    Name(&'a str),
    /// A file path, used as given.
    Path(&'a Path),
}

/// A value containing a path separator or ending in `.toml` is a path; anything else is a
/// name, which must be letters, digits, `-` and `_` (so it can't leave the config directory).
fn parse_config_arg(value: &str) -> Result<ConfigArg<'_>, String> {
    let path = Path::new(value);
    if value.contains('/') || value.contains(std::path::MAIN_SEPARATOR) || path.extension().is_some_and(|e| e == EXTENSION) {
        return Ok(ConfigArg::Path(path));
    }
    if is_valid_name(value) {
        return Ok(ConfigArg::Name(value));
    }
    Err(format!(
        "invalid config name {value:?}: a name may only contain letters, digits, '-' and '_' \
         (for a file, give a path containing '/' or ending in .{EXTENSION}, e.g. ./{value}.{EXTENSION})"
    ))
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The directory holding named configs: `~/.proxy-rs`.
pub fn config_dir() -> Result<PathBuf> {
    Ok(dirs::home_dir().context("failed to determine home directory")?.join(".proxy-rs"))
}

fn named_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name).with_extension(EXTENSION)
}

/// Picks this process's identity from `--config` (a name or path, or none) and `--save`.
/// Call once, before anything reads the config. The error is a usage message.
pub fn select(value: Option<&str>, save: bool) -> Result<(), String> {
    let selection = match value {
        None if save => {
            return Err("--save needs --config <NAME>: it saves into that config".into());
        }
        None => Selection::Temporary(SecretKey::generate()),
        Some(value) => {
            let path = match parse_config_arg(value)? {
                ConfigArg::Name(name) => {
                    let dir = config_dir().map_err(|e| format!("{e:#}"))?;
                    let path = named_path(&dir, name);
                    if !path.exists() && !save {
                        return Err(missing_name_message(&dir, name));
                    }
                    path
                }
                ConfigArg::Path(path) => {
                    if !path.exists() && !save {
                        return Err(format!("config file {} doesn't exist; add --save to create it", path.display()));
                    }
                    path.to_path_buf()
                }
            };
            Selection::File { path, save }
        }
    };
    let _ = SELECTION.set(selection);
    Ok(())
}

fn missing_name_message(dir: &Path, name: &str) -> String {
    let names: Vec<String> = list_named().map(|c| c.into_iter().map(|c| c.name).collect()).unwrap_or_default();
    let hint = closest(name, &names).map(|n| format!(" (did you mean {n:?}?)")).unwrap_or_default();
    format!(
        "no config named {name:?} in {}{hint}; add --save to create it (`proxy-rs configs` lists them)",
        dir.display()
    )
}

/// The name in `names` within a small edit distance of `name`, if any.
fn closest<'a>(name: &str, names: &'a [String]) -> Option<&'a String> {
    names
        .iter()
        .map(|n| (edit_distance(&name.to_lowercase(), &n.to_lowercase()), n))
        .filter(|(d, _)| *d <= 2)
        .min_by_key(|(d, _)| *d)
        .map(|(_, n)| n)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

fn selection() -> &'static Selection {
    SELECTION.get_or_init(|| Selection::Temporary(SecretKey::generate()))
}

/// The selected config file, or `None` without `--config` (a temporary node).
pub fn file() -> Option<PathBuf> {
    match selection() {
        Selection::Temporary(_) => None,
        Selection::File { path, .. } => Some(path.clone()),
    }
}

/// Whether `--save` was given, i.e. the config file may be written.
pub fn saving() -> bool {
    matches!(selection(), Selection::File { save: true, .. })
}

/// The selected config file, which must exist (the case unless `--save` is creating it).
fn existing_file() -> Result<PathBuf> {
    file().context("no --config: this node has no config file")
}

/// The selected config file, created (with a new key) if missing. Only for `--save`, and the
/// interactive "save a new server" prompt.
fn writable_file() -> Result<PathBuf> {
    let path = existing_file()?;
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    }
    if !path.exists() {
        create(&path)?;
    }
    Ok(path)
}

/// The name `path` can be referred to by, if it's a config in the config directory.
fn name_of(path: &Path) -> Option<String> {
    let dir = config_dir().ok()?;
    let path = std::path::absolute(path).ok()?;
    if path.parent()? != dir || path.extension()? != EXTENSION {
        return None;
    }
    let name = path.file_stem()?.to_str()?;
    is_valid_name(name).then(|| name.to_string())
}

/// How to refer to the selected config (in messages, and as a `--config` value): its name
/// if it has one, else its path.
pub fn display_name() -> String {
    match file() {
        None => "none".into(),
        Some(path) => name_of(&path).unwrap_or_else(|| path.display().to_string()),
    }
}

/// One line describing what the selected config runs (see `run_summary`).
pub fn summary() -> Result<String> {
    let path = existing_file()?;
    Ok(match run_summary(&read(&path)?).as_str() {
        "-" => "nothing to run (identity only)".into(),
        summary => summary.to_string(),
    })
}

/// ` config=<name> (<file>)` (or ` config=<file>` outside the config directory, or
/// ` config=none (temporary node id)`) for the end of every startup banner.
pub fn banner_suffix() -> String {
    match file() {
        None => " config=none (temporary node id)".into(),
        Some(path) => {
            let shown = std::path::absolute(&path).unwrap_or(path);
            match name_of(&shown) {
                Some(name) => format!(" config={name} ({})", shown.display()),
                None => format!(" config={}", shown.display()),
            }
        }
    }
}

/// One named config, as listed by `proxy-rs configs`.
pub struct NamedConfig {
    pub name: String,
    pub path: PathBuf,
    /// Its node id and a summary of its `[run]`, or why the file couldn't be read.
    pub info: Result<(EndpointId, String)>,
}

/// The named configs in the config directory, sorted by name. Only reads.
pub fn list_named() -> Result<Vec<NamedConfig>> {
    let dir = config_dir()?;
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", dir.display())),
    };
    let mut configs = Vec::new();
    for entry in entries {
        let path = entry.with_context(|| format!("failed to read {}", dir.display()))?.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = name_of(&path) else { continue };
        let info = read(&path).and_then(|doc| Ok((key_in(&doc)?.public(), run_summary(&doc))));
        configs.push(NamedConfig { name, path, info });
    }
    configs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(configs)
}

/// The secret key in `doc`.
fn key_in(doc: &DocumentMut) -> Result<SecretKey> {
    let hex = doc
        .get(SECRET_KEY)
        .with_context(|| format!("no {SECRET_KEY}"))?
        .as_str()
        .with_context(|| format!("{SECRET_KEY} must be a string"))?;
    SecretKey::from_str(hex.trim()).with_context(|| format!("invalid {SECRET_KEY}"))
}

/// The `[run]` table of `doc`, if it has a non-empty one.
fn run_table(doc: &DocumentMut) -> Result<Option<&dyn toml_edit::TableLike>> {
    match doc.get(RUN) {
        None => Ok(None),
        Some(item) => {
            let table = item.as_table_like().with_context(|| format!("[{RUN}] must be a table"))?;
            Ok((!table.is_empty()).then_some(table))
        }
    }
}

/// One line describing what `doc`'s `[run]` does, e.g. `tunnel -> localhost:22` or
/// `listen 127.0.0.1:1080 -> "Plucky Narwhal" [3f1eb...58d]`.
fn run_summary(doc: &DocumentMut) -> String {
    let table = match run_table(doc) {
        Ok(Some(table)) => table,
        Ok(None) => return "-".into(),
        Err(e) => return format!("({e:#})"),
    };
    let text = |key: &str| -> String {
        match table.get(key).and_then(|i| i.as_value()) {
            Some(toml_edit::Value::String(s)) => s.value().clone(),
            Some(toml_edit::Value::Array(a)) => a.iter().map(value_text).collect::<Vec<_>>().join(","),
            Some(v) => value_text(v),
            None => "?".into(),
        }
    };
    let flag = |key: &str| table.get(key).and_then(|i| i.as_bool()).unwrap_or(false);
    match table.get(MODE).and_then(|i| i.as_str()) {
        Some(mode @ ("socks5" | "http")) => format!("{mode} targets={}", text("target")),
        Some("tunnel") => format!("tunnel -> {}:{}", text("remote-host"), text("remote-port")),
        Some("rsync") => {
            let volumes = text("volume");
            let names: Vec<&str> = volumes.split(',').map(|v| v.split(':').next().unwrap_or(v)).collect();
            format!("rsync volumes={}", names.join(","))
        }
        Some(other) => format!("{other}?"),
        None => {
            let server = match table.get("node-id").and_then(|i| i.as_str()).map(|id| EndpointId::from_str(id.trim())) {
                Some(Ok(id)) => {
                    let name = parse_ids(doc, SERVERS).ok().and_then(|s| s.into_iter().find(|(s, _)| *s == id)).and_then(|(_, n)| n);
                    match name {
                        Some(name) => format!("\"{name}\" [{}]", short_id(id)),
                        None => format!("[{}]", short_id(id)),
                    }
                }
                Some(Err(_)) => "(invalid node-id)".into(),
                None => "(no node-id)".into(),
            };
            let retry = if flag("retry") { " retry" } else { "" };
            if flag("pipe") {
                format!("pipe -> {server}")
            } else {
                format!("listen {} -> {server}{retry}", text("listen"))
            }
        }
    }
}

fn value_text(value: &toml_edit::Value) -> String {
    match value {
        toml_edit::Value::String(s) => s.value().clone(),
        other => other.to_string().trim().to_string(),
    }
}

/// The selected config's `[run]` as command-line arguments (`mode` first, as the
/// subcommand; then `--<key> <value>` per entry, repeated for arrays, a bare `--<key>` for
/// `true`), leaving out the keys in `skip`. Empty without a config, or without a `[run]`.
pub fn run_args(skip: &[&str]) -> Result<Vec<String>> {
    let Some(path) = file().filter(|p| p.exists()) else {
        return Ok(Vec::new());
    };
    args_from_run(&read(&path)?, &path, skip)
}

fn args_from_run(doc: &DocumentMut, path: &Path, skip: &[&str]) -> Result<Vec<String>> {
    let in_file = || format!("[{RUN}] in {}", path.display());
    let Some(table) = run_table(doc).with_context(in_file)? else {
        return Ok(Vec::new());
    };
    let mut args = Vec::new();
    if let Some(mode) = table.get(MODE) {
        args.push(mode.as_str().with_context(|| format!("{}: {MODE} must be a string", in_file()))?.to_string());
    }
    for (key, item) in table.iter() {
        if key == MODE || skip.contains(&key) {
            continue;
        }
        anyhow::ensure!(
            key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') && !["config", "save"].contains(&key),
            "{}: {key:?} is not a flag that can be saved",
            in_file()
        );
        let flag = format!("--{key}");
        let value = item.as_value().with_context(|| format!("{}: {key} must be a value", in_file()))?;
        match value {
            toml_edit::Value::Boolean(b) => {
                if *b.value() {
                    args.push(flag);
                }
            }
            toml_edit::Value::Array(values) => {
                for v in values.iter() {
                    args.extend([flag.clone(), value_text(v)]);
                }
            }
            toml_edit::Value::String(_) | toml_edit::Value::Integer(_) => args.extend([flag, value_text(value)]),
            _ => anyhow::bail!("{}: {key} must be a string, number, true/false or a list", in_file()),
        }
    }
    Ok(args)
}

/// Replaces the selected config's `[run]` with `entries` (creating the file if needed),
/// keeping the table's place and comments.
pub fn save_run(entries: Vec<(&str, toml_edit::Value)>) -> Result<()> {
    let path = writable_file()?;
    let mut doc = read(&path)?;
    let table = doc
        .entry(RUN)
        .or_insert(toml_edit::table())
        .as_table_mut()
        .with_context(|| format!("[{RUN}] in {} must be a table", path.display()))?;
    table.clear();
    for (key, value) in entries {
        table.insert(key, toml_edit::Item::Value(value));
    }
    replace(&path, &doc.to_string())
}

/// Adds `ids` to the selected config's `[clients]` (with no label), keeping existing
/// entries and their labels. Returns how many were new.
pub fn add_clients(ids: &[EndpointId]) -> Result<usize> {
    let path = writable_file()?;
    let content = std::fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut doc: DocumentMut = content.parse().with_context(|| format!("invalid {}", path.display()))?;
    let known: Vec<EndpointId> = parse_ids(&doc, CLIENTS)?.into_iter().map(|(id, _)| id).collect();
    let new: Vec<&EndpointId> = ids.iter().filter(|id| !known.contains(id)).collect();
    if new.is_empty() {
        return Ok(0);
    }
    let entries = doc
        .entry(CLIENTS)
        .or_insert(toml_edit::table())
        .as_table_like_mut()
        .with_context(|| format!("[{CLIENTS}] must be a table"))?;
    for id in &new {
        entries.insert(&id.to_string(), toml_edit::value(""));
    }
    replace(&path, &doc.to_string())?;
    Ok(new.len())
}

/// Content of a new config file. Both tables are empty, so on its own (no `--allow`) a
/// server using it is open to any client.
fn template(secret_key_hex: &str) -> String {
    format!(
        "\
# proxy-rs config: this node's identity, what it runs, the servers it knows (when run as
# a client) and the clients it admits (when run as a server). Each config is its own node,
# with its own node id: `proxy-rs configs` lists them.

# This node's secret key; its node id (`proxy-rs whoami`) derives from it. Keep it private.
{SECRET_KEY} = \"{secret_key_hex}\"

# What `proxy-rs --config <name>` runs, written by --save: a server (mode = \"socks5\",
# \"http\", \"tunnel\" or \"rsync\", plus that mode's flags) or a client (listen or pipe,
# node-id, retry). Keys are the long flag names. Client flags given with --config
# override the saved ones; a mode, --listen or --pipe on the command line replaces it all.
[{RUN}]

# Servers this node connects to: <node-id> = \"<name>\" (\"\" for none). Pass the name as
# --name instead of -n <node-id>. Added by --save, or by picking <new> in the menu.
[{SERVERS}]

# Clients allowed to connect to this node: <node-id> = \"<label>\" (\"\" for none; shown when
# that client connects). Get a client's id with `proxy-rs --config <name> whoami` there.
# Re-read on every connection: edit to add or revoke clients, no restart needed.
# If this table is empty and the server has no --allow, ANY client may connect.
[{CLIENTS}]
# 7c41d2...9e0b = \"laptop\"
"
    )
}

fn new_key_hex() -> String {
    SecretKey::generate().to_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn read(path: &Path) -> Result<DocumentMut> {
    let content = std::fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    content.parse().with_context(|| format!("invalid {}", path.display()))
}

/// Writes `content` to a private (0600) temp file next to `path` and returns its path.
fn write_temp(path: &Path, content: &str) -> Result<PathBuf> {
    let tmp = path.with_file_name(format!(
        "{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("config"),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp).with_context(|| format!("failed to write {}", tmp.display()))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(tmp)
}

/// Replaces `path` atomically, so a crash can't leave a half-written file (and lose the key).
fn replace(path: &Path, content: &str) -> Result<()> {
    let tmp = write_temp(path, content)?;
    std::fs::rename(&tmp, path).with_context(|| format!("failed to write {}", path.display()))
}

/// Creates the config file with a new key. Safe against several processes starting at once:
/// the temp file is hard-linked into place, which fails if another process got there first,
/// and everyone then reads the winner's file.
fn create(path: &Path) -> Result<()> {
    let tmp = write_temp(path, &template(&new_key_hex()))?;
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => {
            info!("Created {} with a new secret key", path.display());
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).with_context(|| format!("failed to write {}", path.display())),
    }
}

/// This node's secret key, which determines its node id: the temporary one without
/// `--config`, else the config file's. With `--save`, creates the file if it's missing and
/// adds a key to a (hand-written) file that has none; without, those are errors.
pub fn load_secret_key() -> Result<SecretKey> {
    let path = match selection() {
        Selection::Temporary(key) => return Ok(key.clone()),
        Selection::File { path, save: true } if !path.exists() => writable_file()?,
        Selection::File { path, .. } => path.clone(),
    };
    let mut doc = read(&path)?;
    if doc.get(SECRET_KEY).is_none() {
        anyhow::ensure!(saving(), "{} has no {SECRET_KEY}; add --save to give it one", path.display());
        doc.insert(SECRET_KEY, toml_edit::value(new_key_hex()));
        replace(&path, &doc.to_string())?;
        info!("Added a new secret key to {}", path.display());
    }
    key_in(&doc).with_context(|| format!("invalid {}", path.display()))
}

/// The `<node-id> = "<label>"` entries of `table`, in file order. An empty label is `None`.
fn parse_ids(doc: &DocumentMut, table: &str) -> Result<Vec<(EndpointId, Option<String>)>> {
    let Some(item) = doc.get(table) else {
        return Ok(Vec::new());
    };
    let entries = item.as_table_like().with_context(|| format!("[{table}] must be a table"))?;
    entries
        .iter()
        .map(|(key, value)| {
            let id = EndpointId::from_str(key).with_context(|| format!("[{table}]: invalid node id {key:?}"))?;
            let label = value.as_str().with_context(|| format!("[{table}] {key}: expected a quoted string"))?.trim();
            Ok((id, (!label.is_empty()).then(|| label.to_string())))
        })
        .collect()
}

/// Reads the ids in `table` of the config file at `path`. A missing file counts as empty.
pub fn read_ids(path: &Path, table: &str) -> Result<Vec<(EndpointId, Option<String>)>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let doc = read(path)?;
    parse_ids(&doc, table).with_context(|| format!("invalid {}", path.display()))
}

/// `content` with `id = "<label>"` in `table`: an existing entry is changed in place, a new
/// one is added at the end of the table; entries for `remove` are dropped. Everything else,
/// comments included, is kept.
fn set_id(content: &str, table: &str, id: EndpointId, label: Option<&str>, remove: &[EndpointId]) -> Result<String> {
    let mut doc: DocumentMut = content.parse()?;
    let entries = doc
        .entry(table)
        .or_insert(toml_edit::table())
        .as_table_like_mut()
        .with_context(|| format!("[{table}] must be a table"))?;
    for id in remove {
        entries.remove(&id.to_string());
    }
    entries.insert(&id.to_string(), toml_edit::value(label.unwrap_or_default()));
    Ok(doc.to_string())
}

/// Saves a server (and its name) to the config file's `[servers]`, dropping the entries for
/// `remove` (servers whose name it takes over).
pub fn save_server(id: EndpointId, name: Option<&str>, remove: &[EndpointId]) -> Result<()> {
    let path = writable_file()?;
    info!("Saving server [{}] to {}", short_id(id), path.display());
    let content = std::fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let updated = set_id(&content, SERVERS, id, name, remove).with_context(|| format!("invalid {}", path.display()))?;
    replace(&path, &updated)
}

/// Whether `item` holds any entry; used to tell "table present but empty".
#[cfg(test)]
fn is_empty_table(item: &toml_edit::Item) -> bool {
    item.as_table_like().is_some_and(|t| t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> (EndpointId, EndpointId, EndpointId) {
        let id = |n: u8| SecretKey::from_bytes(&[n; 32]).public();
        (id(1), id(2), id(3))
    }

    #[test]
    fn config_arg_is_a_name_unless_it_looks_like_a_path() {
        assert_eq!(parse_config_arg("homelab"), Ok(ConfigArg::Name("homelab")));
        assert_eq!(parse_config_arg("my_server-2"), Ok(ConfigArg::Name("my_server-2")));
        assert_eq!(parse_config_arg("server.toml"), Ok(ConfigArg::Path(Path::new("server.toml"))));
        assert_eq!(parse_config_arg("./server"), Ok(ConfigArg::Path(Path::new("./server"))));
        assert_eq!(parse_config_arg("/etc/proxy.conf"), Ok(ConfigArg::Path(Path::new("/etc/proxy.conf"))));
        for bad in ["", "..", ".", "my server", "a.b", "\u{e9}t\u{e9}"] {
            assert!(parse_config_arg(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn suggests_close_names_only() {
        let names = vec!["ssh".to_string(), "homelab".to_string()];
        assert_eq!(closest("shh", &names), Some(&names[0]));
        assert_eq!(closest("Homelb", &names), Some(&names[1]));
        assert_eq!(closest("socks", &names), None);
    }

    fn run_doc(run: &str) -> DocumentMut {
        format!("secret-key = \"k\"\n[run]\n{run}").parse().unwrap()
    }

    #[test]
    fn run_becomes_arguments() {
        let args = |run: &str, skip: &[&str]| args_from_run(&run_doc(run), Path::new("x.toml"), skip);
        let run = "mode = \"socks5\"\ntarget = [\"a:1\", \"b:*\"]\n";
        assert_eq!(args(run, &[]).unwrap(), ["socks5", "--target", "a:1", "--target", "b:*"]);
        let run = "listen = \"127.0.0.1:1080\"\nnode-id = \"abc\"\nretry = true\npipe = false\n";
        assert_eq!(args(run, &[]).unwrap(), ["--listen", "127.0.0.1:1080", "--node-id", "abc", "--retry"]);
        assert_eq!(args(run, &["node-id", "retry"]).unwrap(), ["--listen", "127.0.0.1:1080"]);
        assert_eq!(args("mode = \"tunnel\"\nremote-port = 22\n", &[]).unwrap(), ["tunnel", "--remote-port", "22"]);
        assert!(args("", &[]).unwrap().is_empty());
        assert!(args("config = \"other\"\n", &[]).is_err());
        assert!(args("Listen = \"x\"\n", &[]).is_err());
    }

    #[test]
    fn summarizes_runs() {
        let (a, _, _) = ids();
        assert_eq!(run_summary(&run_doc("mode = \"tunnel\"\nremote-host = \"localhost\"\nremote-port = 22\n")), "tunnel -> localhost:22");
        assert_eq!(run_summary(&run_doc("mode = \"socks5\"\ntarget = [\"*.lan:*\", \"x:1\"]\n")), "socks5 targets=*.lan:*,x:1");
        assert_eq!(run_summary(&run_doc("mode = \"rsync\"\nvolume = [\"media:/m\", \"home:/h\"]\n")), "rsync volumes=media,home");
        let doc: DocumentMut = format!("[run]\nlisten = \"127.0.0.1:1080\"\nnode-id = \"{a}\"\nretry = true\n[servers]\n{a} = \"Home\"\n").parse().unwrap();
        assert_eq!(run_summary(&doc), format!("listen 127.0.0.1:1080 -> \"Home\" [{}] retry", short_id(a)));
        assert_eq!(run_summary(&run_doc("")), "-");
    }

    #[test]
    fn named_configs_live_in_the_config_dir() {
        let dir = Path::new("/home/u/.proxy-rs");
        assert_eq!(named_path(dir, "homelab"), Path::new("/home/u/.proxy-rs/homelab.toml"));
    }

    #[test]
    fn template_has_a_key_and_no_ids() {
        let hex = new_key_hex();
        let doc: DocumentMut = template(&hex).parse().unwrap();
        assert_eq!(doc[SECRET_KEY].as_str(), Some(hex.as_str()));
        assert!(SecretKey::from_str(&hex).is_ok());
        assert!(is_empty_table(&doc[RUN]) && is_empty_table(&doc[SERVERS]) && is_empty_table(&doc[CLIENTS]));
    }

    #[test]
    fn parses_ids_and_labels_in_order() {
        let (a, b, _) = ids();
        let doc: DocumentMut = format!("[clients]\n# laptop and phone\n{a} = \"\"\n{b} = \" Dan Bowers PC \"\n").parse().unwrap();
        assert_eq!(parse_ids(&doc, CLIENTS).unwrap(), vec![(a, None), (b, Some("Dan Bowers PC".to_string()))]);
        assert!(parse_ids(&doc, SERVERS).unwrap().is_empty());
    }

    #[test]
    fn invalid_id_or_value_is_an_error() {
        let (a, _, _) = ids();
        let doc: DocumentMut = "[clients]\nnot-a-node-id = \"x\"\n".parse().unwrap();
        assert!(format!("{:#}", parse_ids(&doc, CLIENTS).unwrap_err()).contains("not-a-node-id"));
        let doc: DocumentMut = format!("[clients]\n{a} = 5\n").parse().unwrap();
        assert!(parse_ids(&doc, CLIENTS).is_err());
    }

    #[test]
    fn renames_in_place_keeping_comments_and_the_key() {
        let (a, b, _) = ids();
        let content = format!("secret-key = \"k\" # mine\n\n# saved\n[servers]\n{a} = \"Old\"\n{b} = \"Other\"\n\n[clients]\n# none\n");
        let out = set_id(&content, SERVERS, a, Some("New Name"), &[]).unwrap();
        assert_eq!(out, content.replace("Old", "New Name"));
    }

    #[test]
    fn adds_unknown_id_and_creates_the_table() {
        let (a, b, _) = ids();
        let out = set_id(&format!("[servers]\n{a} = \"One\"\n"), SERVERS, b, None, &[]).unwrap();
        assert_eq!(out, format!("[servers]\n{a} = \"One\"\n{b} = \"\"\n"));
        let out = set_id("secret-key = \"k\"\n", SERVERS, a, Some("One"), &[]).unwrap();
        assert_eq!(out, format!("secret-key = \"k\"\n\n[servers]\n{a} = \"One\"\n"));
    }

    #[test]
    fn removes_servers_whose_name_is_taken_over() {
        let (a, b, c) = ids();
        let content = format!("[servers]\n{a} = \"Home\"\n{b} = \"Work\"\n");
        let out = set_id(&content, SERVERS, c, Some("Home"), &[a]).unwrap();
        assert_eq!(out, format!("[servers]\n{b} = \"Work\"\n{c} = \"Home\"\n"));
    }
}

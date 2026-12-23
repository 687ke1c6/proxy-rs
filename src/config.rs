//! The config file: one TOML file per instance, `~/.proxy-rs/config.toml` (or
//! `--config`/`PROXY_RS_CONFIG`), holding this node's secret key (so its node id), the servers
//! it knows (client side), the clients it admits (server side) and its saved runs
//! (`[run.<name>]`). Created on first use: an instance always has the same identity.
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

/// Table of saved runs, `[run.<name>]`: what `proxy-rs run <name>` runs, as
/// `<long-flag-name> = <value>` pairs (`mode` is the subcommand; absent = client).
pub const RUN: &str = "run";
/// Table of servers this node connects to as a client: `<node-id> = "<name>"`.
pub const SERVERS: &str = "servers";
/// Table of clients admitted when this node runs as a server: `<node-id> = "<label>"`.
pub const CLIENTS: &str = "clients";
const SECRET_KEY: &str = "secret-key";
const MODE: &str = "mode";
/// The values `mode` may have in a saved run: the server modes.
const MODES: &[&str] = &["socks5", "http", "tunnel", "rsync"];

static OVERRIDE: OnceLock<PathBuf> = OnceLock::new();
static SAVING: OnceLock<bool> = OnceLock::new();

/// Points the instance at the config file `path` (from `--config`/`PROXY_RS_CONFIG`)
/// instead of `~/.proxy-rs/config.toml`, and records whether `--save` was given. Call once,
/// before anything reads the config.
pub fn init(path: Option<PathBuf>, save: bool) {
    if let Some(path) = path {
        let _ = OVERRIDE.set(path);
    }
    let _ = SAVING.set(save);
}

/// Whether `--save` was given: the only time `[run]`, `[clients]` and (outside the menu)
/// `[servers]` are written.
pub fn saving() -> bool {
    SAVING.get().copied().unwrap_or(false)
}

/// The config file, `~/.proxy-rs/config.toml` unless overridden, created (with its
/// directory and a new key) if missing.
pub fn config_path() -> Result<PathBuf> {
    let path = match OVERRIDE.get() {
        Some(path) => path.clone(),
        None => dirs::home_dir().context("failed to determine home directory")?.join(".proxy-rs").join("config.toml"),
    };
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    }
    if !path.exists() {
        create(&path)?;
    }
    Ok(path)
}

/// ` config=<file>` for the end of every startup banner, as an absolute path.
pub fn banner_suffix() -> String {
    match config_path() {
        Ok(path) => format!(" config={}", std::path::absolute(&path).unwrap_or(path).display()),
        Err(e) => format!(" config=? ({e:#})"),
    }
}

/// Whether `name` can name a saved run: letters, digits, `-` and `_`.
pub fn is_valid_run_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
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

/// The secret key in `doc`.
fn key_in(doc: &DocumentMut) -> Result<SecretKey> {
    let hex = doc
        .get(SECRET_KEY)
        .with_context(|| format!("no {SECRET_KEY}"))?
        .as_str()
        .with_context(|| format!("{SECRET_KEY} must be a string"))?;
    SecretKey::from_str(hex.trim()).with_context(|| format!("invalid {SECRET_KEY}"))
}

/// The saved runs in `doc`, in file order.
fn runs_in(doc: &DocumentMut) -> Result<Vec<(&str, &dyn toml_edit::TableLike)>> {
    let Some(item) = doc.get(RUN) else { return Ok(Vec::new()) };
    let runs = item.as_table_like().with_context(|| format!("[{RUN}] must be a table of [{RUN}.<name>] tables"))?;
    runs.iter()
        .map(|(name, item)| {
            let table = item.as_table_like().with_context(|| format!("[{RUN}.{name}] must be a table"))?;
            Ok((name, table))
        })
        .collect()
}

/// The saved runs, `(name, summary)`, in file order.
pub fn list_runs() -> Result<Vec<(String, String)>> {
    let path = config_path()?;
    let doc = read(&path)?;
    let runs = runs_in(&doc).with_context(|| format!("invalid {}", path.display()))?;
    Ok(runs.into_iter().map(|(name, table)| (name.to_string(), run_summary(&doc, table))).collect())
}

/// One line describing what a saved run does, e.g. `tunnel -> localhost:22` or
/// `listen 127.0.0.1:1080 -> "Plucky Narwhal" [3f1eb...58d]`; server names come from `doc`'s
/// `[servers]`.
fn run_summary(doc: &DocumentMut, table: &dyn toml_edit::TableLike) -> String {
    let text = |key: &str| -> String {
        match table.get(key).and_then(|i| i.as_value()) {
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

/// The saved run `name` as command-line arguments (`mode` first, as the subcommand; then
/// `--<key> <value>` per entry, repeated for arrays, a bare `--<key>` for `true`), leaving
/// out the keys in `skip`. An unknown name is an error that lists the saved ones.
pub fn run_args(name: &str, skip: &[&str]) -> Result<Vec<String>> {
    let path = config_path()?;
    let doc = read(&path)?;
    args_from_run(&doc, name, skip).with_context(|| format!("in {}", path.display()))
}

fn args_from_run(doc: &DocumentMut, name: &str, skip: &[&str]) -> Result<Vec<String>> {
    let runs = runs_in(doc)?;
    let Some((_, table)) = runs.iter().find(|(n, _)| *n == name) else {
        let names: Vec<String> = runs.iter().map(|(n, _)| n.to_string()).collect();
        let hint = match closest(name, &names) {
            Some(close) => format!(" (did you mean {close:?}?)"),
            None if names.is_empty() => "; save one with `<command> --save <name>`".into(),
            None => format!("; saved runs: {}", names.join(", ")),
        };
        anyhow::bail!("no saved run named {name:?}{hint}");
    };
    let in_run = || format!("[{RUN}.{name}]");
    let mut args = Vec::new();
    if let Some(mode) = table.get(MODE) {
        let mode = mode.as_str().filter(|m| MODES.contains(m));
        args.push(mode.with_context(|| format!("{}: {MODE} must be one of {}", in_run(), MODES.join(", ")))?.to_string());
    }
    for (key, item) in table.iter() {
        if key == MODE || skip.contains(&key) {
            continue;
        }
        anyhow::ensure!(
            key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') && !["config", "save"].contains(&key),
            "{}: {key:?} is not a flag that can be saved",
            in_run()
        );
        let flag = format!("--{key}");
        let value = item.as_value().with_context(|| format!("{}: {key} must be a value", in_run()))?;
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
            _ => anyhow::bail!("{}: {key} must be a string, number, true/false or a list", in_run()),
        }
    }
    Ok(args)
}

/// Writes `entries` as the saved run `name` (replacing it if it exists, in place), and
/// returns its summary and whether it replaced one.
pub fn save_run(name: &str, entries: Vec<(&str, toml_edit::Value)>) -> Result<(String, bool)> {
    let path = config_path()?;
    let mut doc = read(&path)?;
    let invalid = || format!("[{RUN}] in {} must be a table of [{RUN}.<name>] tables", path.display());
    let runs = doc.entry(RUN).or_insert_with(|| {
        let mut runs = toml_edit::Table::new();
        runs.set_implicit(true); // just the [run.<name>] headers, no bare [run]
        toml_edit::Item::Table(runs)
    });
    let runs = runs.as_table_mut().with_context(invalid)?;
    let replaced = runs.contains_key(name);
    let run = runs.entry(name).or_insert(toml_edit::table()).as_table_mut().with_context(invalid)?;
    run.clear();
    for (key, value) in entries {
        run.insert(key, toml_edit::Item::Value(value));
    }
    replace(&path, &doc.to_string())?;
    let doc = read(&path)?;
    let summary = runs_in(&doc)?.into_iter().find(|(n, _)| *n == name).map(|(_, t)| run_summary(&doc, t)).unwrap_or_default();
    Ok((summary, replaced))
}

/// Adds `ids` to `[clients]` (with no label), keeping existing entries and their labels.
/// Returns how many were new.
pub fn add_clients(ids: &[EndpointId]) -> Result<usize> {
    let path = config_path()?;
    let mut doc = read(&path)?;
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
# proxy-rs config: this instance's identity, the servers it knows (when run as a client),
# the clients it admits (when run as a server) and its saved runs.

# This node's secret key; its node id (`proxy-rs whoami`) derives from it. Keep it private.
{SECRET_KEY} = \"{secret_key_hex}\"

# Saved runs, one [{RUN}.<name>] table each: `<command> --save <name>` writes one,
# `proxy-rs run <name>` runs it, `proxy-rs runs` lists them. Keys are the long flag names:
# a server has mode = \"socks5\", \"http\", \"tunnel\" or \"rsync\" plus that mode's flags; a
# client has listen or pipe = true, node-id, retry. For example:
# [{RUN}.ssh]
# mode = \"tunnel\"
# remote-host = \"localhost\"
# remote-port = 22

# Servers this node connects to: <node-id> = \"<name>\" (\"\" for none). Pass the name as
# --name instead of -n <node-id>. Added by --save, or by picking <new> in the menu.
[{SERVERS}]

# Clients allowed to connect to this node: <node-id> = \"<label>\" (\"\" for none; shown when
# that client connects). Get a client's id with `proxy-rs whoami` on its machine.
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

/// This node's secret key, which determines its stable node id. Creates the config file if
/// it's missing, and adds a key to a (hand-written) file that has none.
pub fn load_secret_key() -> Result<SecretKey> {
    let path = config_path()?;
    let mut doc = read(&path)?;
    if doc.get(SECRET_KEY).is_none() {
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
    let path = config_path()?;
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
    fn suggests_close_names_only() {
        let names = vec!["ssh".to_string(), "homelab".to_string()];
        assert_eq!(closest("shh", &names), Some(&names[0]));
        assert_eq!(closest("Homelb", &names), Some(&names[1]));
        assert_eq!(closest("socks", &names), None);
    }

    #[test]
    fn run_names() {
        assert!(is_valid_run_name("ssh") && is_valid_run_name("my_server-2"));
        for bad in ["", "a.b", "my server", "a/b"] {
            assert!(!is_valid_run_name(bad), "{bad:?}");
        }
    }

    fn run_doc(run: &str) -> DocumentMut {
        format!("secret-key = \"k\"\n[run.x]\n{run}").parse().unwrap()
    }

    #[test]
    fn run_becomes_arguments() {
        let args = |run: &str, skip: &[&str]| args_from_run(&run_doc(run), "x", skip);
        let run = "mode = \"socks5\"\ntarget = [\"a:1\", \"b:*\"]\n";
        assert_eq!(args(run, &[]).unwrap(), ["socks5", "--target", "a:1", "--target", "b:*"]);
        let run = "listen = \"127.0.0.1:1080\"\nnode-id = \"abc\"\nretry = true\npipe = false\n";
        assert_eq!(args(run, &[]).unwrap(), ["--listen", "127.0.0.1:1080", "--node-id", "abc", "--retry"]);
        assert_eq!(args(run, &["node-id", "retry"]).unwrap(), ["--listen", "127.0.0.1:1080"]);
        assert_eq!(args("mode = \"tunnel\"\nremote-port = 22\n", &[]).unwrap(), ["tunnel", "--remote-port", "22"]);
        assert!(args("", &[]).unwrap().is_empty());
        assert!(args("config = \"other\"\n", &[]).is_err());
        assert!(args("Listen = \"x\"\n", &[]).is_err());
        assert!(args("mode = \"run\"\n", &[]).is_err(), "mode must be a server mode");
    }

    #[test]
    fn unknown_run_suggests_a_name() {
        let doc: DocumentMut = "[run.ssh]\nmode = \"tunnel\"\n[run.backup]\npipe = true\n".parse().unwrap();
        let err = format!("{:#}", args_from_run(&doc, "shh", &[]).unwrap_err());
        assert!(err.contains("did you mean \"ssh\""), "{err}");
        let err = format!("{:#}", args_from_run(&doc, "zzzzzz", &[]).unwrap_err());
        assert!(err.contains("ssh, backup"), "{err}");
    }

    #[test]
    fn summarizes_runs() {
        let (a, _, _) = ids();
        let summary = |run: &str| {
            let doc = run_doc(run);
            let runs = runs_in(&doc).unwrap();
            run_summary(&doc, runs[0].1)
        };
        assert_eq!(summary("mode = \"tunnel\"\nremote-host = \"localhost\"\nremote-port = 22\n"), "tunnel -> localhost:22");
        assert_eq!(summary("mode = \"socks5\"\ntarget = [\"*.lan:*\", \"x:1\"]\n"), "socks5 targets=*.lan:*,x:1");
        assert_eq!(summary("mode = \"rsync\"\nvolume = [\"media:/m\", \"home:/h\"]\n"), "rsync volumes=media,home");
        let doc: DocumentMut = format!("[run.x]\nlisten = \"127.0.0.1:1080\"\nnode-id = \"{a}\"\nretry = true\n[servers]\n{a} = \"Home\"\n").parse().unwrap();
        let runs = runs_in(&doc).unwrap();
        assert_eq!(run_summary(&doc, runs[0].1), format!("listen 127.0.0.1:1080 -> \"Home\" [{}] retry", short_id(a)));
    }

    #[test]
    fn template_has_a_key_and_no_ids() {
        let hex = new_key_hex();
        let doc: DocumentMut = template(&hex).parse().unwrap();
        assert_eq!(doc[SECRET_KEY].as_str(), Some(hex.as_str()));
        assert!(SecretKey::from_str(&hex).is_ok());
        assert!(doc.get(RUN).is_none() && is_empty_table(&doc[SERVERS]) && is_empty_table(&doc[CLIENTS]));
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

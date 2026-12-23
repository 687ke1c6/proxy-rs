use anyhow::{Context, Result};
use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, FromArgMatches};
use iroh::EndpointId;
use std::ffi::OsString;
use std::str::FromStr;

mod allowlist;
mod cli;
mod client;
mod config;
mod errors;
mod http;
mod identity;
mod protocols;
mod server;
mod signals;
mod socks5;
mod stream_helpers;

use cli::{CLIENT_ARG_IDS, Cli, ClientArgs, Command, ProxyArgs, RsyncArgs, TunnelArgs};
use client::client::{run_listen, run_pipe};
use protocols::stream::{stream_protocol_handler::Mode, target_policy::TargetPolicy};

/// Start of each mode's one-line startup summary, e.g. `proxy-rs v0.1.2 socks5 targets=*:* clients=any`.
pub const BANNER: &str = concat!(env!("CARGO_PKG_NAME"), " v", env!("CARGO_PKG_VERSION"));

/// What a client invocation (no subcommand) does.
enum ClientRun {
    Listen { addr: String, retry: bool },
    Pipe { args: Vec<String> },
}

/// Works out the client mode from the flags. Only flags given on the command line count
/// for conflicts, so an exported `PROXY_RS_LISTEN` doesn't get in the way of `--pipe`.
fn client_run(client: &ClientArgs, on_cli: impl Fn(&str) -> bool) -> Result<ClientRun, String> {
    if client.pipe {
        if on_cli("listen") {
            return Err("--listen and --pipe can't be used together".into());
        }
        if on_cli("retry") {
            return Err("--retry only applies to --listen".into());
        }
        return Ok(ClientRun::Pipe { args: client.args.clone() });
    }
    if let Some(first) = client.args.first() {
        return Err(format!(
            "unrecognized command '{first}': server modes are socks5, http, tunnel and rsync; \
             extra arguments are only accepted with --pipe"
        ));
    }
    match &client.listen {
        Some(addr) => Ok(ClientRun::Listen { addr: addr.clone(), retry: client.retry }),
        None => Err("nothing to do: pass a server mode (socks5, http, tunnel, rsync), or --listen <ADDR> / --pipe to run a client".into()),
    }
}

/// `proxy-rs configs`: one line per named config, `<name>  <run>  <node id>`, the one in
/// use marked with `*`. Read-only: creates nothing.
fn list_configs() -> Result<()> {
    let dir = config::config_dir()?;
    let configs = config::list_named()?;
    if configs.is_empty() {
        eprintln!("No configs in {} yet; `proxy-rs --config <NAME> whoami --save` creates one.", dir.display());
        return Ok(());
    }
    let current = config::file().and_then(|p| std::path::absolute(p).ok());
    let rows: Vec<(char, String, String, String)> = configs
        .into_iter()
        .map(|c| {
            let mark = if current.as_deref() == Some(c.path.as_path()) { '*' } else { ' ' };
            let (run, id) = match c.info {
                Ok((id, run)) => (run, id.to_string()),
                Err(e) => ("?".into(), format!("({e:#})")),
            };
            (mark, c.name, run, id)
        })
        .collect();
    let name_width = rows.iter().map(|r| r.1.len()).max().unwrap_or(0);
    let run_width = rows.iter().map(|r| r.2.chars().count()).max().unwrap_or(0);
    for (mark, name, run, id) in rows {
        println!("{mark} {name:name_width$}  {run:run_width$}  {id}");
    }
    Ok(())
}

/// Puts the config's saved `[run]` in front of the command line, when the command line
/// doesn't say what to run itself (no mode, no `--listen`/`--pipe`). Client flags given on
/// the command line (`-n`/`--name`, `--retry`) replace the saved ones; anything else (like
/// rsync's trailing arguments to a saved `--pipe`) is kept as is.
fn with_saved_run(matches: ArgMatches, cli: Cli) -> (ArgMatches, Cli) {
    let on_cli = |id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);
    if cli.command.is_some() || on_cli("listen") || on_cli("pipe") {
        return (matches, cli);
    }
    let mut skip = Vec::new();
    if on_cli("node_id") || on_cli("name") {
        skip.push("node-id");
    }
    if on_cli("retry") {
        skip.push("retry");
    }
    let saved = config::run_args(&skip).unwrap_or_else(|e| {
        eprintln!("Error: {e:#}");
        std::process::exit(2)
    });
    if saved.is_empty() {
        return (matches, cli);
    }
    let mut argv: Vec<OsString> = std::env::args_os().collect();
    let rest = argv.split_off(1.min(argv.len()));
    argv.extend(saved.iter().map(OsString::from));
    argv.extend(rest);
    let matches = Cli::command().try_get_matches_from(&argv).unwrap_or_else(|e| {
        let _ = e.print();
        eprintln!("(the saved run of config {} is: {})", config::display_name(), saved.join(" "));
        std::process::exit(e.exit_code())
    });
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    (matches, cli)
}

fn string_array(values: &[String]) -> toml_edit::Value {
    values.iter().collect::<toml_edit::Array>().into()
}

fn parse_allow(allow: &[String]) -> Result<Vec<EndpointId>> {
    allow
        .iter()
        .map(|id| EndpointId::from_str(id.trim()).with_context(|| format!("invalid --allow node id {id:?}")))
        .collect()
}

/// `--save`: writes the run (validated first, as a real run would) into the config instead
/// of running it. `--allow` ids go to `[clients]` and a client's server to `[servers]`, never
/// into `[run]`. Messages go to stderr; this node's id is the only stdout.
fn save(command: Option<Command>, client_run: Option<ClientRun>, node_id: Option<String>, name: Option<String>) -> Result<()> {
    use toml_edit::Value;
    let mode = match &command {
        Some(Command::Socks5(_)) => Some("socks5"),
        Some(Command::Http(_)) => Some("http"),
        Some(Command::Tunnel(_)) => Some("tunnel"),
        Some(Command::Rsync(_)) => Some("rsync"),
        _ => None,
    };
    let mut clients = Vec::new();
    let run: Option<Vec<(&str, Value)>> = match (command, client_run) {
        (Some(Command::Socks5(ProxyArgs { target, allow })), _) | (Some(Command::Http(ProxyArgs { target, allow })), _) => {
            TargetPolicy::parse(&target)?;
            clients = parse_allow(&allow.allow)?;
            Some(vec![("target", string_array(&target))])
        }
        (Some(Command::Tunnel(TunnelArgs { remote_host, remote_port, allow })), _) => {
            clients = parse_allow(&allow.allow)?;
            Some(vec![("remote-host", remote_host.into()), ("remote-port", i64::from(remote_port).into())])
        }
        (Some(Command::Rsync(RsyncArgs { volumes, allow })), _) => {
            // Saved resolved, so the run doesn't depend on the directory it's started from.
            let resolved = server::parse_volumes(&volumes)?;
            let specs: Vec<String> = volumes
                .iter()
                .filter_map(|spec| spec.split_once(':'))
                .map(|(name, _)| format!("{name}:{}", resolved[name].display()))
                .collect();
            clients = parse_allow(&allow.allow)?;
            Some(vec![("volume", string_array(&specs))])
        }
        (Some(Command::Whoami), _) | (None, None) => None,
        (Some(Command::Configs), _) => unreachable!("rejected before saving"),
        (None, Some(ClientRun::Listen { addr, retry })) => {
            let (_, id) = client::client_helpers::resolve_node_id(node_id, name)?;
            let mut run = vec![("listen", addr.into()), ("node-id", id.to_string().into())];
            if retry {
                run.push(("retry", true.into()));
            }
            Some(run)
        }
        (None, Some(ClientRun::Pipe { args })) => {
            anyhow::ensure!(args.is_empty(), "--save doesn't keep --pipe arguments: they're given on each run (e.g. by rsync)");
            let (_, id) = client::client_helpers::resolve_node_id(node_id, name)?;
            Some(vec![("pipe", true.into()), ("node-id", id.to_string().into())])
        }
    };
    let run = run.map(|mut entries| {
        if let Some(mode) = mode {
            entries.insert(0, ("mode", mode.into()));
        }
        entries
    });

    let path = config::file().map(|p| std::path::absolute(&p).unwrap_or(p)).context("--save needs --config")?;
    let existed = path.exists();
    // Creates the config (with a new key) if this is its first save.
    let id = config::load_secret_key()?.public();
    let saved_run = run.is_some();
    if let Some(run) = run {
        config::save_run(run)?;
    }
    let added = if clients.is_empty() { 0 } else { config::add_clients(&clients)? };

    let shown = config::display_name();
    if !existed {
        eprintln!("Created config {shown} ({}) with a new node id", path.display());
    }
    if added > 0 {
        eprintln!("Added {added} client(s) to [clients] of config {shown} (give them labels there)");
    }
    if saved_run {
        eprintln!("Saved the run of config {shown}: {}", config::summary()?);
        eprintln!("Run it with: proxy-rs --config {shown}");
    }
    println!("{id}");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let usage_error = |msg: String| -> ! { Cli::command().error(ErrorKind::ArgumentConflict, msg).exit() };

    // First, so every banner (and anything else) sees the right identity.
    config::select(cli.config.as_deref(), cli.save)
        .unwrap_or_else(|msg| Cli::command().error(ErrorKind::ValueValidation, msg).exit());
    let (matches, cli) = with_saved_run(matches, cli);
    let on_cli = |id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);

    // A subcommand is a server mode (or whoami/configs); without one, the client flags say
    // what to do. With --save, having nothing to run just creates the config.
    let nothing_to_run = cli.command.is_none() && cli.client.listen.is_none() && !cli.client.pipe && cli.client.args.is_empty();
    let client_run = match &cli.command {
        Some(_) => {
            if CLIENT_ARG_IDS.iter().any(|id| on_cli(id)) {
                usage_error("--listen, --pipe, -n/--node-id, --name and --retry are client flags; they can't be combined with a server mode, whoami or configs".into());
            }
            None
        }
        None if nothing_to_run && cli.save => None,
        None if nothing_to_run && config::file().is_some() => usage_error(format!(
            "config {} has no saved run: give a server mode, or --listen/--pipe (add --save to keep it)",
            config::display_name()
        )),
        None => Some(client_run(&cli.client, on_cli).unwrap_or_else(|msg| usage_error(msg))),
    };
    match &cli.command {
        Some(Command::Configs) if cli.save => usage_error("--save doesn't apply to configs".into()),
        Some(Command::Whoami) if config::file().is_none() => usage_error(
            "whoami needs --config <NAME>: without one the node id changes on every run \
             (create one with `proxy-rs --config <NAME> whoami --save`)"
                .into(),
        ),
        _ => {}
    }

    if cli.save {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("error")),
            )
            .init();
        let ClientArgs { node_id, name, .. } = cli.client;
        return save(cli.command, client_run, node_id, name).map_err(|e| failed("Save failed", e));
    }

    // In pipe mode stdout is the data stream, and whoami's stdout is meant to be captured
    // (`--allow $(proxy-rs --config x whoami)`), so the banner and logs go to stderr instead. Every
    // other mode prints its own banner line, with its settings appended.
    let quiet_stdout = match (&cli.command, &client_run) {
        (Some(Command::Whoami), _) => Some("whoami"),
        (_, Some(ClientRun::Pipe { .. })) => Some("pipe"),
        _ => None,
    };

    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("error")),
        );
    if let Some(mode) = quiet_stdout {
        subscriber.with_writer(std::io::stderr).init();
        eprintln!("{BANNER} {mode}{}", config::banner_suffix());
        // whoami prints the id on stdout itself; pipe can't (stdout is the data stream).
        if mode == "pipe" {
            eprintln!("{}", config::load_secret_key()?.public());
        }
    } else {
        subscriber.init();
    }

    let ClientArgs { node_id, name, .. } = cli.client;
    match (cli.command, client_run) {
        (Some(Command::Socks5(ProxyArgs { target, allow })), _) => {
            server::run_server(Mode::Socks5(TargetPolicy::parse(&target)?), allow.allow).await
        }
        (Some(Command::Http(ProxyArgs { target, allow })), _) => {
            server::run_server(Mode::Http(TargetPolicy::parse(&target)?), allow.allow).await
        }
        (Some(Command::Tunnel(TunnelArgs { remote_host, remote_port, allow })), _) => {
            server::run_server(Mode::Tunnel { host: remote_host, port: remote_port }, allow.allow).await
        }
        (Some(Command::Rsync(RsyncArgs { volumes, allow })), _) => {
            server::run_server(Mode::Rsync(server::parse_volumes(&volumes)?), allow.allow).await
        }
        (Some(Command::Whoami), _) => {
            println!("{}", config::load_secret_key()?.public());
            Ok(())
        }
        (Some(Command::Configs), _) => list_configs(),
        (None, Some(ClientRun::Listen { addr, retry })) => {
            run_listen(addr, node_id, name, retry).await.map_err(|e| failed("Client failed", e))
        }
        (None, Some(ClientRun::Pipe { args })) => {
            let result = run_pipe(args, node_id, name).await;
            // Exit explicitly instead of returning: tokio's stdin reader sits on a
            // blocking thread that runtime shutdown would otherwise wait on until the
            // parent (rsync, ssh) closes our stdin, which it may only do after we've exited.
            let code = match result {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("proxy-rs pipe failed: {}", errors::display_chain(&e));
                    1
                }
            };
            std::process::exit(code);
        }
        (None, None) => unreachable!("no subcommand always resolves to a client mode"),
    }
}

/// The error for a failed client: `<what>: <cause chain>`. A client stopped by a signal
/// has already said so (`signals::until_signal`) and closed its connection, so it exits
/// quietly with the signal's code instead of printing an `Error:` line.
fn failed(what: &str, e: anyhow::Error) -> anyhow::Error {
    if let Some(signals::Interrupted(signal)) = e.downcast_ref() {
        std::process::exit(signal.exit_code());
    }
    anyhow::anyhow!("{what}: {}", errors::display_chain(&e))
}

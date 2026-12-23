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

use cli::{CLIENT_ARG_IDS, Cli, ClientArgs, Command, ProxyArgs, RsyncArgs, RunArgs, TunnelArgs};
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
        None => Err("nothing to do: pass a server mode (socks5, http, tunnel, rsync), --listen <ADDR> / --pipe to run a client, or `run <NAME>` for a saved run".into()),
    }
}

/// `proxy-rs runs`: one line per saved run, `<name>  <summary>`, in file order.
fn list_runs() -> Result<()> {
    let runs = config::list_runs()?;
    if runs.is_empty() {
        eprintln!("No saved runs yet; add `--save <NAME>` to a server or client command to save one.");
        return Ok(());
    }
    let width = runs.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    for (name, summary) in runs {
        println!("{name:width$}  {summary}");
    }
    Ok(())
}

/// `run <name> [args]`: the saved run's arguments, then `args`, parsed as a fresh command
/// line. Client flags in `args` (`-n`/`--name`, `--retry`) replace the saved ones; anything
/// else in `args` (like rsync's trailing arguments to a saved `--pipe`) is passed on as is.
fn expand_run(name: &str, rest: &[String], first: &ArgMatches) -> (ArgMatches, Cli) {
    let usage_error = |msg: String| -> ! { Cli::command().error(ErrorKind::ArgumentConflict, msg).exit() };
    let bin = std::env::args_os().next().unwrap_or_else(|| "proxy-rs".into());
    if CLIENT_ARG_IDS.iter().any(|id| first.value_source(id) == Some(ValueSource::CommandLine)) {
        usage_error(format!("client flags go after the run's name: proxy-rs run {name} <flags>"));
    }
    // What `rest` says on its own, to find the saved keys it overrides.
    let given = Cli::command()
        .arg_required_else_help(false)
        .try_get_matches_from(std::iter::once(bin.clone()).chain(rest.iter().map(OsString::from)))
        .unwrap_or_else(|e| e.exit());
    let on_cli = |id: &str| given.value_source(id) == Some(ValueSource::CommandLine);
    if given.subcommand().is_some() || on_cli("listen") || on_cli("pipe") || on_cli("save") {
        usage_error(format!(
            "`run {name}` only takes client overrides (-n/--name, --retry) and arguments to pass on; \
             to change the run, give the whole command with --save {name}"
        ));
    }
    let mut skip = Vec::new();
    if on_cli("node_id") || on_cli("name") {
        skip.push("node-id");
    }
    if on_cli("retry") {
        skip.push("retry");
    }
    let saved = config::run_args(name, &skip).unwrap_or_else(|e| usage_error(format!("{e:#}")));
    let argv = std::iter::once(bin).chain(saved.iter().chain(rest).map(OsString::from));
    let matches = Cli::command().try_get_matches_from(argv).unwrap_or_else(|e| {
        let _ = e.print();
        eprintln!("(saved run {name} is: {})", saved.join(" "));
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

/// `--save <name>`: writes the command (validated first, as a real run would be) as the
/// saved run `name` instead of running it. `--allow` ids go to `[clients]` and a client's
/// server to `[servers]`, never into the run. Messages go to stderr.
fn save(run_name: &str, command: Option<Command>, client_run: Option<ClientRun>, node_id: Option<String>, name: Option<String>) -> Result<()> {
    use toml_edit::Value;
    let mode = match &command {
        Some(Command::Socks5(_)) => Some("socks5"),
        Some(Command::Http(_)) => Some("http"),
        Some(Command::Tunnel(_)) => Some("tunnel"),
        Some(Command::Rsync(_)) => Some("rsync"),
        _ => None,
    };
    let mut clients = Vec::new();
    let mut run: Vec<(&str, Value)> = match (command, client_run) {
        (Some(Command::Socks5(ProxyArgs { target, allow })), _) | (Some(Command::Http(ProxyArgs { target, allow })), _) => {
            TargetPolicy::parse(&target)?;
            clients = parse_allow(&allow.allow)?;
            vec![("target", string_array(&target))]
        }
        (Some(Command::Tunnel(TunnelArgs { remote_host, remote_port, allow })), _) => {
            clients = parse_allow(&allow.allow)?;
            vec![("remote-host", remote_host.into()), ("remote-port", i64::from(remote_port).into())]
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
            vec![("volume", string_array(&specs))]
        }
        (None, Some(ClientRun::Listen { addr, retry })) => {
            let (_, id) = client::client_helpers::resolve_node_id(node_id, name)?;
            let mut run = vec![("listen", addr.into()), ("node-id", id.to_string().into())];
            if retry {
                run.push(("retry", true.into()));
            }
            run
        }
        (None, Some(ClientRun::Pipe { args })) => {
            anyhow::ensure!(args.is_empty(), "--save doesn't keep --pipe arguments: they're given on each run (e.g. by rsync)");
            let (_, id) = client::client_helpers::resolve_node_id(node_id, name)?;
            vec![("pipe", true.into()), ("node-id", id.to_string().into())]
        }
        _ => unreachable!("main only saves server modes and client runs"),
    };
    if let Some(mode) = mode {
        run.insert(0, ("mode", mode.into()));
    }

    let (summary, replaced) = config::save_run(run_name, run)?;
    let added = if clients.is_empty() { 0 } else { config::add_clients(&clients)? };
    let verb = if replaced { "Replaced" } else { "Saved" };
    eprintln!("{verb} run {run_name}: {summary}");
    if added > 0 {
        eprintln!("Added {added} client(s) to [clients] (give them labels there)");
    }
    eprintln!("Run it with: proxy-rs run {run_name}");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let usage_error = |msg: String| -> ! { Cli::command().error(ErrorKind::ArgumentConflict, msg).exit() };

    // First, so every banner (and anything else) sees the right instance.
    config::init(cli.config.clone(), cli.save.is_some());
    let (matches, cli) = match &cli.command {
        Some(Command::Run(RunArgs { name, rest })) => {
            if cli.save.is_some() {
                usage_error(format!("--save doesn't apply to `run`; to change run {name}, give the whole command with --save {name}"));
            }
            expand_run(name, rest, &matches)
        }
        _ => (matches, cli),
    };
    let on_cli = |id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);

    // A subcommand is a server mode (or whoami/runs); without one, the client flags say
    // what to do.
    let client_run = match &cli.command {
        Some(_) => {
            if CLIENT_ARG_IDS.iter().any(|id| on_cli(id)) {
                usage_error("--listen, --pipe, -n/--node-id, --name and --retry are client flags; they can't be combined with a server mode, whoami or runs".into());
            }
            None
        }
        None => Some(client_run(&cli.client, on_cli).unwrap_or_else(|msg| usage_error(msg))),
    };

    if let Some(run_name) = &cli.save {
        if matches!(cli.command, Some(Command::Whoami | Command::Runs)) {
            usage_error("--save takes a server or client command to save".into());
        }
        if !config::is_valid_run_name(run_name) {
            usage_error(format!("invalid run name {run_name:?}: use letters, digits, '-' and '_'"));
        }
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("error")),
            )
            .init();
        let ClientArgs { node_id, name, .. } = cli.client;
        return save(run_name, cli.command, client_run, node_id, name).map_err(|e| failed("Save failed", e));
    }

    // In pipe mode stdout is the data stream, and whoami's stdout is meant to be captured
    // (`--allow $(proxy-rs whoami)`), so the banner and logs go to stderr instead. Every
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
        (Some(Command::Runs), _) => list_runs(),
        (Some(Command::Run(_)), _) => unreachable!("`run` is expanded into the saved command first"),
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

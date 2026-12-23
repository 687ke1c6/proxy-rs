# proxy-rs

**A client/server CLI that carries TCP proxying, port tunnels and rsync over [iroh](https://github.com/n0-computer/iroh) streams.**

`proxy-rs` is one binary:

- **A server** (`proxy-rs socks5`, `http`, `tunnel` or `rsync`) runs an iroh endpoint in one mode. The mode decides what every client connection does: speak SOCKS5 or HTTP proxy and dial the requested target, connect to one fixed `host:port`, or run an rsync push into a volume.
- **A client** (`proxy-rs --listen <addr>`) binds a local port and forwards every connection to a server, byte for byte. It doesn't know or care which mode the server runs, so the client command is the same for all of them.

Clients address the server by its iroh **node ID** rather than an IP address. iroh handles NAT traversal, relay fallback and end-to-end encryption, so the server needs no open ports, port forwarding or dynamic DNS.

```text
  your laptop                                                 remote machine
┌──────────────────┐                                   ┌───────────────────┐
│ browser, curl,   │    iroh / QUIC (E2E encrypted)    │  proxy-rs socks5  │ ─► LAN / internet
│ ssh, ...         │ ════════════════════════════════► │         | http    │
│   ─► 127.0.0.1   │   hole-punched, or via relay      │         | tunnel  │ ─► one host:port
│ rsync ─► --pipe  │                                   │         | rsync   │ ─► /media
└──────────────────┘                                   └───────────────────┘
  proxy-rs --listen  ──── dials by node ID ────►  3f9a…c1e2
```

## Features

- **SOCKS5 proxy server.** Point a browser or `curl --socks5-hostname` at the client's port and browse from the server's network.
- **HTTP proxy server.** Supports both `CONNECT` tunnelling and plain HTTP forwarding.
- **Tunnel server.** Every client connection goes to one fixed `host:port` that the server can reach (sshd, a web UI, a database).
- **rsync server.** Use `proxy-rs --pipe` as rsync's `-e` transport in place of ssh, to push into named volumes.
- **The server owns the policy.** The server's mode and flags define everything a client can do; SOCKS5/HTTP targets are limited to an allowlist (`-t localhost:22`, `-t '*.lan:*'`, …).
- **Client allowlist.** Each client has its own stable node ID. The server only admits the ones you list, and you can add or revoke clients without a restart.
- **One identity per instance, saved runs.** An instance keeps its key (so its node ID), servers and allowed clients in `~/.proxy-rs/config.toml`. Add `--save <name>` to any command to keep it, and `proxy-rs run <name>` to rerun it.
- **Saved servers.** Clients remember node IDs under friendly names (`Brave Otter`, `Sleepy Heron`, …) and show a picker when you don't pass one.
- **arm32 builds.** A Dockerfile is included that cross-compiles for armv7.

## Quick start

We'll run a server that tunnels every client connection to sshd on the same host.

### 1. Start a server

On the machine running sshd:

```bash
proxy-rs tunnel --remote-host localhost --remote-port 22
```

```text
proxy-rs v0.2.0 tunnel -> localhost:22 clients=any config=/home/user/.proxy-rs/config.toml
WARNING: no allowlist: anyone with this node id can connect (see --allow, or [clients] in /home/user/.proxy-rs/config.toml)
2ee0c38203f21eada4dcc8d744053f5a0952cb7f4833ed16f387f588e0f39977
```

Note the `WARNING`: with no client allowlist any client that knows the node ID can connect. That's the simplest setup, not a safe one (see [Allowing clients](#allowing-clients)).

The first line sums up the server: version, mode, what it reaches, how many clients are allowed (`clients=any` means no allowlist) and its config. The last line is the server's iroh **node ID**.

### 2. Connect a client

On your machine, open a local port and forward it to the server by its node ID:

```bash
proxy-rs --listen 127.0.0.1:2222 \
  --node-id 2ee0c38203f21eada4dcc8d744053f5a0952cb7f4833ed16f387f588e0f39977
```

```text
proxy-rs v0.2.0 listen 127.0.0.1:2222 config=/home/user/.proxy-rs/config.toml
5d1a0e…41b7
Connected to [2ee0c...977] (direct)
```

Now ssh to the server through the tunnel:

```bash
ssh -p 2222 user@127.0.0.1
```

Putting it together:

```text
           your machine                                  server machine
┌─────────────┐   ┌─────────────┐   .~~~~~~.   ┌─────────────┐   ┌─────────────┐
│ ssh         │──►│ proxy-rs    │──(  iroh  )─►│ proxy-rs    │──►│ sshd        │
│ -p 2222     │   │ --listen    │   '~~~~~~'   │ tunnel      │   │ port 22     │
└─────────────┘   └─────────────┘              └─────────────┘   └─────────────┘
```

## Concepts

### Identity: one per instance

Each instance (a machine, or a container with its own filesystem) is one node, with one node ID that stays the same across runs. Its key lives in `~/.proxy-rs/config.toml`, created on first run, next to its saved servers, allowed clients and saved runs:

```toml
secret-key = "90ab…c432"        # this node's key: its node ID derives from it. Keep it private.

[servers]                        # client side: <node-id> = "<name>"
2ee0c38203f21eada4dcc8d744053f5a0952cb7f4833ed16f387f588e0f39977 = "Home SSH"

[clients]                        # server side: <node-id> = "<label>"
7c41d2…9e0b = "laptop"

[run.ssh]                        # a saved run (see below); keys are the long flag names
mode = "tunnel"
remote-host = "localhost"
remote-port = 22
```

`proxy-rs whoami` prints the node ID and nothing else.

Run **one `proxy-rs` per instance**. Two processes with the same key would claim the same node ID. To run several nodes on one machine (say, a server and a client while testing), give each its own config file with `--config <file>` (or `PROXY_RS_CONFIG`). Another file is another node, with its own key, servers, clients and saved runs:

```bash
proxy-rs --config ~/.proxy-rs/server.toml socks5 -t '*'
```

In containers, mount a volume on `/home/rust/.proxy-rs` to keep the node ID when the container is recreated.

### Saved runs

Add `--save <name>` to a server or client command to save it instead of running it, then run it by name:

```bash
proxy-rs tunnel --remote-host localhost --remote-port 22 --save ssh
```

```text
Saved run ssh: tunnel -> localhost:22
Run it with: proxy-rs run ssh
```

```bash
proxy-rs run ssh
```

Clients work the same way:

```bash
proxy-rs --listen 127.0.0.1:2222 -n 2ee0c…9977 --name "Home SSH" --retry --save home
proxy-rs run home
```

- **`proxy-rs runs`** lists them:
  ```text
  ssh     tunnel -> localhost:22
  home    listen 127.0.0.1:2222 -> "Home SSH" [2ee0c...977] retry
  backup  pipe -> "Home SSH" [2ee0c...977]
  ```
- **Re-saving** under the same name replaces the run. To delete one, remove its `[run.<name>]` table from the config file.
- **Allowed clients and servers aren't part of the run.** A server's `--allow` IDs are added to `[clients]`, and a client's server to `[servers]`, so labels and names are kept in one place.
- **Overriding.** Client flags after the name replace the saved ones for that run: `proxy-rs run home --retry`, or `-n`/`--name` for another server. Anything else after the name is passed on, which is how rsync's arguments reach a saved `--pipe` (see [`--pipe`](#--pipe-forward-stdinstdout)).
- **Names** are letters, digits, `-` and `_`. A mistyped name is an error with a suggestion (`no saved run named "shh" (did you mean "ssh"?)`).

### Saved servers

A client's `[servers]` table maps server node IDs to names, so you can pass `--name "Home SSH"` instead of `-n <node-id>`. Entries are added by `--save` (under `--name`, or a generated `Adjective Animal` name), or by picking `<new>` in the menu. Edit the file to rename or remove servers. With neither `--node-id` nor `--name`, the client shows a menu of saved servers.

### Allowing clients

A server admits the node IDs in its config file's `[clients]` table plus any given with `--allow <client-node-id>`. The value in `[clients]` is a label, shown in the server's `Client connected:` output. The table is re-read on every connection, so adding or removing an entry takes effect without a restart.

If neither lists any client, the server accepts **any** client (unsafe) and prints a WARNING.

```bash
# on the client
proxy-rs whoami
# on the server: for one run...
proxy-rs socks5 -t '*' --allow 7c41d2…9e0b
# ...or saved: the id goes into [clients], the rest into the run
proxy-rs socks5 -t '*' --allow 7c41d2…9e0b --save socks
proxy-rs run socks
```

## Usage

```text
proxy-rs <socks5|http|tunnel|rsync> [OPTIONS]     run a server in that mode
proxy-rs --listen <ADDR> [-n <NODE_ID>]           run a client: forward a local port to a server
proxy-rs --pipe -n <NODE_ID> [ARGS]...            run a client: forward stdin/stdout to a server
proxy-rs run <NAME> [ARGS]...                     run a saved run
proxy-rs runs                                     list the saved runs
proxy-rs whoami                                   print this node's id
```

Add `--save <NAME>` to any server or client command to save it as a run instead of running it.

### Server modes

A server runs exactly one mode. All modes take `--allow <NODE_ID>` (repeatable; env `PROXY_RS_ALLOW`, comma-separated).

---

#### `socks5`: SOCKS5 proxy

```bash
proxy-rs socks5 -t '*'                                 # clients can reach any target
proxy-rs socks5 -t '*.lan:*' -t '10.0.0.5:8000-8100'   # only part of the LAN
```

Then, with a client listening on `127.0.0.1:1080`: `curl --socks5-hostname 127.0.0.1:1080 http://example.com/`.

`-t, --target <PATTERN>` (required, repeatable; env `PROXY_RS_TARGET`, comma-separated) lists the targets clients may reach, as `host:port`. The host may be `*` or `*.domain`, the port `*` or `lo-hi`; bare `*` allows everything. Patterns are matched against the hostname the application sends, before DNS, so `localhost` doesn't admit `127.0.0.1`. A refused target gets SOCKS5 reply `0x02`.

---

#### `http`: HTTP proxy

```bash
proxy-rs http -t '*'
# on the client side: export https_proxy=http://127.0.0.1:8080 http_proxy=http://127.0.0.1:8080
```

Takes the same `-t` patterns as `socks5`. A refused target gets `403 Forbidden`, an unreachable one `502 Bad Gateway`.

---

#### `tunnel`: one fixed target

```bash
proxy-rs tunnel --remote-host 192.168.1.50 --remote-port 8123   # Home Assistant on the server's LAN
proxy-rs tunnel --remote-host localhost --remote-port 22        # sshd on the server itself
```

Every client connection is connected to `--remote-host:--remote-port` (env `PROXY_RS_REMOTE_HOST`, `PROXY_RS_REMOTE_PORT`), resolved and dialled from the server. There is nothing for a client to choose, so no `-t`.

---

#### `rsync`: push into volumes

```bash
proxy-rs rsync -v media:/srv/media -v home:$HOME/in
```

`-v, --volume name:path` (required, repeatable) declares a directory clients may push into. The path must exist, and `rsync` must be installed. Clients push with `rsync -e` (see [`--pipe`](#--pipe-forward-stdinstdout)).

---

### Client

#### `--listen`: forward a local port

```bash
proxy-rs --listen 127.0.0.1:1080 --name "Brave Otter"
```

Every connection to the address is forwarded to the server. What you point at it depends on the server's mode: a SOCKS5 client, an HTTP proxy client, or (for `tunnel`) whatever speaks the target's protocol.

| Flag | Env var | Description |
|---|---|---|
| `-l, --listen <ADDR>` | `PROXY_RS_LISTEN` | Local address to listen on. |
| `-n, --node-id <NODE_ID>` | `PROXY_RS_NODE_ID` | The server to connect to. |
| `--name <NAME>` | `PROXY_RS_NAME` | A saved server's name (or, with `--save`, the name to save `--node-id` under). |
| `--retry` | `PROXY_RS_RETRY` | Keep running if the server is unreachable or lost. |

Like `ncat` or `telnet`, a client exits with an error if the server isn't online, or when it goes away. With `--retry` it stays up instead: it listens right away, waits for the server, and reconnects whenever it's lost. Use it for clients that should keep running, e.g. as a service.

#### `--pipe`: forward stdin/stdout

`--pipe` connects stdin/stdout to the server instead of listening, so another program can use `proxy-rs` as its transport. `-n` or `--name` is required (stdin is the data stream, so there's no menu).

rsync, against an `rsync` server:

```bash
rsync -av -e "proxy-rs --pipe -n <node-id>" ./photos/ "x:media/photos/"
```

Or save the pipe once, and use `run <name>` as the transport (rsync's own arguments are passed on after the saved run):

```bash
proxy-rs --pipe -n <node-id> --save backup
rsync -av -e "proxy-rs run backup" ./photos/ "x:media/photos/"
```

- The host before the `:` (`x`) is a placeholder and is ignored, but required.
- The path after the `:` must start with one of the server's volume names (an unknown name is refused with the list of valid ones).
- Only push is supported. `rsync` must be installed on **both** ends.

ssh, against a `tunnel` server pointing at sshd, with no local port:

```bash
ssh -o ProxyCommand="proxy-rs --pipe -n <node-id>" user@anything
# or, saved: proxy-rs --pipe -n <node-id> --save homessh
ssh -o ProxyCommand="proxy-rs run homessh" user@anything
```

### Global options

| Flag | Env var | Description |
|---|---|---|
| `-c, --config <FILE>` | `PROXY_RS_CONFIG` | Config file (default `~/.proxy-rs/config.toml`), created if missing. Another file is another node. |
| `--save <NAME>` | | Save the command as a run instead of running it: its flags into `[run.<NAME>]`, `--allow` IDs into `[clients]`, the server into `[servers]`. |

A flag on the command line always wins over its environment variable.

The default log level is `error`. For more detail, use `RUST_LOG`:

```bash
RUST_LOG=info proxy-rs socks5 -t '*'
RUST_LOG=proxy_rs=debug,iroh=info proxy-rs -l 127.0.0.1:1080 -n <id>
```

## ⚠️ Security model

Read this before exposing a server.

- **Clients are authenticated by their node ID.** iroh proves every client holds the secret key for the node ID it presents, and the server only admits node IDs on its allowlist (`--allow` / `[clients]`). The server's node ID alone is not enough to connect, **unless the allowlist is empty**, in which case every client is admitted.
- **Every allowed client can use everything the server's mode offers:**
  - `socks5` / `http`: open TCP connections to any target the `-t` patterns allow. With `-t '*'` that is **any host and port the server can reach**, including `127.0.0.1` on the server and its whole LAN;
  - `tunnel`: connect to the one configured target;
  - `rsync`: write into the volumes.
- Keep `-t` patterns as narrow as you can, or use `tunnel` when clients need a single target.
- The config file holds the node's secret key. Anyone who copies it can connect as that client (or impersonate that server). It is created with mode `0600`; don't share it. To revoke a client, remove it from `[clients]` (or drop its `--allow` and restart).
- Avoid running without an allowlist: the server's node ID becomes the only credential. Treat it like a password. Removing the last id from `[clients]` (with no `--allow`) opens the server to everyone.
- Volume writes are confined to the volume root. `..` segments are rejected, and symlink escapes are caught by canonicalising the path before it is checked.
- rsync flags are passed through to `rsync --server` as they are, **including `--delete`**. A client can delete files inside a volume.
- Transport encryption and server authenticity come from iroh. Your client only talks to the holder of that node's secret key.

## Cross-compiling for arm32

`Dockerfile_arm32` cross-compiles for `armv7-unknown-linux-gnueabihf` on your host, with no emulation, and outputs just the binary:

```bash
docker build -f Dockerfile_arm32 --output type=local,dest=target/armv7 . 
```

## Development

```bash
cargo build
cargo clippy
cargo test                  # unit tests
cargo test -- --ignored     # end-to-end SOCKS5 test (needs the devcontainer)
```

The e2e test ([`tests/e2e/socks5_proxy.sh`](tests/e2e/socks5_proxy.sh)) starts a real `socks5` server and a client (`--listen`) in a throwaway `HOME`, each with its own `--config` file: the server is saved with `--save` and started with `run`. It also starts a local `ncat` HTTP listener on port 4001 as the target. The server only allows `-t localhost:4001` and the test client's node ID (`--allow`). The test curls that listener through the proxy, then checks that a target outside the allowlist (`localhost:4002`) is refused with SOCKS5 reply `0x02`, and that a client with another identity is refused at startup. It needs `ncat` installed (the devcontainer has it).

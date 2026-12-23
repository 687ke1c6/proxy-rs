use anyhow::{Context, Result};
use iroh::{EndpointId, endpoint::{AfterHandshakeOutcome, Connection, EndpointHooks}};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr;
use tracing::{error, warn};

use crate::errors::display_chain;
use crate::config;
use crate::identity::short_id;
use crate::protocols::ping::alpn::PING_ALPN;
use crate::stream_helpers::{PathKindWatch, close_reason_suffix};

/// Which client node IDs may connect to the server: `--allow` IDs (fixed at startup)
/// plus the config file's `[clients]` table (if it runs with a config), which is re-read on
/// every connection so clients can be added or revoked without a restart. If both are
/// empty, every client is allowed.
#[derive(Debug)]
pub struct ClientAllowlist {
    fixed: HashSet<EndpointId>,
    file: Option<PathBuf>,
}

/// Whether a client may connect, and its label from `[clients]` if it has one.
#[derive(Debug, PartialEq)]
pub enum Access {
    Allowed { label: Option<String> },
    Denied,
}

impl ClientAllowlist {
    pub fn new(allow: &[String], file: Option<PathBuf>) -> Result<Self> {
        let fixed = allow
            .iter()
            .map(|id| EndpointId::from_str(id.trim()).with_context(|| format!("invalid --allow node id {id:?}")))
            .collect::<Result<_>>()?;
        Ok(ClientAllowlist { fixed, file })
    }

    /// Reads the config file's `[clients]`: id -> optional label. No file (or a missing one)
    /// counts as empty.
    pub fn read_file(&self) -> Result<HashMap<EndpointId, Option<String>>> {
        let Some(file) = &self.file else { return Ok(HashMap::new()) };
        Ok(config::read_ids(file, config::CLIENTS)?.into_iter().collect())
    }

    /// Number of distinct clients currently allowed: `--allow` IDs plus the file's.
    pub fn count(&self) -> Result<usize> {
        let mut ids: HashSet<EndpointId> = self.read_file()?.into_keys().collect();
        ids.extend(&self.fixed);
        Ok(ids.len())
    }

    pub fn file(&self) -> Option<&PathBuf> {
        self.file.as_ref()
    }

    /// Re-reads the file, so edits take effect on the next connection. With no `--allow` IDs
    /// and no IDs in the file, everyone gets in. Fails closed: if the file can't be read or
    /// parsed, only `--allow` IDs get in (without labels).
    pub fn check(&self, id: EndpointId) -> Access {
        let file_label = match self.read_file() {
            Ok(ids) if ids.is_empty() && self.fixed.is_empty() => return Access::Allowed { label: None },
            Ok(mut ids) => ids.remove(&id),
            Err(e) => {
                error!("{}; denying clients not given via --allow", display_chain(&e));
                None
            }
        };
        match file_label {
            Some(label) => Access::Allowed { label },
            None if self.fixed.contains(&id) => Access::Allowed { label: None },
            None => {
                warn!("Rejected connection from unauthorized client {}", short_id(id));
                Access::Denied
            }
        }
    }
}

/// Server endpoint hook that admits only allowlisted clients (every ALPN, before the router
/// hands the connection to a protocol handler) and prints each client session as it starts.
#[derive(Debug)]
pub struct ClientGate {
    pub allowlist: ClientAllowlist,
}

impl EndpointHooks for ClientGate {
    async fn after_handshake<'a>(&'a self, conn: &'a Connection) -> AfterHandshakeOutcome {
        if !conn.side().is_server() {
            return AfterHandshakeOutcome::Accept;
        }
        let id = conn.remote_id();
        let label = match self.allowlist.check(id) {
            Access::Allowed { label } => label,
            // Same close reason as iroh's `AccessLimit`; the client's `ping_server` looks for it.
            Access::Denied => {
                return AfterHandshakeOutcome::Reject { error_code: 0u32.into(), reason: b"not allowed".to_vec() };
            }
        };
        // Every client keeps its ping connection open for as long as it runs (reconnecting if
        // it drops), so it marks a client session; other ALPNs (e.g. one connection per
        // proxied socket) would be too noisy to print. Printed rather than logged so it's
        // visible at the default (error-only) log level.
        if conn.alpn() == PING_ALPN {
            let client = match label {
                Some(label) => format!("{label} [{}]", short_id(id)),
                None => short_id(id),
            };
            let paths = PathKindWatch::new(conn);
            println!("Client connected: {client}{}", paths.suffix());
            // Weak handle, not a clone: iroh's hook docs warn that a strong `Connection`
            // kept here would keep the connection alive and disable close-on-drop.
            let closed = conn.weak_handle().closed();
            tokio::spawn(async move {
                let reason = tokio::select! {
                    closed = closed => closed.map(|closed| close_reason_suffix(&closed.reason)).unwrap_or_default(),
                    () = paths.run(|kind| println!("Client {client} now {kind}")) => unreachable!(),
                };
                println!("Client disconnected: {client}{reason}");
            });
        }
        AfterHandshakeOutcome::Accept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    #[test]
    fn no_ids_anywhere_allows_everyone() {
        let list = ClientAllowlist::new(&[], Some(PathBuf::from("/nonexistent/config.toml"))).unwrap();
        assert_eq!(list.check(id()), Access::Allowed { label: None });
    }

    #[test]
    fn missing_file_is_empty_and_fixed_ids_still_allowed() {
        let a = id();
        let list = ClientAllowlist::new(&[a.to_string()], None).unwrap();
        assert!(list.read_file().unwrap().is_empty());
        assert_eq!(list.check(a), Access::Allowed { label: None });
        assert_eq!(list.check(id()), Access::Denied);
    }

    #[test]
    fn file_is_reread_and_bad_file_fails_closed() {
        let dir = std::env::temp_dir().join(format!("proxy-rs-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let (a, b) = (id(), id());
        let list = ClientAllowlist::new(&[], Some(path.clone())).unwrap();

        std::fs::write(&path, format!("[clients]\n{a} = \"\"\n")).unwrap();
        assert_eq!(list.check(a), Access::Allowed { label: None });
        assert_eq!(list.check(b), Access::Denied);

        std::fs::write(&path, format!("[clients]\n{b} = \"phone\"\n")).unwrap();
        assert_eq!(list.check(a), Access::Denied, "revoked by editing the file");
        assert_eq!(list.check(b), Access::Allowed { label: Some("phone".to_string()) }, "added and labelled by editing the file");

        std::fs::write(&path, format!("[clients]\n{b} = \"\"\ngarbage\n")).unwrap();
        assert_eq!(list.check(b), Access::Denied, "unparseable file denies everyone");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}

//! Realizes known gateway-store paths through the Nix daemon's configured substituters.

use std::io;

use crate::store::daemon::{GatewayStoreConnection, GatewayStoreEndpoint};

pub trait StoreSubstitutionBackend: Send {
    fn ensure_path(&mut self, path: &[u8]) -> io::Result<()>;
    /// Returns registered selected outputs; absent cache entries are normal misses.
    fn realize_outputs(&mut self, paths: &[Vec<u8>]) -> io::Result<std::collections::BTreeSet<Vec<u8>>>;
}

pub struct GatewayStoreSubstitution {
    endpoint: GatewayStoreEndpoint,
}

impl GatewayStoreSubstitution {
    pub fn new(endpoint: GatewayStoreEndpoint) -> Self {
        Self { endpoint }
    }
}

impl StoreSubstitutionBackend for GatewayStoreSubstitution {
    fn ensure_path(&mut self, path: &[u8]) -> io::Result<()> {
        GatewayStoreConnection::connect(&self.endpoint)?.ensure_path(path)
    }

    fn realize_outputs(&mut self, paths: &[Vec<u8>]) -> io::Result<std::collections::BTreeSet<Vec<u8>>> {
        if paths.is_empty() {
            return Ok(Default::default());
        }
        let mut connection = GatewayStoreConnection::connect(&self.endpoint)?;
        let missing = connection.query_missing(paths)?;
        let requested = paths.iter().collect::<std::collections::BTreeSet<_>>();
        // Opaque output paths must never cause a producer derivation build.
        if !missing.will_build.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid output substitution plan"));
        }
        // QueryMissing also reports transitive cache references. Only selected outputs
        // are build targets; Nix realizes their references as part of substitution.
        let substitutable = missing.will_substitute.into_iter()
            .filter(|path| requested.contains(path)).collect::<Vec<_>>();
        if !substitutable.is_empty() {
            GatewayStoreConnection::build_paths_with_results(&self.endpoint, &substitutable)?;
        }
        Ok(connection.query_valid_paths(paths, false)?.into_iter().collect())
    }
}

pub struct UnavailableStoreSubstitution;

impl StoreSubstitutionBackend for UnavailableStoreSubstitution {
    fn realize_outputs(&mut self, _paths: &[Vec<u8>]) -> io::Result<std::collections::BTreeSet<Vec<u8>>> {
        Err(io::Error::new(io::ErrorKind::NotConnected, "gateway store is unavailable"))
    }

    fn ensure_path(&mut self, _path: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "gateway store is unavailable",
        ))
    }
}

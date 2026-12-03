//! Realizes known gateway-store paths through the Nix daemon's configured substituters.

use std::io;

use crate::store::daemon::{GatewayStoreConnection, GatewayStoreEndpoint};

pub struct RealizedOutputs {
    pub valid: std::collections::BTreeSet<Vec<u8>>,
    pub failure: Option<io::Error>,
}

pub trait StoreSubstitutionBackend: Send {
    fn ensure_path(&mut self, path: &[u8]) -> io::Result<()>;
    /// Returns registered selected outputs; absent cache entries are normal misses.
    fn realize_outputs(&mut self, paths: &[Vec<u8>]) -> io::Result<RealizedOutputs>;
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
        let realized = self.realize_outputs(&[path.to_vec()])?;
        if realized.valid.contains(path) {
            Ok(())
        } else if let Some(error) = realized.failure {
            Err(error)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "output is not available from substituters",
            ))
        }
    }

    fn realize_outputs(&mut self, paths: &[Vec<u8>]) -> io::Result<RealizedOutputs> {
        if paths.is_empty() {
            return Ok(RealizedOutputs {
                valid: Default::default(),
                failure: None,
            });
        }
        let mut connection = GatewayStoreConnection::connect(&self.endpoint)?;
        let missing = connection.query_missing(paths)?;
        let requested = paths.iter().collect::<std::collections::BTreeSet<_>>();
        // Opaque output paths must never cause a producer derivation build.
        if !missing.will_build.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid output substitution plan",
            ));
        }
        // QueryMissing also reports transitive cache references. Only selected outputs
        // are build targets; Nix realizes their references as part of substitution.
        let mut substitutable = missing
            .will_substitute
            .into_iter()
            .filter(|path| requested.contains(path))
            .collect::<Vec<_>>();
        substitutable.sort();
        substitutable.dedup();
        let failure = if substitutable.is_empty() {
            None
        } else {
            GatewayStoreConnection::build_paths_with_results(&self.endpoint, &substitutable).err()
        };
        // BuildPathsWithResults owns a separate connection and consumes all result
        // entries, even on failure. Preserve other successfully installed outputs.
        Ok(RealizedOutputs {
            valid: connection
                .query_valid_paths(paths, false)?
                .into_iter()
                .collect(),
            failure,
        })
    }
}

pub struct UnavailableStoreSubstitution;

impl StoreSubstitutionBackend for UnavailableStoreSubstitution {
    fn realize_outputs(&mut self, _paths: &[Vec<u8>]) -> io::Result<RealizedOutputs> {
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "gateway store is unavailable",
        ))
    }

    fn ensure_path(&mut self, _path: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "gateway store is unavailable",
        ))
    }
}

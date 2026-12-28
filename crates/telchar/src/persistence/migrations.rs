use super::*;

const MIGRATION_LEDGER_SQL: &str = "\
CREATE TABLE IF NOT EXISTS telchar_schema_migrations (\
    version bigint PRIMARY KEY,\
    name text NOT NULL UNIQUE,\
    checksum bytea NOT NULL CHECK (octet_length(checksum) = 32),\
    applied_at timestamptz NOT NULL DEFAULT now()\
)";

struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "minimum_lifecycle",
        sql: include_str!("../../migrations/0001_minimum_lifecycle.sql"),
    },
    Migration {
        version: 2,
        name: "output_retention",
        sql: include_str!("../../migrations/0002_output_retention.sql"),
    },
    Migration {
        version: 3,
        name: "execution_state",
        sql: include_str!("../../migrations/0003_execution_state.sql"),
    },
    Migration {
        version: 4,
        name: "reconciliation_state",
        sql: include_str!("../../migrations/0004_reconciliation_state.sql"),
    },
    Migration {
        version: 5,
        name: "local_backend_registry",
        sql: include_str!("../../migrations/0005_local_backend_registry.sql"),
    },
    Migration {
        version: 6,
        name: "local_backend_results",
        sql: include_str!("../../migrations/0006_local_backend_results.sql"),
    },
    Migration {
        version: 7,
        name: "protocol_session_credentials",
        sql: include_str!("../../migrations/0007_protocol_session_credentials.sql"),
    },
    Migration {
        version: 8,
        name: "retained_store_paths",
        sql: include_str!("../../migrations/0008_retained_store_paths.sql"),
    },
    Migration {
        version: 9,
        name: "shared_builds",
        sql: include_str!("../../migrations/0009_shared_builds.sql"),
    },
    Migration {
        version: 10,
        name: "shared_build_scheduling",
        sql: include_str!("../../migrations/0010_shared_build_scheduling.sql"),
    },
    Migration {
        version: 11,
        name: "shared_build_scheduler",
        sql: include_str!("../../migrations/0011_shared_build_scheduler.sql"),
    },
    Migration {
        version: 12,
        name: "shared_build_attempts",
        sql: include_str!("../../migrations/0012_shared_build_attempts.sql"),
    },
    Migration {
        version: 13,
        name: "shared_build_authority",
        sql: include_str!("../../migrations/0013_shared_build_authority.sql"),
    },
    Migration {
        version: 14,
        name: "nomad_callback_nonces",
        sql: include_str!("../../migrations/0014_nomad_callback_nonces.sql"),
    },
    Migration {
        version: 15,
        name: "shared_build_specification",
        sql: include_str!("../../migrations/0015_shared_build_specification.sql"),
    },
    Migration {
        version: 16,
        name: "singleton_ownership",
        sql: include_str!("../../migrations/0016_singleton_ownership.sql"),
    },
    Migration {
        version: 17,
        name: "reconciled_store_leases",
        sql: include_str!("../../migrations/0017_reconciled_store_leases.sql"),
    },
    Migration {
        version: 18,
        name: "shared_build_attempt_trace_context",
        sql: include_str!("../../migrations/0018_shared_build_attempt_trace_context.sql"),
    },
    Migration {
        version: 19,
        name: "microvm_launches",
        sql: include_str!("../../migrations/0019_microvm_launches.sql"),
    },
    Migration {
        version: 20,
        name: "microvm_backend_identity",
        sql: include_str!("../../migrations/0020_microvm_backend_identity.sql"),
    },
    Migration {
        version: 21,
        name: "microvm_termination",
        sql: include_str!("../../migrations/0021_microvm_termination.sql"),
    },
    Migration {
        version: 22,
        name: "microvm_resolutions",
        sql: include_str!("../../migrations/0022_microvm_resolutions.sql"),
    },
    Migration {
        version: 23,
        name: "microvm_identity_resolution",
        sql: include_str!("../../migrations/0023_microvm_identity_resolution.sql"),
    },
    Migration {
        version: 24,
        name: "microvm_termination_resolution",
        sql: include_str!("../../migrations/0024_microvm_termination_resolution.sql"),
    },
    Migration {
        version: 25,
        name: "microvm_quotas",
        sql: include_str!("../../migrations/0025_microvm_quotas.sql"),
    },
    Migration {
        version: 26,
        name: "microvm_workers",
        sql: include_str!("../../migrations/0026_microvm_workers.sql"),
    },
    Migration {
        version: 27,
        name: "microvm_worker_ownership",
        sql: include_str!("../../migrations/0027_microvm_worker_ownership.sql"),
    },
    Migration {
        version: 28,
        name: "microvm_assignments",
        sql: include_str!("../../migrations/0028_microvm_assignments.sql"),
    },
    Migration {
        version: 29,
        name: "microvm_idle_deadline",
        sql: include_str!("../../migrations/0029_microvm_idle_deadline.sql"),
    },
    Migration {
        version: 30,
        name: "post_build_hooks_outbox",
        sql: include_str!("../../migrations/0030_post_build_hooks_outbox.sql"),
    },
    Migration {
        version: 31,
        name: "store_lease_admission_indexes",
        sql: include_str!("../../migrations/0031_store_lease_admission_indexes.sql"),
    },
    Migration {
        version: 32,
        name: "nomad_execution_obligations",
        sql: include_str!("../../migrations/0032_nomad_execution_obligations.sql"),
    },
    Migration {
        version: 33,
        name: "closed_session_history_index",
        sql: include_str!("../../migrations/0033_closed_session_history_index.sql"),
    },
    Migration {
        version: 34,
        name: "session_lease_owner_index",
        sql: include_str!("../../migrations/0034_session_lease_owner_index.sql"),
    },
    Migration {
        version: 35,
        name: "attempt_log_archives",
        sql: include_str!("../../migrations/0035_attempt_log_archives.sql"),
    },
    Migration {
        version: 36,
        name: "log_archive_spool",
        sql: include_str!("../../migrations/0036_log_archive_spool.sql"),
    },
    Migration {
        version: 37,
        name: "log_archive_expiry",
        sql: include_str!("../../migrations/0037_log_archive_expiry.sql"),
    },
    Migration {
        version: 38,
        name: "output_producers",
        sql: include_str!("../../migrations/0038_output_producers.sql"),
    },
    Migration {
        version: 39,
        name: "ownership_renewal_lock",
        sql: include_str!("../../migrations/0039_ownership_renewal_lock.sql"),
    },
    Migration {
        version: 40,
        name: "provisional_prerequisites",
        sql: include_str!("../../migrations/0040_provisional_prerequisites.sql"),
    },
    Migration {
        version: 41,
        name: "speculative_deadlines",
        sql: include_str!("../../migrations/0041_speculative_deadlines.sql"),
    },
    Migration {
        version: 42,
        name: "speculative_placement_waits",
        sql: include_str!("../../migrations/0042_speculative_placement_waits.sql"),
    },
    Migration {
        version: 43,
        name: "attempt_output_substitution",
        sql: include_str!("../../migrations/0043_attempt_output_substitution.sql"),
    },
    Migration {
        version: 44,
        name: "original_derivation",
        sql: include_str!("../../migrations/0044_original_derivation.sql"),
    },
    Migration {
        version: 45,
        name: "released_request_lease_index",
        sql: include_str!("../../migrations/0045_released_request_lease_index.sql"),
    },
    Migration {
        version: 46,
        name: "active_request_input_lease_index",
        sql: include_str!("../../migrations/0046_active_request_input_lease_index.sql"),
    },
    Migration {
        version: 47,
        name: "shared_build_request_size",
        sql: include_str!("../../migrations/0047_shared_build_request_size.sql"),
    },
];

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MigrationFailure {
    Configuration,
    Connection,
    Lock,
    Ledger,
    Checksum,
    FutureVersion,
    MigrationSql,
    Commit,
}

impl MigrationFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Configuration => "configuration",
            Self::Connection => "connection",
            Self::Lock => "lock",
            Self::Ledger => "ledger",
            Self::Checksum => "checksum",
            Self::FutureVersion => "future-version",
            Self::MigrationSql => "migration-sql",
            Self::Commit => "commit",
        }
    }
}

#[derive(Debug)]
pub struct MigrationError(MigrationFailure);

impl MigrationError {
    pub fn failure(&self) -> MigrationFailure {
        self.0
    }
}

impl fmt::Display for MigrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("database migration failed")
    }
}

impl std::error::Error for MigrationError {}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct MigrationOutcome {
    pub previously_applied: usize,
    pub applied_this_run: usize,
    pub resulting_version: i64,
}

pub fn latest_migration_version() -> i64 {
    MIGRATIONS.last().map_or(0, |migration| migration.version)
}

pub fn migrate(
    database: &(impl DatabaseSource + ?Sized),
) -> Result<MigrationOutcome, MigrationError> {
    migrate_list(database, MIGRATIONS)
}

fn migrate_list(
    database: &(impl DatabaseSource + ?Sized),
    migrations: &[Migration],
) -> Result<MigrationOutcome, MigrationError> {
    if !database.is_configured() {
        return Err(MigrationError(MigrationFailure::Configuration));
    }
    validate_migrations(migrations).map_err(MigrationError)?;
    let database = database
        .database()
        .map_err(|_| MigrationError(MigrationFailure::Connection))?;
    let mut client = database
        .connection_until(std::time::Instant::now() + std::time::Duration::from_secs(120))
        .map_err(|_| MigrationError(MigrationFailure::Connection))?;
    run_migrations(&mut client, migrations).map_err(MigrationError)
}

fn validate_migrations(migrations: &[Migration]) -> Result<(), MigrationFailure> {
    let mut prior = 0;
    let mut names = std::collections::HashSet::new();
    for migration in migrations {
        if migration.version <= prior || migration.name.is_empty() || !names.insert(migration.name)
        {
            return Err(MigrationFailure::Configuration);
        }
        prior = migration.version;
    }
    Ok(())
}

fn run_migrations(
    client: &mut Client,
    migrations: &[Migration],
) -> Result<MigrationOutcome, MigrationFailure> {
    let mut transaction = client
        .transaction()
        .map_err(|_| MigrationFailure::Connection)?;
    transaction
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK_KEY])
        .map_err(|_| MigrationFailure::Lock)?;
    transaction
        .batch_execute(MIGRATION_LEDGER_SQL)
        .map_err(|_| MigrationFailure::Ledger)?;
    let rows = transaction
        .query(
            "SELECT version, name, checksum FROM telchar_schema_migrations ORDER BY version",
            &[],
        )
        .map_err(|_| MigrationFailure::Ledger)?;

    for (index, row) in rows.iter().enumerate() {
        let migration = migrations
            .get(index)
            .ok_or(MigrationFailure::FutureVersion)?;
        let version: i64 = row.get(0);
        let name: String = row.get(1);
        let applied_checksum: Vec<u8> = row.get(2);
        if version != migration.version || name != migration.name {
            return Err(MigrationFailure::Ledger);
        }
        if applied_checksum != checksum(migration.sql) {
            return Err(MigrationFailure::Checksum);
        }
    }

    let previously_applied = rows.len();
    for migration in &migrations[previously_applied..] {
        transaction
            .batch_execute(migration.sql)
            .map_err(|_| MigrationFailure::MigrationSql)?;
        transaction
            .execute(
                "INSERT INTO telchar_schema_migrations (version, name, checksum) VALUES ($1, $2, $3)",
                &[&migration.version, &migration.name, &checksum(migration.sql)],
            )
            .map_err(|_| MigrationFailure::Ledger)?;
    }
    transaction.commit().map_err(|_| MigrationFailure::Commit)?;
    Ok(MigrationOutcome {
        previously_applied,
        applied_this_run: migrations.len() - previously_applied,
        resulting_version: migrations.last().map_or(0, |migration| migration.version),
    })
}

fn checksum(sql: &str) -> Vec<u8> {
    Sha256::digest(sql.as_bytes()).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use telchar_test_support::postgres::PostgresFixture;

    #[test]
    fn migration_can_execute_beyond_ordinary_database_budget() {
        let fixture = PostgresFixture::start();
        let migrations = [Migration {
            version: 1,
            name: "bounded-work",
            sql: "SELECT pg_sleep(11); CREATE TABLE migration_budget_proof (value integer)",
        }];
        migrate_list(fixture.url(), &migrations)
            .expect("migration completes beyond ordinary query budget");
        let mut client = connect(fixture.url()).unwrap();
        assert!(
            client
                .query_one("SELECT to_regclass('migration_budget_proof')::text", &[])
                .unwrap()
                .get::<_, Option<String>>(0)
                .is_some()
        );
    }

    #[test]
    fn active_request_input_index_upgrades_existing_history_and_survives_restart() {
        let mut fixture = PostgresFixture::start();
        migrate_list(fixture.url(), &MIGRATIONS[..45]).unwrap();
        fixture.connect().batch_execute(
            "INSERT INTO protocol_sessions (session_id, requester_reference, state, closed_at)
             VALUES ('index-session', repeat('a', 64), 'closed', now());
             INSERT INTO build_requests (request_id, derivation_path, system)
             VALUES ('index-request', '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-index.drv', 'x86_64-linux');
             INSERT INTO request_attachments (session_id, request_id, state, detached_at)
             VALUES ('index-session', 'index-request', 'detached', now());
             INSERT INTO store_leases (lease_id, owner_kind, owner_id, store_path, purpose, state, nar_size)
             VALUES ('index-input', 'request', 'index-request', '/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-input', 'input', 'active', 1),
                    ('index-derivation', 'request', 'index-request', '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-index.drv', 'derivation', 'active', 1);
             INSERT INTO store_leases (lease_id, owner_kind, owner_id, store_path, purpose, state, expires_at)
             VALUES ('index-output', 'request', 'index-request', '/nix/store/cccccccccccccccccccccccccccccccc-output', 'output', 'active', now() + interval '1 hour');"
        ).unwrap();
        let outcome = migrate(fixture.url()).unwrap();
        assert_eq!(outcome.previously_applied, 45);
        assert_eq!(outcome.applied_this_run, 2);
        fixture.restart();
        assert_eq!(migrate(fixture.url()).unwrap().applied_this_run, 0);
        let mut client = fixture.connect();
        assert!(client.query_one(
            "SELECT indisvalid FROM pg_index WHERE indexrelid = 'store_leases_active_request_inputs_idx'::regclass", &[]
        ).unwrap().get::<_, bool>(0));
        let released = release_abandoned_request_leases(fixture.url(), 1).unwrap();
        assert_eq!(released.len(), 2, "the complete input set stays atomic");
        assert!(
            released
                .iter()
                .all(|lease| lease.state == StoreLeaseState::Released)
        );
        assert_eq!(
            read_store_lease(fixture.url(), "index-output")
                .unwrap()
                .unwrap()
                .state,
            StoreLeaseState::Active
        );
        assert!(
            release_abandoned_request_leases(fixture.url(), 1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn migration_metadata_is_valid() {
        assert!(validate_migrations(MIGRATIONS).is_ok());
    }

    #[test]
    fn failed_pending_migration_rolls_back_schema_and_ledger() {
        let fixture = PostgresFixture::start();
        let migrations = [
            Migration {
                version: 1,
                name: "first",
                sql: "CREATE TABLE migration_rollback_proof (value integer)",
            },
            Migration {
                version: 2,
                name: "fails",
                sql: "CREATE TABLE migration_rollback_proof (value integer)",
            },
        ];

        let error = migrate_list(fixture.url(), &migrations).expect_err("later migration fails");

        assert_eq!(error.failure(), MigrationFailure::MigrationSql);
        let mut client = connect(fixture.url()).expect("test database reconnects");
        assert!(
            client
                .query_one("SELECT to_regclass('migration_rollback_proof')::text", &[])
                .expect("table lookup succeeds")
                .get::<_, Option<String>>(0)
                .is_none()
        );
        assert!(
            client
                .query_one("SELECT to_regclass('telchar_schema_migrations')::text", &[])
                .expect("ledger lookup succeeds")
                .get::<_, Option<String>>(0)
                .is_none()
        );
    }

    #[test]
    fn invalid_migration_metadata_fails_closed() {
        for migrations in [
            vec![
                Migration {
                    version: 1,
                    name: "one",
                    sql: "SELECT 1",
                },
                Migration {
                    version: 1,
                    name: "two",
                    sql: "SELECT 2",
                },
            ],
            vec![Migration {
                version: 1,
                name: "",
                sql: "SELECT 1",
            }],
            vec![
                Migration {
                    version: 2,
                    name: "two",
                    sql: "SELECT 2",
                },
                Migration {
                    version: 1,
                    name: "one",
                    sql: "SELECT 1",
                },
            ],
            vec![
                Migration {
                    version: 1,
                    name: "same",
                    sql: "SELECT 1",
                },
                Migration {
                    version: 2,
                    name: "same",
                    sql: "SELECT 2",
                },
            ],
        ] {
            assert_eq!(
                validate_migrations(&migrations),
                Err(MigrationFailure::Configuration)
            );
        }
    }
}

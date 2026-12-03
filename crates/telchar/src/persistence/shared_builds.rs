use super::*;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SharedBuildFailure {
    Configuration,
    Connection,
    Conflict,
    InvalidState,
    Quota,
    Query,
    Commit,
}

impl SharedBuildFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Configuration => "configuration",
            Self::Connection => "connection",
            Self::Conflict => "conflict",
            Self::InvalidState => "invalid_state",
            Self::Quota => "quota",
            Self::Query => "query",
            Self::Commit => "commit",
        }
    }
}

#[derive(Debug)]
pub struct SharedBuildError(SharedBuildFailure);

impl SharedBuildError {
    pub fn failure(&self) -> SharedBuildFailure {
        self.0
    }
}

impl fmt::Display for SharedBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("shared build state operation failed")
    }
}

impl std::error::Error for SharedBuildError {}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SharedBuildState {
    Claimed,
    Running,
    Collecting,
    Provisional,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SharedBuildOwnership {
    Claimed,
    Joined,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SharedBuild {
    pub derivation_path: String,
    pub request_digest: [u8; 32],
    pub state: SharedBuildState,
    pub backend_name: String,
    pub backend_kind: BackendKind,
    pub capabilities: BackendCapabilities,
    pub backend_execution_id: Option<String>,
    pub expected_outputs: Vec<String>,
    pub build_request: Option<crate::build::BuildRequest>,
    pub result_metadata: Option<serde_json::Value>,
    pub failure_classification: Option<String>,
    pub created_at: SystemTime,
    pub started_at: Option<SystemTime>,
    pub collecting_at: Option<SystemTime>,
    pub completed_at: Option<SystemTime>,
    pub expires_at: Option<SystemTime>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SharedBuildClaim {
    pub ownership: SharedBuildOwnership,
    pub build: SharedBuild,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SharedBuildQueueEntry {
    pub derivation_path: String,
    pub quota_subject: String,
    pub queue_position: i64,
    pub queued_at: SystemTime,
}

/// Shared executions grouped by admitted derivation requirements, not followers.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SharedBuildDemand {
    pub trivial: bool,
    pub system: String,
    pub features: Vec<String>,
    pub queued: u64,
    pub running: u64,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct SharedBuildOperationalCounts {
    pub queued: u64,
    pub running: u64,
    pub collecting: u64,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SharedBuildAttemptState {
    Running,
    Collecting,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SharedBuildAttempt {
    pub attempt_id: i64,
    pub derivation_path: String,
    pub ordinal: i32,
    pub backend_name: String,
    pub backend_kind: BackendKind,
    pub backend_execution_id: Option<String>,
    pub state: SharedBuildAttemptState,
    pub trace_context: telchar_telemetry::TraceContext,
    pub created_at: SystemTime,
    pub started_at: Option<SystemTime>,
    pub collecting_at: Option<SystemTime>,
    pub completed_at: Option<SystemTime>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SharedBuildAttemptOutcome {
    pub attempt_id: i64,
    pub classification: String,
    pub result_metadata: serde_json::Value,
    pub created_at: SystemTime,
}

pub fn enqueue_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    quota_subject: &str,
    maximum_queued_builds: usize,
) -> Result<SharedBuildQueueEntry, SharedBuildError> {
    let _database_operation = telemetry::DatabaseOperation::start(stringify!(enqueue_shared_build));
    validate_shared_build_identity(database, derivation_path)?;
    if quota_subject.is_empty()
        || quota_subject.len() > crate::service::ipc::MAX_IPC_CREDENTIAL_ID_BYTES
        || quota_subject.contains('\0')
        || maximum_queued_builds == 0
        || maximum_queued_builds > 65_536
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let maximum_queued_builds = i64::try_from(maximum_queued_builds)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    transaction
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&quota_subject],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let queued_count: i64 = transaction
        .query_one(
            "SELECT count(*) FROM shared_builds
             WHERE state = 'claimed' AND quota_subject = $1",
            &[&quota_subject],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .try_get(0)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if queued_count >= maximum_queued_builds {
        return Err(SharedBuildError(SharedBuildFailure::Quota));
    }
    let row = transaction
        .query_opt(
            "UPDATE shared_builds
             SET quota_subject = $2,
                 queue_position = nextval('shared_build_queue_position_seq'),
                 queued_at = transaction_timestamp()
             WHERE derivation_path = $1
               AND state = 'claimed'
               AND quota_subject IS NULL
             RETURNING derivation_path, quota_subject, queue_position, queued_at",
            &[&derivation_path, &quota_subject],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let row = match row {
        Some(row) => row,
        None => {
            let state = transaction
                .query_opt(
                    "SELECT state, quota_subject IS NOT NULL
                     FROM shared_builds WHERE derivation_path = $1",
                    &[&derivation_path],
                )
                .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
            match state {
                Some(state) => {
                    let durable_state: String = state
                        .try_get(0)
                        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
                    let quota_subject_set: bool = state
                        .try_get(1)
                        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
                    tracing::warn!(
                        event = "database.shared_build.enqueue_invalid_state",
                        durable_state,
                        quota_subject_set,
                        "shared build enqueue rejected durable state"
                    );
                }
                None => tracing::warn!(
                    event = "database.shared_build.enqueue_invalid_state",
                    durable_state = "missing",
                    quota_subject_set = false,
                    "shared build enqueue rejected durable state"
                ),
            }
            return Err(SharedBuildError(SharedBuildFailure::InvalidState));
        }
    };
    let entry = decode_shared_build_queue_entry(&row).map_err(SharedBuildError)?;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    Ok(entry)
}

pub fn start_queued_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    maximum_active_builds: usize,
) -> Result<SharedBuild, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(start_queued_shared_build));
    validate_shared_build_identity(database, derivation_path)?;
    if maximum_active_builds == 0 || maximum_active_builds > 65_536 {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let maximum_active_builds = i64::try_from(maximum_active_builds)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let quota_subject: String = transaction
        .query_opt(
            "SELECT quota_subject FROM shared_builds
             WHERE derivation_path = $1 AND state = 'claimed' AND quota_subject IS NOT NULL
             FOR UPDATE",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?
        .try_get(0)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    transaction
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&quota_subject],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let active_count: i64 = transaction
        .query_one(
            "SELECT count(*) FROM shared_builds
             WHERE quota_subject = $1 AND state IN ('running', 'collecting')
               AND NOT EXISTS (SELECT 1 FROM speculative_placement_waits w
                   JOIN shared_build_attempts a USING (attempt_id)
                   WHERE a.derivation_path = shared_builds.derivation_path AND a.state = 'running')",
            &[&quota_subject],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .try_get(0)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if active_count >= maximum_active_builds {
        return Err(SharedBuildError(SharedBuildFailure::Quota));
    }
    let row = transaction
        .query_one(
            "UPDATE shared_builds
             SET state = 'running', started_at = transaction_timestamp()
             WHERE derivation_path = $1 AND state = 'claimed'
             RETURNING derivation_path, request_digest, state, backend_name, backend_kind,
                       execution_recovery, cancellation, log_recovery,
                       backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                       failure_classification, created_at, started_at, collecting_at,
                       completed_at, expires_at",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let build = decode_shared_build(&row).map_err(SharedBuildError)?;
    create_shared_build_attempt(&mut transaction, &build)?;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    Ok(build)
}

pub fn read_queued_shared_builds(
    database: &(impl DatabaseSource + ?Sized),
    limit: usize,
) -> Result<Vec<SharedBuildQueueEntry>, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(read_queued_shared_builds));
    if !database.is_configured() || limit == 0 || limit > 256 {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let limit =
        i64::try_from(limit).map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query(
            "SELECT derivation_path, quota_subject, queue_position, queued_at
             FROM shared_builds
             WHERE state = 'claimed' AND quota_subject IS NOT NULL
             ORDER BY queue_position
             LIMIT $1",
            &[&limit],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .into_iter()
        .map(|row| decode_shared_build_queue_entry(&row).map_err(SharedBuildError))
        .collect()
}

/// Reads one subject's complete bounded ready queue, rather than a global page.
pub fn read_subject_queued_shared_builds(
    database: &(impl DatabaseSource + ?Sized),
    quota_subject: &str,
    limit: usize,
) -> Result<Vec<SharedBuildQueueEntry>, SharedBuildError> {
    let _operation =
        telemetry::DatabaseOperation::start(stringify!(read_subject_queued_shared_builds));
    if !database.is_configured() || quota_subject.is_empty() || limit == 0 || limit > 65_536 {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let limit = limit as i64;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query(
            "SELECT derivation_path, quota_subject, queue_position, queued_at
         FROM shared_builds WHERE quota_subject = $1 AND (state = 'claimed' OR (
             state = 'running' AND EXISTS (SELECT 1 FROM speculative_placement_waits w
             JOIN shared_build_attempts a USING (attempt_id)
             WHERE a.derivation_path = shared_builds.derivation_path AND a.state = 'running'
             AND NOT EXISTS (SELECT 1 FROM provisional_prerequisites p
                 JOIN shared_build_attempts parent ON parent.attempt_id = p.prerequisite_attempt_id
                 WHERE p.attempt_id = a.attempt_id AND parent.state <> 'succeeded'))))
         ORDER BY queue_position LIMIT $2",
            &[&quota_subject, &limit],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .iter()
        .map(|row| decode_shared_build_queue_entry(row).map_err(SharedBuildError))
        .collect()
}

/// Reads ephemeral graph scheduling inputs in bounded batches. No priorities are persisted.
pub fn read_shared_build_scheduling_states(
    database: &(impl DatabaseSource + ?Sized),
    derivation_paths: &[&str],
) -> Result<Vec<(String, SharedBuildState, i64)>, SharedBuildError> {
    let _operation =
        telemetry::DatabaseOperation::start(stringify!(read_shared_build_scheduling_states));
    if !database.is_configured() || derivation_paths.len() > 256 {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query(
            "SELECT derivation_path, CASE WHEN state = 'running' AND EXISTS (
             SELECT 1 FROM speculative_placement_waits w JOIN shared_build_attempts a USING (attempt_id)
             WHERE a.derivation_path = shared_builds.derivation_path AND a.state = 'running'
         ) THEN 'claimed' ELSE state END, queue_position FROM shared_builds
         WHERE derivation_path = ANY($1) AND quota_subject IS NOT NULL
           AND state IN ('claimed', 'running', 'collecting')",
            &[&derivation_paths],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .iter()
        .map(|row| {
            let state: &str = row
                .try_get(1)
                .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
            let state = match state {
                "claimed" => SharedBuildState::Claimed,
                "running" => SharedBuildState::Running,
                "collecting" => SharedBuildState::Collecting,
                _ => return Err(SharedBuildError(SharedBuildFailure::Query)),
            };
            Ok((
                row.try_get(0)
                    .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?,
                state,
                row.try_get(2)
                    .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?,
            ))
        })
        .collect()
}

pub fn read_shared_build_scheduler_subject(
    database: &(impl DatabaseSource + ?Sized),
) -> Result<Option<String>, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(read_shared_build_scheduler_subject));
    if !database.is_configured() {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query_one(
            "SELECT last_admitted_subject FROM shared_build_scheduler_state WHERE singleton",
            &[],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .try_get(0)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))
}

pub fn record_shared_build_scheduler_subject(
    database: &(impl DatabaseSource + ?Sized),
    quota_subject: &str,
) -> Result<(), SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(record_shared_build_scheduler_subject));
    if !database.is_configured()
        || quota_subject.is_empty()
        || quota_subject.len() > crate::service::ipc::MAX_IPC_CREDENTIAL_ID_BYTES
        || quota_subject.contains('\0')
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .execute(
            "UPDATE shared_build_scheduler_state
             SET last_admitted_subject = $1, updated_at = transaction_timestamp()
             WHERE singleton",
            &[&quota_subject],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    Ok(())
}

pub fn read_next_queued_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    after_quota_subject: Option<&str>,
    maximum_subjects: usize,
) -> Result<Option<SharedBuildQueueEntry>, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(read_next_queued_shared_build));
    if !database.is_configured()
        || maximum_subjects == 0
        || maximum_subjects > 256
        || after_quota_subject.is_some_and(|subject| {
            subject.is_empty()
                || subject.len() > crate::service::ipc::MAX_IPC_CREDENTIAL_ID_BYTES
                || subject.contains('\0')
        })
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let row = client
        .query_opt(
            "SELECT derivation_path, quota_subject, queue_position, queued_at
             FROM shared_builds
             WHERE quota_subject IS NOT NULL AND (state = 'claimed' OR (
                 state = 'running' AND EXISTS (SELECT 1 FROM speculative_placement_waits w
                 JOIN shared_build_attempts a USING (attempt_id)
                 WHERE a.derivation_path = shared_builds.derivation_path AND a.state = 'running'
                 AND NOT EXISTS (SELECT 1 FROM provisional_prerequisites p
                     JOIN shared_build_attempts parent ON parent.attempt_id = p.prerequisite_attempt_id
                     WHERE p.attempt_id = a.attempt_id AND parent.state <> 'succeeded'))))
             ORDER BY CASE WHEN $1::text IS NULL OR quota_subject > $1 THEN 0 ELSE 1 END,
                      quota_subject, queue_position
             LIMIT 1",
            &[&after_quota_subject],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    row.map(|row| decode_shared_build_queue_entry(&row).map_err(SharedBuildError))
        .transpose()
}

fn decode_shared_build_queue_entry(row: &Row) -> Result<SharedBuildQueueEntry, SharedBuildFailure> {
    let derivation_path: String = row.try_get(0).map_err(|_| SharedBuildFailure::Query)?;
    let quota_subject: String = row.try_get(1).map_err(|_| SharedBuildFailure::Query)?;
    let queue_position: i64 = row.try_get(2).map_err(|_| SharedBuildFailure::Query)?;
    let queued_at: SystemTime = row.try_get(3).map_err(|_| SharedBuildFailure::Query)?;
    if derivation_path.is_empty() || quota_subject.is_empty() || queue_position <= 0 {
        return Err(SharedBuildFailure::Query);
    }
    Ok(SharedBuildQueueEntry {
        derivation_path,
        quota_subject,
        queue_position,
        queued_at,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn claim_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    request_digest: &[u8],
    backend_name: &str,
    backend_kind: BackendKind,
    capabilities: BackendCapabilities,
    backend_execution_id: Option<&str>,
    expected_outputs: &[&str],
) -> Result<SharedBuildClaim, SharedBuildError> {
    let _database_operation = telemetry::DatabaseOperation::start(stringify!(claim_shared_build));
    claim_shared_build_inner(
        database,
        derivation_path,
        request_digest,
        backend_name,
        backend_kind,
        capabilities,
        backend_execution_id,
        expected_outputs,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn claim_shared_build_with_request(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    request_digest: &[u8],
    backend_name: &str,
    backend_kind: BackendKind,
    capabilities: BackendCapabilities,
    backend_execution_id: Option<&str>,
    expected_outputs: &[&str],
    build_request: &crate::build::BuildRequest,
) -> Result<SharedBuildClaim, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(claim_shared_build_with_request));
    if build_request.validate_for_execution().is_err()
        || build_request.derivation_path() != derivation_path.as_bytes()
        || build_request.shared_build_digest().as_slice() != request_digest
        || build_request
            .expected_outputs()
            .iter()
            .map(|(_, path)| path.as_slice())
            .ne(expected_outputs.iter().map(|path| path.as_bytes()))
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    claim_shared_build_inner(
        database,
        derivation_path,
        request_digest,
        backend_name,
        backend_kind,
        capabilities,
        backend_execution_id,
        expected_outputs,
        Some(build_request),
    )
}

#[allow(clippy::too_many_arguments)]
fn claim_shared_build_inner(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    request_digest: &[u8],
    backend_name: &str,
    backend_kind: BackendKind,
    capabilities: BackendCapabilities,
    backend_execution_id: Option<&str>,
    expected_outputs: &[&str],
    build_request: Option<&crate::build::BuildRequest>,
) -> Result<SharedBuildClaim, SharedBuildError> {
    validate_shared_build_claim(
        database,
        derivation_path,
        request_digest,
        backend_name,
        backend_kind,
        capabilities,
        backend_execution_id,
        expected_outputs,
    )?;
    let encoded_build_request = build_request
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    let backend_kind_value = backend_kind_name(backend_kind);
    let execution_recovery = execution_recovery_name(capabilities.execution_recovery());
    let cancellation = cancellation_name(capabilities.cancellation());
    let log_recovery = log_recovery_name(capabilities.log_recovery());
    let expected_outputs = expected_outputs
        .iter()
        .map(|output| (*output).to_owned())
        .collect::<Vec<_>>();
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let inserted = transaction
        .query_opt(
            "INSERT INTO shared_builds (
                 derivation_path, request_digest, backend_name, backend_kind,
                 execution_recovery, cancellation, log_recovery,
                 backend_execution_id, expected_outputs, build_request
             )
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10::text::jsonb)
             ON CONFLICT (derivation_path) DO UPDATE
             SET original_derivation = CASE WHEN shared_builds.request_digest = EXCLUDED.request_digest THEN shared_builds.original_derivation ELSE NULL END,
                 request_digest = EXCLUDED.request_digest,
                 state = 'claimed',
                 backend_name = EXCLUDED.backend_name,
                 backend_kind = EXCLUDED.backend_kind,
                 execution_recovery = EXCLUDED.execution_recovery,
                 cancellation = EXCLUDED.cancellation,
                 log_recovery = EXCLUDED.log_recovery,
                 backend_execution_id = EXCLUDED.backend_execution_id,
                 expected_outputs = EXCLUDED.expected_outputs,
                 build_request = EXCLUDED.build_request,
                 quota_subject = NULL,
                 queue_position = NULL,
                 queued_at = NULL,
                 result_metadata = NULL,
                 failure_classification = NULL,
                 created_at = transaction_timestamp(),
                 started_at = NULL,
                 collecting_at = NULL,
                 completed_at = NULL,
                 expires_at = NULL
             WHERE (shared_builds.state = 'failed'
                OR (shared_builds.state = 'succeeded'
                    AND shared_builds.expires_at <= transaction_timestamp()))
               AND NOT EXISTS (
                   SELECT 1 FROM nomad_execution_obligations AS obligation
                   JOIN shared_build_attempts AS attempt USING (attempt_id)
                   WHERE attempt.derivation_path = $1 AND obligation.resolved_at IS NULL
               )
             RETURNING derivation_path",
            &[
                &derivation_path,
                &request_digest,
                &backend_name,
                &backend_kind_value,
                &execution_recovery,
                &cancellation,
                &log_recovery,
                &backend_execution_id,
                &expected_outputs,
                &encoded_build_request,
            ],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .is_some();
    let row = transaction
        .query_one(
            "SELECT derivation_path, request_digest, state, backend_name, backend_kind,
                    execution_recovery, cancellation, log_recovery,
                    backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                    failure_classification, created_at, started_at, collecting_at,
                    completed_at, expires_at
             FROM shared_builds WHERE derivation_path = $1",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let build = decode_shared_build(&row).map_err(SharedBuildError)?;
    if build.request_digest.as_slice() != request_digest {
        return Err(SharedBuildError(SharedBuildFailure::Conflict));
    }
    if !inserted
        && (build.expected_outputs != expected_outputs
            || build.build_request.as_ref() != build_request)
    {
        return Err(SharedBuildError(SharedBuildFailure::Conflict));
    }
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    Ok(SharedBuildClaim {
        ownership: if inserted {
            SharedBuildOwnership::Claimed
        } else {
            SharedBuildOwnership::Joined
        },
        build,
    })
}

pub fn read_shared_build_by_execution(
    database: &(impl DatabaseSource + ?Sized),
    backend_name: &str,
    backend_execution_id: &str,
) -> Result<Option<SharedBuild>, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(read_shared_build_by_execution));
    if !database.is_configured()
        || backend_name.is_empty()
        || backend_name.len() > MAX_IPC_COMPONENT_BYTES
        || backend_name.contains('\0')
        || backend_execution_id.is_empty()
        || backend_execution_id.len() > nix_worker_protocol::MAXIMUM_WORKER_STORE_PATH_BYTES
        || backend_execution_id.contains('\0')
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query_opt(
            "SELECT derivation_path, request_digest, state, backend_name, backend_kind,
                    execution_recovery, cancellation, log_recovery,
                    backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                    failure_classification, created_at, started_at, collecting_at,
                    completed_at, expires_at
             FROM shared_builds
             WHERE backend_name = $1
               AND backend_execution_id = $2
               AND state IN ('running', 'collecting')",
            &[&backend_name, &backend_execution_id],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .map(|row| decode_shared_build(&row).map_err(SharedBuildError))
        .transpose()
}

pub fn provisional_output(
    database: &(impl DatabaseSource + ?Sized),
    path: &[u8],
) -> Result<bool, SharedBuildError> {
    let started = std::time::Instant::now();
    let path = std::str::from_utf8(path)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let checkout_elapsed_us = started.elapsed().as_micros() as u64;
    let queried = std::time::Instant::now();
    let result = client
        .query_one(
            "SELECT EXISTS (
             SELECT 1 FROM shared_builds b
             WHERE $1 = ANY(b.expected_outputs) AND b.state != 'succeeded'
               AND EXISTS (SELECT 1 FROM provisional_prerequisites p
                           JOIN shared_build_attempts a USING (attempt_id)
                           WHERE a.derivation_path = b.derivation_path)
         )",
            &[&path],
        )
        .map(|row| row.get(0))
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query));
    tracing::debug!(
        event = "database.provisional_output.checked",
        checkout_elapsed_us,
        query_elapsed_us = queried.elapsed().as_micros() as u64,
        elapsed_us = started.elapsed().as_micros() as u64,
        success = result.is_ok(),
        provisional = result.as_ref().ok().copied()
    );
    result
}

pub fn read_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
) -> Result<Option<SharedBuild>, SharedBuildError> {
    let _database_operation = telemetry::DatabaseOperation::start(stringify!(read_shared_build));
    validate_shared_build_identity(database, derivation_path)?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query_opt(
            "SELECT derivation_path, request_digest, state, backend_name, backend_kind,
                    execution_recovery, cancellation, log_recovery,
                    backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                    failure_classification, created_at, started_at, collecting_at,
                    completed_at, expires_at
             FROM shared_builds WHERE derivation_path = $1",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .map(|row| decode_shared_build(&row).map_err(SharedBuildError))
        .transpose()
}

pub fn read_shared_build_operational_counts(
    database: &(impl DatabaseSource + ?Sized),
) -> Result<SharedBuildOperationalCounts, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(read_shared_build_operational_counts));
    if !database.is_configured() {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let row = client
        .query_one(
            "SELECT count(*) FILTER (WHERE state = 'claimed' AND queue_position IS NOT NULL),
                    count(*) FILTER (WHERE state = 'running'),
                    count(*) FILTER (WHERE state = 'collecting')
             FROM shared_builds",
            &[],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let count = |index| -> Result<u64, SharedBuildError> {
        u64::try_from(
            row.try_get::<_, i64>(index)
                .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?,
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))
    };
    Ok(SharedBuildOperationalCounts {
        queued: count(0)?,
        running: count(1)?,
        collecting: count(2)?,
    })
}

/// Streams active leader specifications into requirement/classification counts.
/// Specifications are discarded per row; no NARs, logs, or followers are loaded.
pub fn read_shared_build_demand(
    database: &(impl DatabaseSource + ?Sized),
) -> Result<Vec<SharedBuildDemand>, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(read_shared_build_demand));
    if !database.is_configured() {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut counts = std::collections::BTreeMap::<(String, Vec<String>, bool), (u64, u64)>::new();
    let mut invalid = false;
    client
        .query_each(
            "SELECT build_request::text, state = 'running' FROM shared_builds
         WHERE (state = 'claimed' AND queue_position IS NOT NULL) OR state = 'running'",
            &[],
            |row| {
                let decode = || -> Option<(crate::build::BuildRequest, bool)> {
                    let specification: String = row.try_get(0).ok()?;
                    let request: crate::build::BuildRequest =
                        serde_json::from_str(&specification).ok()?;
                    request.validate_for_execution().ok()?;
                    Some((request, row.try_get(1).ok()?))
                };
                let Some((request, running)) = decode() else {
                    invalid = true;
                    return;
                };
                let key = (
                    request.system().to_owned(),
                    request.required_system_features().to_vec(),
                    request.trivial_reason().is_some(),
                );
                let count = counts.entry(key).or_default();
                if running {
                    count.1 += 1;
                } else {
                    count.0 += 1;
                }
            },
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if invalid {
        return Err(SharedBuildError(SharedBuildFailure::Query));
    }
    Ok(counts
        .into_iter()
        .map(
            |((system, features, trivial), (queued, running))| SharedBuildDemand {
                system,
                features,
                trivial,
                queued,
                running,
            },
        )
        .collect())
}

pub fn read_active_shared_builds(
    database: &(impl DatabaseSource + ?Sized),
    limit: usize,
) -> Result<Vec<SharedBuild>, SharedBuildError> {
    read_active_shared_builds_after(database, None, limit)
}

pub fn read_active_shared_builds_after(
    database: &(impl DatabaseSource + ?Sized),
    after: Option<(SystemTime, &str)>,
    limit: usize,
) -> Result<Vec<SharedBuild>, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(read_active_shared_builds));
    let (after_created_at, after_path) = after.unzip();
    if !database.is_configured() || limit == 0 || limit > 256 {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let limit =
        i64::try_from(limit).map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query(
            "SELECT derivation_path, request_digest, state, backend_name, backend_kind,
                    execution_recovery, cancellation, log_recovery,
                    backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                    failure_classification, created_at, started_at, collecting_at,
                    completed_at, expires_at
             FROM shared_builds
             WHERE state IN ('claimed', 'running', 'collecting', 'provisional')
               AND ($2::timestamptz IS NULL OR (created_at, derivation_path) > ($2, $3::text))
             ORDER BY created_at, derivation_path
             LIMIT $1",
            &[&limit, &after_created_at, &after_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .into_iter()
        .map(|row| decode_shared_build(&row).map_err(SharedBuildError))
        .collect()
}

pub fn start_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
) -> Result<SharedBuild, SharedBuildError> {
    let _database_operation = telemetry::DatabaseOperation::start(stringify!(start_shared_build));
    validate_shared_build_identity(database, derivation_path)?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let row = transaction
        .query_opt(
            "UPDATE shared_builds
             SET state = 'running', started_at = transaction_timestamp()
             WHERE derivation_path = $1 AND state = 'claimed'
             RETURNING derivation_path, request_digest, state, backend_name, backend_kind,
                       execution_recovery, cancellation, log_recovery,
                       backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                       failure_classification, created_at, started_at, collecting_at,
                       completed_at, expires_at",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    let build = decode_shared_build(&row).map_err(SharedBuildError)?;
    create_shared_build_attempt(&mut transaction, &build)?;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    crate::service::metrics::shared_build_started();
    Ok(build)
}

pub fn reassign_running_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    backend_name: &str,
    backend_kind: BackendKind,
    capabilities: BackendCapabilities,
    backend_execution_id: Option<&str>,
) -> Result<SharedBuild, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(reassign_running_shared_build));
    validate_shared_build_identity(database, derivation_path)?;
    let valid_execution_id = backend_execution_id.is_none_or(|execution_id| {
        !execution_id.is_empty()
            && execution_id.len() <= nix_worker_protocol::MAXIMUM_WORKER_STORE_PATH_BYTES
            && !execution_id.contains('\0')
    });
    if backend_name.is_empty()
        || backend_name.len() > MAX_IPC_COMPONENT_BYTES
        || backend_name.contains('\0')
        || capabilities != backend_kind.capabilities()
        || !valid_execution_id
        || (capabilities.execution_recovery() == ExecutionRecovery::Adoptable
            && backend_execution_id.is_none())
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let backend_kind_value = backend_kind_name(backend_kind);
    let execution_recovery = execution_recovery_name(capabilities.execution_recovery());
    let cancellation = cancellation_name(capabilities.cancellation());
    let log_recovery = log_recovery_name(capabilities.log_recovery());
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let row = transaction
        .query_opt(
            "UPDATE shared_builds
             SET backend_name = $2,
                 backend_kind = $3,
                 execution_recovery = $4,
                 cancellation = $5,
                 log_recovery = $6,
                 backend_execution_id = $7
             WHERE derivation_path = $1 AND state = 'running'
               AND NOT EXISTS (
                   SELECT 1 FROM nomad_execution_obligations AS obligation
                   JOIN shared_build_attempts AS attempt USING (attempt_id)
                   WHERE attempt.derivation_path = $1 AND obligation.resolved_at IS NULL
               )
             RETURNING derivation_path, request_digest, state, backend_name, backend_kind,
                       execution_recovery, cancellation, log_recovery,
                       backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                       failure_classification, created_at, started_at, collecting_at,
                       completed_at, expires_at",
            &[
                &derivation_path,
                &backend_name,
                &backend_kind_value,
                &execution_recovery,
                &cancellation,
                &log_recovery,
                &backend_execution_id,
            ],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    let reassigned_attempts = transaction
        .execute(
            "UPDATE shared_build_attempts
             SET backend_name = $2, backend_kind = $3, backend_execution_id = $4
             WHERE derivation_path = $1 AND state = 'running'",
            &[
                &derivation_path,
                &backend_name,
                &backend_kind_value,
                &backend_execution_id,
            ],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if reassigned_attempts != 1 {
        return Err(SharedBuildError(SharedBuildFailure::InvalidState));
    }
    let build = decode_shared_build(&row).map_err(SharedBuildError)?;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    Ok(build)
}

pub fn retry_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    current_execution_id: &str,
    next_execution_id: &str,
    failure_classification: &str,
    result_metadata: &serde_json::Value,
) -> Result<SharedBuildAttempt, SharedBuildError> {
    let _database_operation = telemetry::DatabaseOperation::start(stringify!(retry_shared_build));
    validate_shared_build_identity(database, derivation_path)?;
    let result_metadata_text = serde_json::to_string(result_metadata)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    if current_execution_id.is_empty()
        || current_execution_id.len() > nix_worker_protocol::MAXIMUM_WORKER_STORE_PATH_BYTES
        || current_execution_id.contains('\0')
        || next_execution_id.is_empty()
        || next_execution_id.len() > nix_worker_protocol::MAXIMUM_WORKER_STORE_PATH_BYTES
        || next_execution_id.contains('\0')
        || failure_classification.is_empty()
        || failure_classification.len() > MAX_IPC_COMPONENT_BYTES
        || failure_classification.contains('\0')
        || !result_metadata.is_object()
        || result_metadata_text.len() > 1_048_576
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let row = transaction
        .query_opt(
            "UPDATE shared_builds
             SET backend_execution_id = $3
             WHERE derivation_path = $1
               AND backend_execution_id = $2
               AND state = 'running'
               AND NOT EXISTS (
                   SELECT 1 FROM nomad_execution_obligations AS obligation
                   JOIN shared_build_attempts AS attempt USING (attempt_id)
                   WHERE attempt.derivation_path = $1
                     AND obligation.resolved_at IS NULL
               )
             RETURNING derivation_path, request_digest, state, backend_name, backend_kind,
                       execution_recovery, cancellation, log_recovery,
                       backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                       failure_classification, created_at, started_at, collecting_at,
                       completed_at, expires_at",
            &[&derivation_path, &current_execution_id, &next_execution_id],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    let completed_attempt = transaction
        .query_opt(
            "UPDATE shared_build_attempts
             SET state = 'failed', completed_at = transaction_timestamp()
             WHERE derivation_path = $1
               AND backend_execution_id = $2
               AND state = 'running'
             RETURNING attempt_id, traceparent, tracestate",
            &[&derivation_path, &current_execution_id],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    let attempt_id: i64 = completed_attempt
        .try_get(0)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let trace_context = telchar_telemetry::TraceContext::new(
        completed_attempt
            .try_get(1)
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?,
        completed_attempt
            .try_get(2)
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?,
    )
    .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    transaction
        .execute(
            "INSERT INTO shared_build_attempt_outcomes (
                 attempt_id, classification, result_metadata
             ) VALUES ($1, $2, $3::text::jsonb)",
            &[&attempt_id, &failure_classification, &result_metadata_text],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let build = decode_shared_build(&row).map_err(SharedBuildError)?;
    let mut attempt = create_shared_build_attempt(&mut transaction, &build)?;
    if failure_classification == "speculative-placement-withdrawn" {
        transaction.execute(
            "UPDATE shared_builds SET queue_position = nextval('shared_build_queue_position_seq'),
                queued_at = transaction_timestamp() WHERE derivation_path = $1 AND quota_subject IS NOT NULL", &[&derivation_path],
        ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
        transaction
            .execute(
                "INSERT INTO speculative_placement_waits (attempt_id) VALUES ($1)",
                &[&attempt.attempt_id],
            )
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
        transaction
            .execute(
                "INSERT INTO speculative_deadlines (attempt_id, deadline)
             SELECT $2, deadline FROM speculative_deadlines WHERE attempt_id = $1",
                &[&attempt_id, &attempt.attempt_id],
            )
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
        transaction.execute(
            "INSERT INTO provisional_prerequisites (attempt_id, prerequisite_attempt_id)
             SELECT $2, prerequisite_attempt_id FROM provisional_prerequisites WHERE attempt_id = $1",
            &[&attempt_id, &attempt.attempt_id],
        ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    }
    transaction
        .execute(
            "UPDATE shared_build_attempts SET traceparent = $2, tracestate = $3
             WHERE attempt_id = $1",
            &[
                &attempt.attempt_id,
                &trace_context.traceparent(),
                &trace_context.tracestate(),
            ],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    attempt.trace_context = trace_context;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    Ok(attempt)
}

pub fn shared_build_waits_for_placement(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
) -> Result<bool, SharedBuildError> {
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM speculative_placement_waits w
        JOIN shared_build_attempts a USING (attempt_id)
        WHERE a.derivation_path = $1 AND a.state = 'running')",
            &[&derivation_path],
        )
        .map(|row| row.get(0))
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))
}

pub fn resume_shared_build_placement(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    maximum_active_builds: usize,
) -> Result<bool, SharedBuildError> {
    if maximum_active_builds == 0 || maximum_active_builds > 65_536 {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let row = transaction
        .query_opt(
            "SELECT quota_subject FROM shared_builds
        WHERE derivation_path = $1 AND state = 'running' FOR UPDATE",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    let subject: String = row.get(0);
    transaction
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&subject],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let count: i64 = transaction.query_one("SELECT count(*) FROM shared_builds s
        WHERE quota_subject = $1 AND state IN ('running', 'collecting')
        AND NOT EXISTS (SELECT 1 FROM speculative_placement_waits w JOIN shared_build_attempts a USING (attempt_id)
            WHERE a.derivation_path = s.derivation_path AND a.state = 'running')", &[&subject])
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?.get(0);
    let queued: bool = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM shared_builds queued JOIN shared_builds waiting
            ON waiting.derivation_path = $2 WHERE queued.quota_subject = $1
            AND queued.state = 'claimed' AND queued.queue_position < waiting.queue_position)",
            &[&subject, &derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .get(0);
    if count >= maximum_active_builds as i64 || queued {
        return Ok(false);
    }
    let removed = transaction.execute("DELETE FROM speculative_placement_waits w USING shared_build_attempts a
        WHERE w.attempt_id = a.attempt_id AND a.derivation_path = $1 AND a.state = 'running'
        AND NOT EXISTS (SELECT 1 FROM provisional_prerequisites p JOIN shared_build_attempts parent
            ON parent.attempt_id = p.prerequisite_attempt_id WHERE p.attempt_id = a.attempt_id AND parent.state <> 'succeeded')",
        &[&derivation_path]).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    Ok(removed == 1)
}

pub fn collect_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
) -> Result<SharedBuild, SharedBuildError> {
    collect_shared_build_inner(database, derivation_path, None)
}

pub fn collect_shared_build_execution(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    attempt_id: i64,
) -> Result<SharedBuild, SharedBuildError> {
    collect_shared_build_inner(database, derivation_path, Some(attempt_id))
}

fn collect_shared_build_inner(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    attempt_id: Option<i64>,
) -> Result<SharedBuild, SharedBuildError> {
    let _database_operation = telemetry::DatabaseOperation::start(stringify!(collect_shared_build));
    validate_shared_build_identity(database, derivation_path)?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let row = transaction
        .query_opt(
            "UPDATE shared_builds
             SET state = 'collecting', collecting_at = transaction_timestamp()
             WHERE derivation_path = $1 AND state = 'running'
               AND ($2::bigint IS NULL OR EXISTS (
                   SELECT 1 FROM shared_build_attempts a
                   WHERE a.derivation_path = shared_builds.derivation_path
                     AND a.attempt_id = $2 AND a.state = 'running'
                     AND a.backend_execution_id IS NOT DISTINCT FROM shared_builds.backend_execution_id
               ))
             RETURNING derivation_path, request_digest, state, backend_name, backend_kind,
                       execution_recovery, cancellation, log_recovery,
                       backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                       failure_classification, created_at, started_at, collecting_at,
                       completed_at, expires_at",
            &[&derivation_path, &attempt_id],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    transaction
        .execute(
            "UPDATE shared_build_attempts
             SET state = 'collecting', collecting_at = transaction_timestamp()
             WHERE derivation_path = $1 AND state = 'running'",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .eq(&1)
        .then_some(())
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    let build = decode_shared_build(&row).map_err(SharedBuildError)?;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    crate::service::metrics::shared_build_collecting();
    Ok(build)
}

pub fn defer_shared_build_success(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    result_metadata: &serde_json::Value,
) -> Result<(), SharedBuildError> {
    let metadata = serde_json::to_string(result_metadata)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    if !result_metadata.is_object() || metadata.len() > 1_048_576 {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let changed = client.execute(
        "UPDATE shared_builds SET state = 'provisional', result_metadata = $2::text::jsonb
         WHERE derivation_path = $1 AND state = 'collecting'
           AND EXISTS (SELECT 1 FROM shared_build_attempts a JOIN provisional_prerequisites p USING (attempt_id)
                       WHERE a.derivation_path = $1 AND a.state = 'collecting')",
        &[&derivation_path, &metadata],
    ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if changed != 1 {
        return Err(SharedBuildError(SharedBuildFailure::InvalidState));
    }
    Ok(())
}

pub fn complete_shared_build_success(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    result_metadata: &serde_json::Value,
    retention: Duration,
) -> Result<SharedBuild, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(complete_shared_build_success));
    complete_shared_build(
        database,
        derivation_path,
        SharedBuildState::Succeeded,
        None,
        None,
        result_metadata,
        retention,
    )
}

pub fn complete_shared_build_failure(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    failure_classification: &str,
    result_metadata: &serde_json::Value,
    retention: Duration,
) -> Result<SharedBuild, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(complete_shared_build_failure));
    complete_shared_build(
        database,
        derivation_path,
        SharedBuildState::Failed,
        Some(failure_classification),
        None,
        result_metadata,
        retention,
    )
}

pub fn complete_shared_build_execution(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    attempt_id: i64,
    failure_classification: Option<&str>,
    result_metadata: &serde_json::Value,
    retention: Duration,
) -> Result<SharedBuild, SharedBuildError> {
    complete_shared_build(
        database,
        derivation_path,
        if failure_classification.is_some() {
            SharedBuildState::Failed
        } else {
            SharedBuildState::Succeeded
        },
        failure_classification,
        Some(attempt_id),
        result_metadata,
        retention,
    )
}

fn create_shared_build_attempt(
    transaction: &mut DatabaseTransaction<'_>,
    build: &SharedBuild,
) -> Result<SharedBuildAttempt, SharedBuildError> {
    let ordinal: i32 = transaction
        .query_one(
            "SELECT COALESCE(max(ordinal), 0) + 1 FROM shared_build_attempts WHERE derivation_path = $1",
            &[&build.derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .try_get(0)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let trace_context = telchar_telemetry::TraceContext::capture_current();
    let row = transaction
        .query_one(
            "INSERT INTO shared_build_attempts (
                 derivation_path, ordinal, backend_name, backend_kind,
                 backend_execution_id, state, started_at, traceparent, tracestate
             )
             VALUES ($1, $2, $3, $4, $5, 'running', transaction_timestamp(), $6, $7)
             RETURNING attempt_id, derivation_path, ordinal, backend_name, backend_kind,
                       backend_execution_id, state, traceparent, tracestate, created_at, started_at,
                       collecting_at, completed_at",
            &[
                &build.derivation_path,
                &ordinal,
                &build.backend_name,
                &backend_kind_name(build.backend_kind),
                &build.backend_execution_id,
                &trace_context.traceparent(),
                &trace_context.tracestate(),
            ],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    decode_shared_build_attempt(&row).map_err(SharedBuildError)
}

pub fn record_shared_build_attempt_trace_context(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    backend_execution_id: &str,
    trace_context: &telchar_telemetry::TraceContext,
) -> Result<(), SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(record_shared_build_attempt_trace_context));
    validate_shared_build_identity(database, derivation_path)?;
    trace_context
        .validate()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    if backend_execution_id.is_empty() || backend_execution_id.len() > 4096 {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let updated = client
        .execute(
            "UPDATE shared_build_attempts
             SET traceparent = $3, tracestate = $4
             WHERE derivation_path = $1
               AND backend_execution_id = $2
               AND state IN ('running', 'collecting')",
            &[
                &derivation_path,
                &backend_execution_id,
                &trace_context.traceparent(),
                &trace_context.tracestate(),
            ],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if updated != 1 {
        return Err(SharedBuildError(SharedBuildFailure::InvalidState));
    }
    Ok(())
}

pub fn retain_nomad_execution_obligation(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    execution_id: &str,
) -> Result<i64, SharedBuildError> {
    let _operation =
        telemetry::DatabaseOperation::start(stringify!(retain_nomad_execution_obligation));
    validate_shared_build_identity(database, derivation_path)?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let shared = transaction.query_opt(
        "SELECT build_request::text FROM shared_builds WHERE derivation_path = $1 AND backend_kind = 'nomad' AND backend_execution_id = $2 AND state = 'running' FOR UPDATE",
        &[&derivation_path, &execution_id],
    ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    let encoded_request: Option<String> = shared.get(0);
    if let Some(encoded_request) = encoded_request {
        let request: crate::build::BuildRequest = serde_json::from_str(&encoded_request)
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
        let mut required = request
            .input_sources()
            .iter()
            .map(|path| {
                std::str::from_utf8(path)
                    .map(str::to_owned)
                    .map_err(|_| SharedBuildError(SharedBuildFailure::Query))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let producer_requests = transaction
            .query(
                "SELECT producer.build_request::text FROM provisional_prerequisites p
             JOIN shared_build_attempts child ON child.attempt_id = p.attempt_id
             JOIN shared_build_attempts parent ON parent.attempt_id = p.prerequisite_attempt_id
             JOIN shared_builds producer ON producer.derivation_path = parent.derivation_path
             WHERE child.derivation_path = $1 AND child.state = 'running'
               AND parent.state = 'collecting' AND producer.state IN ('collecting', 'provisional')
               AND child.backend_name = parent.backend_name",
                &[&derivation_path],
            )
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
        let mut producer_inputs = std::collections::BTreeSet::new();
        for producer in producer_requests {
            if let Some(encoded) = producer.get::<_, Option<String>>(0) {
                let request: crate::build::BuildRequest = serde_json::from_str(&encoded)
                    .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
                producer_inputs.extend(request.input_sources().iter().cloned());
            }
        }
        required.retain(|path| !producer_inputs.contains(path.as_bytes()));
        if !required.is_empty() {
            let retained: bool = transaction.query_one(
                "SELECT EXISTS (SELECT 1 FROM build_requests AS request
                 WHERE request.derivation_path = $1 AND NOT EXISTS (
                     SELECT 1 FROM unnest($2::text[]) AS required(path) WHERE NOT EXISTS (
                         SELECT 1 FROM provisional_prerequisites p
                         JOIN shared_build_attempts child ON child.attempt_id = p.attempt_id
                         JOIN shared_build_attempts parent ON parent.attempt_id = p.prerequisite_attempt_id
                         JOIN shared_builds producer ON producer.derivation_path = parent.derivation_path
                         WHERE child.derivation_path = $1 AND child.state = 'running'
                           AND parent.state = 'collecting' AND producer.state IN ('collecting', 'provisional')
                           AND child.backend_name = parent.backend_name
                           AND required.path = ANY(producer.expected_outputs)
                     ) AND NOT EXISTS (
                         SELECT 1 FROM store_leases AS lease WHERE lease.owner_kind = 'request'
                         AND lease.owner_id = request.request_id AND lease.store_path = required.path
                         AND lease.purpose = 'input' AND lease.state = 'active'
                     )
                 ))", &[&derivation_path, &required],
            ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?.get(0);
            if !retained {
                return Err(SharedBuildError(SharedBuildFailure::InvalidState));
            }
        }
    }
    let inputs_released: bool = transaction.query_one(
        "SELECT EXISTS (
             SELECT 1 FROM build_requests AS request JOIN store_leases AS lease
             ON lease.owner_kind = 'request' AND lease.owner_id = request.request_id
             WHERE request.derivation_path = $1 AND lease.purpose IN ('input', 'derivation')
         ) AND NOT EXISTS (
             SELECT 1 FROM build_requests AS request
             WHERE request.derivation_path = $1
             AND EXISTS (SELECT 1 FROM store_leases AS lease WHERE lease.owner_kind = 'request'
                 AND lease.owner_id = request.request_id AND lease.purpose IN ('input', 'derivation') AND lease.state = 'active')
             AND NOT EXISTS (SELECT 1 FROM store_leases AS lease WHERE lease.owner_kind = 'request'
                 AND lease.owner_id = request.request_id AND lease.purpose IN ('input', 'derivation') AND lease.state <> 'active')
         )", &[&derivation_path],
    ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?.get(0);
    if inputs_released {
        return Err(SharedBuildError(SharedBuildFailure::InvalidState));
    }
    let attempt_id: i64 = transaction.query_one(
        "SELECT attempt_id FROM shared_build_attempts WHERE derivation_path = $1 AND backend_execution_id = $2 AND state = 'running' ORDER BY ordinal DESC LIMIT 1",
        &[&derivation_path, &execution_id],
    ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?.get(0);
    transaction
        .query_opt(
            "INSERT INTO nomad_execution_obligations (attempt_id) VALUES ($1)
         ON CONFLICT (attempt_id) DO UPDATE SET attempt_id = EXCLUDED.attempt_id
         WHERE nomad_execution_obligations.resolved_at IS NULL RETURNING attempt_id",
            &[&attempt_id],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    Ok(attempt_id)
}

pub fn read_nomad_execution_obligations(
    database: &(impl DatabaseSource + ?Sized),
) -> Result<Vec<(i64, String)>, SharedBuildError> {
    let _operation =
        telemetry::DatabaseOperation::start(stringify!(read_nomad_execution_obligations));
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query(
            "SELECT attempt.attempt_id, attempt.backend_name
         FROM nomad_execution_obligations AS obligation
         JOIN shared_build_attempts AS attempt USING (attempt_id)
         WHERE obligation.resolved_at IS NULL ORDER BY attempt.attempt_id",
            &[],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .iter()
        .map(|row| {
            Ok((
                row.try_get(0)
                    .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?,
                row.try_get(1)
                    .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?,
            ))
        })
        .collect()
}

pub fn resolve_nomad_execution_obligation(
    database: &(impl DatabaseSource + ?Sized),
    attempt_id: i64,
) -> Result<(), SharedBuildError> {
    let _operation =
        telemetry::DatabaseOperation::start(stringify!(resolve_nomad_execution_obligation));
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client.execute(
        "UPDATE nomad_execution_obligations SET resolved_at = transaction_timestamp() WHERE attempt_id = $1 AND resolved_at IS NULL",
        &[&attempt_id],
    ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    Ok(())
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum PrerequisiteState {
    Succeeded,
    Waiting,
    Failed(String),
}

pub fn read_provisional_prerequisites(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
) -> Result<PrerequisiteState, SharedBuildError> {
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let rows = client
        .query(
            "SELECT parent.state, parent.derivation_path FROM provisional_prerequisites p
         JOIN shared_build_attempts child ON child.attempt_id = p.attempt_id
         JOIN shared_build_attempts parent ON parent.attempt_id = p.prerequisite_attempt_id
         WHERE child.derivation_path = $1 AND child.state IN ('running', 'collecting')
         ORDER BY parent.attempt_id",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if let Some(failed) = rows.iter().find(|row| row.get::<_, String>(0) == "failed") {
        return Ok(PrerequisiteState::Failed(failed.get(1)));
    }
    Ok(
        if rows
            .iter()
            .all(|row| row.get::<_, String>(0) == "succeeded")
        {
            PrerequisiteState::Succeeded
        } else {
            PrerequisiteState::Waiting
        },
    )
}

pub fn record_speculative_deadline(
    database: &(impl DatabaseSource + ?Sized),
    attempt_id: i64,
    timeout: Duration,
) -> Result<(), SharedBuildError> {
    let seconds = i64::try_from(timeout.as_secs())
        .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let changed = client
        .execute(
            "INSERT INTO speculative_deadlines (attempt_id, deadline)
         SELECT attempt_id, started_at + $2::bigint * interval '1 second'
         FROM shared_build_attempts WHERE attempt_id = $1 AND state = 'running'
         ON CONFLICT (attempt_id) DO NOTHING",
            &[&attempt_id, &seconds],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if changed != 1 {
        return Err(SharedBuildError(SharedBuildFailure::InvalidState));
    }
    Ok(())
}

pub fn speculative_deadline_expired(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
) -> Result<bool, SharedBuildError> {
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM speculative_deadlines d
         JOIN shared_build_attempts a USING (attempt_id)
         WHERE a.derivation_path = $1 AND a.state IN ('running', 'collecting')
           AND d.deadline <= transaction_timestamp())",
            &[&derivation_path],
        )
        .map(|row| row.get(0))
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))
}

pub fn record_provisional_prerequisites(
    database: &(impl DatabaseSource + ?Sized),
    attempt_id: i64,
    prerequisites: &[i64],
) -> Result<(), SharedBuildError> {
    let prerequisites = prerequisites
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if prerequisites.is_empty() || prerequisites.len() > 4096 || prerequisites.contains(&attempt_id)
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let child = transaction
        .query_opt(
            "SELECT a.backend_name, a.backend_kind FROM shared_build_attempts a
         JOIN shared_builds b USING (derivation_path)
         WHERE a.attempt_id = $1 AND a.state = 'running' AND b.state = 'running'
           AND a.backend_name = b.backend_name
           AND a.backend_execution_id IS NOT DISTINCT FROM b.backend_execution_id
         FOR UPDATE OF b, a",
            &[&attempt_id],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    let backend: String = child.get(0);
    let kind: String = child.get(1);
    let parents = transaction
        .query(
            "SELECT a.attempt_id FROM shared_build_attempts a
         JOIN shared_builds b USING (derivation_path)
         WHERE a.attempt_id = ANY($1) AND a.state IN ('collecting', 'succeeded')
           AND b.state IN ('collecting', 'provisional', 'succeeded')
           AND a.backend_name = $2 AND a.backend_kind = $3
           AND a.backend_name = b.backend_name
           AND a.backend_execution_id IS NOT DISTINCT FROM b.backend_execution_id
         ORDER BY a.attempt_id FOR SHARE OF a, b",
            &[&prerequisites, &backend, &kind],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if parents.len() != prerequisites.len() {
        return Err(SharedBuildError(SharedBuildFailure::InvalidState));
    }
    let existing = transaction
        .query(
            "SELECT prerequisite_attempt_id FROM provisional_prerequisites
         WHERE attempt_id = $1 ORDER BY prerequisite_attempt_id",
            &[&attempt_id],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .iter()
        .map(|row| row.get::<_, i64>(0))
        .collect::<Vec<_>>();
    if !existing.is_empty() && existing != prerequisites {
        return Err(SharedBuildError(SharedBuildFailure::Conflict));
    }
    transaction
        .execute(
            "INSERT INTO provisional_prerequisites (attempt_id, prerequisite_attempt_id)
         SELECT $1, unnest($2::bigint[]) ON CONFLICT DO NOTHING",
            &[&attempt_id, &prerequisites],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    if existing.is_empty() {
        crate::service::metrics::speculative_started();
    }
    Ok(())
}

pub fn read_shared_build_attempt_by_id(
    database: &(impl DatabaseSource + ?Sized),
    attempt_id: i64,
) -> Result<Option<SharedBuildAttempt>, SharedBuildError> {
    let _operation =
        telemetry::DatabaseOperation::start(stringify!(read_shared_build_attempt_by_id));
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query_opt(
            "SELECT attempt_id, derivation_path, ordinal, backend_name, backend_kind,
                backend_execution_id, state, traceparent, tracestate, created_at, started_at,
                collecting_at, completed_at FROM shared_build_attempts WHERE attempt_id = $1",
            &[&attempt_id],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .map(|row| decode_shared_build_attempt(&row).map_err(SharedBuildError))
        .transpose()
}

pub fn read_shared_build_attempt(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
) -> Result<Option<SharedBuildAttempt>, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(read_shared_build_attempt));
    validate_shared_build_identity(database, derivation_path)?;
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query_opt(
            "SELECT attempt_id, derivation_path, ordinal, backend_name, backend_kind,
                    backend_execution_id, state, traceparent, tracestate, created_at, started_at,
                    collecting_at, completed_at
             FROM shared_build_attempts
             WHERE derivation_path = $1
             ORDER BY ordinal DESC
             LIMIT 1",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .map(|row| decode_shared_build_attempt(&row).map_err(SharedBuildError))
        .transpose()
}

pub fn read_shared_build_attempt_outcome(
    database: &(impl DatabaseSource + ?Sized),
    attempt_id: &i64,
) -> Result<Option<SharedBuildAttemptOutcome>, SharedBuildError> {
    let _database_operation =
        telemetry::DatabaseOperation::start(stringify!(read_shared_build_attempt_outcome));
    if !database.is_configured() || *attempt_id <= 0 {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let mut client =
        connect(database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    client
        .query_opt(
            "SELECT attempt_id, classification, result_metadata::text, created_at
             FROM shared_build_attempt_outcomes WHERE attempt_id = $1",
            &[attempt_id],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .map(|row| decode_shared_build_attempt_outcome(&row).map_err(SharedBuildError))
        .transpose()
}

fn decode_shared_build_attempt(row: &Row) -> Result<SharedBuildAttempt, SharedBuildFailure> {
    let backend_kind: String = row.try_get(4).map_err(|_| SharedBuildFailure::Query)?;
    let state: String = row.try_get(6).map_err(|_| SharedBuildFailure::Query)?;
    let trace_context = telchar_telemetry::TraceContext::new(
        row.try_get(7).map_err(|_| SharedBuildFailure::Query)?,
        row.try_get(8).map_err(|_| SharedBuildFailure::Query)?,
    )
    .map_err(|_| SharedBuildFailure::Query)?;
    Ok(SharedBuildAttempt {
        attempt_id: row.try_get(0).map_err(|_| SharedBuildFailure::Query)?,
        derivation_path: row.try_get(1).map_err(|_| SharedBuildFailure::Query)?,
        ordinal: row.try_get(2).map_err(|_| SharedBuildFailure::Query)?,
        backend_name: row.try_get(3).map_err(|_| SharedBuildFailure::Query)?,
        backend_kind: parse_backend_kind(&backend_kind).ok_or(SharedBuildFailure::Query)?,
        backend_execution_id: row.try_get(5).map_err(|_| SharedBuildFailure::Query)?,
        state: match state.as_str() {
            "running" => SharedBuildAttemptState::Running,
            "collecting" => SharedBuildAttemptState::Collecting,
            "succeeded" => SharedBuildAttemptState::Succeeded,
            "failed" => SharedBuildAttemptState::Failed,
            _ => return Err(SharedBuildFailure::Query),
        },
        trace_context,
        created_at: row.try_get(9).map_err(|_| SharedBuildFailure::Query)?,
        started_at: row.try_get(10).map_err(|_| SharedBuildFailure::Query)?,
        collecting_at: row.try_get(11).map_err(|_| SharedBuildFailure::Query)?,
        completed_at: row.try_get(12).map_err(|_| SharedBuildFailure::Query)?,
    })
}

fn decode_shared_build_attempt_outcome(
    row: &Row,
) -> Result<SharedBuildAttemptOutcome, SharedBuildFailure> {
    let result_metadata: String = row.try_get(2).map_err(|_| SharedBuildFailure::Query)?;
    let result_metadata: serde_json::Value =
        serde_json::from_str(&result_metadata).map_err(|_| SharedBuildFailure::Query)?;
    if !result_metadata.is_object() {
        return Err(SharedBuildFailure::Query);
    }
    Ok(SharedBuildAttemptOutcome {
        attempt_id: row.try_get(0).map_err(|_| SharedBuildFailure::Query)?,
        classification: row.try_get(1).map_err(|_| SharedBuildFailure::Query)?,
        result_metadata,
        created_at: row.try_get(3).map_err(|_| SharedBuildFailure::Query)?,
    })
}

#[allow(clippy::too_many_arguments)]
fn complete_shared_build(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    terminal_state: SharedBuildState,
    failure_classification: Option<&str>,
    attempt_id: Option<i64>,
    result_metadata: &serde_json::Value,
    retention: Duration,
) -> Result<SharedBuild, SharedBuildError> {
    validate_shared_build_identity(database, derivation_path)?;
    let result_metadata_text = serde_json::to_string(result_metadata)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?;
    if !result_metadata.is_object()
        || result_metadata_text.len() > 1_048_576
        || retention.is_zero()
        || retention > Duration::from_secs(86_400)
        || failure_classification.is_some_and(|classification| {
            classification.is_empty()
                || classification.len() > MAX_IPC_COMPONENT_BYTES
                || classification.contains('\0')
        })
        || (terminal_state == SharedBuildState::Failed && failure_classification.is_none())
        || (terminal_state == SharedBuildState::Succeeded && failure_classification.is_some())
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    let database = database
        .database()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let hook_delivery_enabled = database.post_build_hooks_enabled();
    let state = match terminal_state {
        SharedBuildState::Succeeded => "succeeded",
        SharedBuildState::Failed => "failed",
        _ => return Err(SharedBuildError(SharedBuildFailure::Configuration)),
    };
    let retention_seconds = f64::from(
        u32::try_from(retention.as_secs())
            .map_err(|_| SharedBuildError(SharedBuildFailure::Configuration))?,
    );
    let mut client =
        connect(&database).map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let mut transaction = client
        .transaction()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Connection))?;
    let current_state = transaction
        .query_opt(
            "SELECT state FROM shared_builds WHERE derivation_path = $1 FOR UPDATE",
            &[&derivation_path],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
        .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?
        .try_get::<_, String>(0)
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    if let Some(attempt_id) = attempt_id {
        transaction
            .query_opt(
                "SELECT 1 FROM shared_build_attempts a
                 JOIN shared_builds b USING (derivation_path)
                 WHERE a.derivation_path = $1 AND a.attempt_id = $2
                   AND a.state IN ('running', 'collecting')
                   AND a.backend_execution_id = b.backend_execution_id",
                &[&derivation_path, &attempt_id],
            )
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
            .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?;
    }
    if (terminal_state == SharedBuildState::Succeeded
        && !matches!(current_state.as_str(), "collecting" | "provisional"))
        || (terminal_state == SharedBuildState::Failed
            && !matches!(
                current_state.as_str(),
                "claimed" | "running" | "collecting" | "provisional"
            ))
    {
        return Err(SharedBuildError(SharedBuildFailure::InvalidState));
    }
    if terminal_state == SharedBuildState::Succeeded {
        let expired: bool = transaction
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM speculative_deadlines d
             JOIN shared_build_attempts a USING (attempt_id)
             WHERE a.derivation_path = $1 AND a.state IN ('running', 'collecting')
               AND d.deadline <= clock_timestamp())",
                &[&derivation_path],
            )
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
            .get(0);
        if expired {
            transaction
                .rollback()
                .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
            return complete_shared_build(
                &database,
                derivation_path,
                SharedBuildState::Failed,
                Some("timeout"),
                attempt_id,
                &serde_json::json!({"stage": "provisional-promotion"}),
                retention,
            );
        }
        let prerequisites = transaction
            .query(
                "SELECT parent.attempt_id, parent.state, parent.derivation_path
                 FROM provisional_prerequisites p
                 JOIN shared_build_attempts child ON child.attempt_id = p.attempt_id
                 JOIN shared_build_attempts parent ON parent.attempt_id = p.prerequisite_attempt_id
                 WHERE child.derivation_path = $1
                   AND child.state IN ('running', 'collecting')
                 ORDER BY parent.attempt_id FOR SHARE OF parent",
                &[&derivation_path],
            )
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
        if let Some(failed) = prerequisites
            .iter()
            .find(|row| row.get::<_, String>(1) == "failed")
        {
            let failed_prerequisite: String = failed.get(2);
            transaction
                .rollback()
                .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
            let build = complete_shared_build(
                &database,
                derivation_path,
                SharedBuildState::Failed,
                Some("dependency-failure"),
                attempt_id,
                &serde_json::json!({"failed_prerequisite": failed_prerequisite}),
                retention,
            )?;
            return Ok(build);
        }
        if prerequisites
            .iter()
            .any(|row| row.get::<_, String>(1) != "succeeded")
        {
            let row = transaction
                .query_one(
                    "UPDATE shared_builds SET state = 'provisional', result_metadata = $2::text::jsonb
                     WHERE derivation_path = $1
                     RETURNING derivation_path, request_digest, state, backend_name, backend_kind,
                               execution_recovery, cancellation, log_recovery,
                               backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                               failure_classification, created_at, started_at, collecting_at,
                               completed_at, expires_at",
                    &[&derivation_path, &result_metadata_text],
                )
                .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
            let build = decode_shared_build(&row).map_err(SharedBuildError)?;
            transaction
                .commit()
                .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
            return Ok(build);
        }
    }
    let row = transaction
        .query_one(
            "UPDATE shared_builds
             SET state = $2,
                 result_metadata = $3::text::jsonb,
                 failure_classification = $4::text,
                 completed_at = transaction_timestamp(),
                 expires_at = transaction_timestamp() + make_interval(secs => $5)
             WHERE derivation_path = $1
             RETURNING derivation_path, request_digest, state, backend_name, backend_kind,
                       execution_recovery, cancellation, log_recovery,
                       backend_execution_id, expected_outputs, build_request::text, result_metadata::text,
                       failure_classification, created_at, started_at, collecting_at,
                       completed_at, expires_at",
            &[
                &derivation_path,
                &state,
                &result_metadata_text,
                &failure_classification,
                &retention_seconds,
            ],
        )
        .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let mut hook_delivery_backlog_full = false;
    if current_state != "claimed" {
        let classification = failure_classification.unwrap_or("succeeded");
        let attempt_id: i64 = transaction
            .query_opt(
                "UPDATE shared_build_attempts
                 SET state = $2, completed_at = transaction_timestamp()
                 WHERE derivation_path = $1 AND state IN ('running', 'collecting')
                 RETURNING attempt_id",
                &[&derivation_path, &state],
            )
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
            .ok_or(SharedBuildError(SharedBuildFailure::InvalidState))?
            .try_get(0)
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
        transaction
            .execute(
                "INSERT INTO shared_build_attempt_outcomes (
                     attempt_id, classification, result_metadata
                 ) VALUES ($1, $2, $3::text::jsonb)",
                &[&attempt_id, &classification, &result_metadata_text],
            )
            .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
        if terminal_state == SharedBuildState::Succeeded
            && result_metadata
                .get("status")
                .and_then(serde_json::Value::as_str)
                == Some("built")
            && result_metadata
                .get("recovered")
                .and_then(serde_json::Value::as_bool)
                != Some(true)
        {
            transaction.execute(
                "INSERT INTO output_producers (store_path, attempt_id, backend_name, backend_kind, location)
                 SELECT unnest(b.expected_outputs), a.attempt_id, a.backend_name, a.backend_kind, a.producer_location
                 FROM shared_build_attempts a JOIN shared_builds b USING (derivation_path)
                 WHERE a.attempt_id = $1 AND a.state = 'succeeded'
                   AND a.backend_kind IN ('local', 'static-ssh', 'nomad')
                   AND a.backend_name = b.backend_name
                   AND a.backend_kind = b.backend_kind
                   AND a.backend_execution_id IS NOT DISTINCT FROM b.backend_execution_id
                 ON CONFLICT (store_path) DO UPDATE SET
                     attempt_id = EXCLUDED.attempt_id, backend_name = EXCLUDED.backend_name,
                     backend_kind = EXCLUDED.backend_kind, location = EXCLUDED.location",
                &[&attempt_id],
            ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
        }
        if terminal_state == SharedBuildState::Succeeded && hook_delivery_enabled {
            let expected_outputs: Vec<String> = row
                .try_get("expected_outputs")
                .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
            let retained_paths = transaction
                .query(
                    "SELECT store_path FROM post_build_hook_roots
                     WHERE attempt_id = $1 AND retained AND released_at IS NULL
                     ORDER BY output_index",
                    &[&attempt_id],
                )
                .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
                .iter()
                .map(|row| row.try_get::<_, String>(0))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
            if retained_paths != expected_outputs {
                return Err(SharedBuildError(SharedBuildFailure::InvalidState));
            }
            transaction
                .query_one("SELECT pg_advisory_xact_lock(741235901)", &[])
                .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
            let pending: i64 = transaction
                .query_one(
                    "SELECT count(*) FROM post_build_hooks_outbox WHERE state = 'pending'",
                    &[],
                )
                .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?
                .get(0);
            if pending >= 1024 {
                transaction
                    .execute(
                        "INSERT INTO post_build_hooks_outbox
                         (attempt_id, output_paths, state, completed_at, last_failure_class)
                     VALUES ($1, $2, 'abandoned', clock_timestamp(), 'backlog-full')",
                        &[&attempt_id, &expected_outputs],
                    )
                    .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
                hook_delivery_backlog_full = true;
            } else {
                transaction
                    .execute(
                        "INSERT INTO post_build_hooks_outbox (attempt_id, output_paths)
                     VALUES ($1, $2) ON CONFLICT (attempt_id) DO NOTHING",
                        &[&attempt_id, &expected_outputs],
                    )
                    .map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
            }
        }
    }
    let speculative = transaction.query_opt(
        "SELECT EXTRACT(EPOCH FROM (max(parent.completed_at) - child.started_at))::double precision,
                min(parent.derivation_path) FILTER (WHERE parent.state = 'failed')
         FROM shared_build_attempts child
         JOIN provisional_prerequisites p ON p.attempt_id = child.attempt_id
         JOIN shared_build_attempts parent ON parent.attempt_id = p.prerequisite_attempt_id
         JOIN shared_builds b ON b.derivation_path = child.derivation_path
         WHERE child.derivation_path = $1 AND child.state = $2
           AND child.completed_at = b.completed_at
         GROUP BY child.attempt_id, child.started_at
         ORDER BY child.attempt_id DESC LIMIT 1",
        &[&derivation_path, &state],
    ).map_err(|_| SharedBuildError(SharedBuildFailure::Query))?;
    let previous_state = match current_state.as_str() {
        "running" => SharedBuildState::Running,
        "collecting" | "provisional" => SharedBuildState::Collecting,
        _ => SharedBuildState::Claimed,
    };
    let build = decode_shared_build(&row).map_err(SharedBuildError)?;
    transaction
        .commit()
        .map_err(|_| SharedBuildError(SharedBuildFailure::Commit))?;
    if let Some(row) = speculative {
        let promoted = terminal_state == SharedBuildState::Succeeded;
        crate::service::metrics::speculative_finished(
            promoted,
            if promoted { row.get(0) } else { None },
        );
        if !promoted {
            let failed_prerequisite: Option<String> = row.get(1);
            tracing::info!(
                event = "shared_build.provisional.discarded",
                derivation_path,
                failed_prerequisite = failed_prerequisite
                    .as_deref()
                    .or_else(|| result_metadata
                        .get("failed_prerequisite")
                        .and_then(serde_json::Value::as_str))
                    .unwrap_or("none"),
                failure_classification,
                "speculative build discarded"
            );
        }
    }
    crate::service::metrics::shared_build_finished(previous_state);
    if hook_delivery_backlog_full {
        crate::service::metrics::hook_delivery_abandoned("backlog-full");
    }
    Ok(build)
}

fn validate_shared_build_identity(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
) -> Result<(), SharedBuildError> {
    if !database.is_configured()
        || derivation_path.is_empty()
        || derivation_path.len() > nix_worker_protocol::MAXIMUM_WORKER_STORE_PATH_BYTES
        || derivation_path.contains('\0')
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_shared_build_claim(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    request_digest: &[u8],
    backend_name: &str,
    backend_kind: BackendKind,
    capabilities: BackendCapabilities,
    backend_execution_id: Option<&str>,
    expected_outputs: &[&str],
) -> Result<(), SharedBuildError> {
    let valid_execution_id = backend_execution_id.is_none_or(|execution_id| {
        !execution_id.is_empty()
            && execution_id.len() <= nix_worker_protocol::MAXIMUM_WORKER_STORE_PATH_BYTES
            && !execution_id.contains('\0')
    });
    let valid_outputs = !expected_outputs.is_empty()
        && expected_outputs.len() <= 64
        && expected_outputs.iter().all(|output| {
            !output.is_empty()
                && output.len() <= nix_worker_protocol::MAXIMUM_WORKER_STORE_PATH_BYTES
                && !output.contains('\0')
        })
        && expected_outputs
            .iter()
            .enumerate()
            .all(|(index, output)| !expected_outputs[..index].contains(output));
    if !database.is_configured()
        || derivation_path.is_empty()
        || derivation_path.len() > nix_worker_protocol::MAXIMUM_WORKER_STORE_PATH_BYTES
        || derivation_path.contains('\0')
        || request_digest.len() != 32
        || backend_name.is_empty()
        || backend_name.len() > MAX_IPC_COMPONENT_BYTES
        || backend_name.contains('\0')
        || capabilities != backend_kind.capabilities()
        || !valid_execution_id
        || (capabilities.execution_recovery() == ExecutionRecovery::Adoptable
            && backend_execution_id.is_none())
        || !valid_outputs
    {
        return Err(SharedBuildError(SharedBuildFailure::Configuration));
    }
    Ok(())
}

fn decode_shared_build(row: &Row) -> Result<SharedBuild, SharedBuildFailure> {
    let derivation_path: String = row.try_get(0).map_err(|_| SharedBuildFailure::Query)?;
    let request_digest: Vec<u8> = row.try_get(1).map_err(|_| SharedBuildFailure::Query)?;
    let state: String = row.try_get(2).map_err(|_| SharedBuildFailure::Query)?;
    let backend_name: String = row.try_get(3).map_err(|_| SharedBuildFailure::Query)?;
    let backend_kind: String = row.try_get(4).map_err(|_| SharedBuildFailure::Query)?;
    let execution_recovery: String = row.try_get(5).map_err(|_| SharedBuildFailure::Query)?;
    let cancellation: String = row.try_get(6).map_err(|_| SharedBuildFailure::Query)?;
    let log_recovery: String = row.try_get(7).map_err(|_| SharedBuildFailure::Query)?;
    let backend_execution_id: Option<String> =
        row.try_get(8).map_err(|_| SharedBuildFailure::Query)?;
    let expected_outputs: Vec<String> = row.try_get(9).map_err(|_| SharedBuildFailure::Query)?;
    let build_request: Option<String> = row.try_get(10).map_err(|_| SharedBuildFailure::Query)?;
    let result_metadata: Option<String> = row.try_get(11).map_err(|_| SharedBuildFailure::Query)?;
    let failure_classification: Option<String> =
        row.try_get(12).map_err(|_| SharedBuildFailure::Query)?;
    let created_at: SystemTime = row.try_get(13).map_err(|_| SharedBuildFailure::Query)?;
    let started_at: Option<SystemTime> = row.try_get(14).map_err(|_| SharedBuildFailure::Query)?;
    let collecting_at: Option<SystemTime> =
        row.try_get(15).map_err(|_| SharedBuildFailure::Query)?;
    let completed_at: Option<SystemTime> =
        row.try_get(16).map_err(|_| SharedBuildFailure::Query)?;
    let expires_at: Option<SystemTime> = row.try_get(17).map_err(|_| SharedBuildFailure::Query)?;
    let request_digest: [u8; 32] = request_digest
        .try_into()
        .map_err(|_| SharedBuildFailure::Query)?;
    let backend_kind = parse_backend_kind(&backend_kind).ok_or(SharedBuildFailure::Query)?;
    let capabilities = BackendCapabilities::new(
        parse_execution_recovery(&execution_recovery).ok_or(SharedBuildFailure::Query)?,
        parse_cancellation(&cancellation).ok_or(SharedBuildFailure::Query)?,
        parse_log_recovery(&log_recovery).ok_or(SharedBuildFailure::Query)?,
    );
    validate_shared_build_claim(
        "validated",
        &derivation_path,
        &request_digest,
        &backend_name,
        backend_kind,
        capabilities,
        backend_execution_id.as_deref(),
        &expected_outputs
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    )
    .map_err(|_| SharedBuildFailure::Query)?;
    let state = match state.as_str() {
        "claimed" => SharedBuildState::Claimed,
        "running" => SharedBuildState::Running,
        "collecting" => SharedBuildState::Collecting,
        "provisional" => SharedBuildState::Provisional,
        "succeeded" => SharedBuildState::Succeeded,
        "failed" => SharedBuildState::Failed,
        _ => return Err(SharedBuildFailure::Query),
    };
    let build_request: Option<crate::build::BuildRequest> = build_request
        .map(|request| serde_json::from_str(&request).map_err(|_| SharedBuildFailure::Query))
        .transpose()?;
    if build_request.as_ref().is_some_and(|request| {
        request.validate_for_execution().is_err()
            || request.derivation_path() != derivation_path.as_bytes()
            || request.shared_build_digest() != request_digest
            || request
                .expected_outputs()
                .iter()
                .map(|(_, path)| path.as_slice())
                .ne(expected_outputs.iter().map(|path| path.as_bytes()))
    }) {
        return Err(SharedBuildFailure::Query);
    }
    let result_metadata: Option<serde_json::Value> = result_metadata
        .map(|metadata| serde_json::from_str(&metadata).map_err(|_| SharedBuildFailure::Query))
        .transpose()?;
    if result_metadata
        .as_ref()
        .is_some_and(|metadata| !metadata.is_object())
        || failure_classification
            .as_ref()
            .is_some_and(|classification| {
                classification.is_empty() || classification.len() > MAX_IPC_COMPONENT_BYTES
            })
        || (state == SharedBuildState::Succeeded
            && (result_metadata.is_none() || failure_classification.is_some()))
        || (state == SharedBuildState::Failed
            && (result_metadata.is_none() || failure_classification.is_none()))
        || (state == SharedBuildState::Provisional
            && (result_metadata.is_none()
                || failure_classification.is_some()
                || completed_at.is_some()
                || expires_at.is_some()))
        || (!matches!(
            state,
            SharedBuildState::Succeeded | SharedBuildState::Failed | SharedBuildState::Provisional
        ) && (result_metadata.is_some()
            || failure_classification.is_some()
            || completed_at.is_some()
            || expires_at.is_some()))
    {
        return Err(SharedBuildFailure::Query);
    }
    Ok(SharedBuild {
        derivation_path,
        request_digest,
        state,
        backend_name,
        backend_kind,
        capabilities,
        backend_execution_id,
        expected_outputs,
        build_request,
        result_metadata,
        failure_classification,
        created_at,
        started_at,
        collecting_at,
        completed_at,
        expires_at,
    })
}

fn backend_kind_name(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Local => "local",
        BackendKind::StaticSsh => "static-ssh",
        BackendKind::Nomad => "nomad",
    }
}

fn parse_backend_kind(value: &str) -> Option<BackendKind> {
    match value {
        "local" => Some(BackendKind::Local),
        "static-ssh" => Some(BackendKind::StaticSsh),
        "nomad" => Some(BackendKind::Nomad),
        _ => None,
    }
}

fn execution_recovery_name(capability: ExecutionRecovery) -> &'static str {
    match capability {
        ExecutionRecovery::OutputOnly => "output-only",
        ExecutionRecovery::Adoptable => "adoptable",
    }
}

fn parse_execution_recovery(value: &str) -> Option<ExecutionRecovery> {
    match value {
        "output-only" => Some(ExecutionRecovery::OutputOnly),
        "adoptable" => Some(ExecutionRecovery::Adoptable),
        _ => None,
    }
}

fn cancellation_name(capability: CancellationCapability) -> &'static str {
    match capability {
        CancellationCapability::ConnectionBound => "connection-bound",
        CancellationCapability::Explicit => "explicit",
    }
}

fn parse_cancellation(value: &str) -> Option<CancellationCapability> {
    match value {
        "connection-bound" => Some(CancellationCapability::ConnectionBound),
        "explicit" => Some(CancellationCapability::Explicit),
        _ => None,
    }
}

fn log_recovery_name(capability: LogRecovery) -> &'static str {
    match capability {
        LogRecovery::LiveOnly => "live-only",
        LogRecovery::Replayable => "replayable",
    }
}

fn parse_log_recovery(value: &str) -> Option<LogRecovery> {
    match value {
        "live-only" => Some(LogRecovery::LiveOnly),
        "replayable" => Some(LogRecovery::Replayable),
        _ => None,
    }
}

/// Bind execution policy once to an exact running attempt before backend submission.
pub fn set_attempt_output_substitution(
    database: &(impl DatabaseSource + ?Sized),
    attempt_id: i64,
    policy: crate::service::config::OutputSubstitution,
) -> std::io::Result<()> {
    let mut client = connect(database).map_err(std::io::Error::other)?;
    let changed = client.execute(
        "UPDATE shared_build_attempts SET output_substitution=COALESCE(output_substitution,$2) WHERE attempt_id=$1 AND state='running' AND (output_substitution IS NULL OR output_substitution=$2) AND attempt_id=(SELECT max(a.attempt_id) FROM shared_build_attempts a WHERE a.derivation_path=shared_build_attempts.derivation_path)",
        &[&attempt_id, &policy.as_str()],
    ).map_err(std::io::Error::other)?;
    if changed != 1 {
        return Err(std::io::Error::other(
            "attempt output policy is unavailable or already bound",
        ));
    }
    Ok(())
}

pub fn read_attempt_output_substitution(
    database: &(impl DatabaseSource + ?Sized),
    attempt_id: i64,
) -> std::io::Result<crate::service::config::OutputSubstitution> {
    let value: Option<String> = connect(database)
        .map_err(std::io::Error::other)?
        .query_one(
            "SELECT output_substitution FROM shared_build_attempts WHERE attempt_id=$1",
            &[&attempt_id],
        )
        .map_err(std::io::Error::other)?
        .get(0);
    match value.as_deref() {
        Some("force_on") => Ok(crate::service::config::OutputSubstitution::ForceOn),
        Some("passthru") => Ok(crate::service::config::OutputSubstitution::Passthru),
        Some("force_off") => Ok(crate::service::config::OutputSubstitution::ForceOff),
        _ => Err(std::io::Error::other(
            "attempt output policy is unavailable",
        )),
    }
}

/// Auxiliary byte-exact history metadata, write-once for the current durable identity.
pub fn retain_original_derivation(
    database: &(impl DatabaseSource + ?Sized),
    derivation_path: &str,
    request_digest: &[u8],
    bytes: &[u8],
) -> std::io::Result<()> {
    if request_digest.len() != 32 || bytes.len() > 16 * 1024 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "original derivation capture exceeds bound",
        ));
    }
    connect(database).map_err(std::io::Error::other)?.execute(
        "UPDATE shared_builds SET original_derivation=$3 WHERE derivation_path=$1 AND request_digest=$2 AND original_derivation IS NULL",
        &[&derivation_path, &request_digest, &bytes],
    ).map_err(std::io::Error::other)?;
    Ok(())
}

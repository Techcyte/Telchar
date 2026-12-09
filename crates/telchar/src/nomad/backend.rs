//! Renders, submits, monitors, adopts, and cancels exact deterministic Nomad batch jobs.

#[cfg(test)]
mod submission_tests;
#[cfg(test)]
mod tests;

use std::fs;
use std::io::{self, Read};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Certificate, Identity};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::backend::{BuildExecution, BuildResult, BuildStatus, OutputTrust};
use crate::service::config::{
    NomadBackendConfig, NomadConstraint, NomadResources, NomadTransferAuthentication,
};

const MAXIMUM_NOMAD_RESPONSE_BYTES: u64 = 1024 * 1024;
const NOMAD_SUBMISSION_RECOVERY_WINDOW: Duration = Duration::from_secs(15);
const NOMAD_SUBMISSION_CALL_TIMEOUT: Duration = Duration::from_secs(2);
const NOMAD_RETRY_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_millis(100);
const NOMAD_RETRY_MAXIMUM_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

fn nomad_failure_diagnostic(diagnostic: &str) -> Option<&'static str> {
    match diagnostic {
        "Nomad transfer setup timed out" => Some("Nomad transfer setup timed out"),
        "Nomad output collection timed out" => Some("Nomad output collection timed out"),
        "Nomad connection lifetime exceeded" => Some("Nomad connection lifetime exceeded"),
        "Nomad WebSocket read failed" => Some("Nomad WebSocket read failed"),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn log_dispatched_build(
    derivation_path: &str,
    job_id: &str,
    evaluation_id: &str,
    backend: &str,
    namespace: &str,
    attempt_ordinal: usize,
    resource_profile: &str,
    system: &str,
    required_features: &[String],
) {
    tracing::info!(
        event = "nomad.build.dispatched",
        derivation_path,
        job_id,
        evaluation_id,
        backend,
        namespace,
        attempt_ordinal,
        resource_profile,
        system,
        required_features = ?required_features,
        "Nomad build dispatched"
    );
}

#[allow(clippy::too_many_arguments)]
fn log_placed_build(
    derivation_path: &str,
    submission: &NomadSubmission,
    allocation: &NomadAllocation,
    backend: &str,
    namespace: &str,
    attempt_ordinal: usize,
) {
    tracing::info!(
        event = "nomad.build.placed",
        derivation_path,
        job_id = submission.job_id(),
        evaluation_id = submission.evaluation_id(),
        allocation_id = allocation.id,
        node_name = allocation.node_name.as_deref().unwrap_or("unavailable"),
        backend,
        namespace,
        attempt_ordinal,
        "Nomad build placed"
    );
}

struct StatusPoll {
    next: Instant,
    interval: std::time::Duration,
}

impl StatusPoll {
    fn new(now: Instant, interval: std::time::Duration) -> Self {
        Self {
            next: now,
            interval,
        }
    }

    fn due(&self, now: Instant) -> bool {
        now >= self.next
    }

    fn completed(&mut self, now: Instant) {
        self.next = now + self.interval;
    }

    fn wait(&self, now: Instant, deadline: Instant) -> std::time::Duration {
        self.next.min(deadline).saturating_duration_since(now)
    }
}

pub struct NomadClient {
    config: NomadBackendConfig,
    client: Client,
    diagnostic_secrets: std::sync::Arc<[String]>,
    request_deadline: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NomadExecutionState {
    Pending,
    Placed,
    Succeeded,
    Failed,
    Missing,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct NomadExecutionStatus {
    cleanup_complete: bool,
    stopped: bool,
    lost: bool,
    state: NomadExecutionState,
    allocations: Vec<NomadAllocation>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct NomadAllocation {
    id: String,
    node_name: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NomadSubmission {
    job_id: String,
    evaluation_id: String,
}

impl NomadSubmission {
    pub fn job_id(&self) -> &str {
        &self.job_id
    }

    pub fn evaluation_id(&self) -> &str {
        &self.evaluation_id
    }
}

#[derive(Deserialize)]
struct SubmissionResponse {
    #[serde(rename = "EvalID")]
    eval_id: String,
}

#[derive(Deserialize)]
struct JobResponse {
    #[serde(rename = "Stop", default)]
    stopped: bool,
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "Namespace")]
    namespace: String,
    #[serde(rename = "Type")]
    job_type: String,
    #[serde(rename = "Version", default)]
    version: u64,
    #[serde(rename = "Meta")]
    meta: std::collections::HashMap<String, String>,
}

#[derive(Deserialize)]
struct AllocationResponse {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "NodeName", default)]
    node_name: String,
    #[serde(rename = "JobVersion", default)]
    job_version: u64,
    #[serde(rename = "ClientStatus")]
    client_status: String,
}

#[derive(Deserialize)]
struct ExactAllocationResponse {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "Namespace")]
    namespace: String,
    #[serde(rename = "JobID")]
    job_id: String,
    #[serde(rename = "TaskGroup")]
    task_group: String,
    #[serde(rename = "NodeID", default)]
    node_id: String,
    #[serde(rename = "ClientStatus")]
    client_status: String,
    #[serde(rename = "TaskStates", default)]
    task_states: std::collections::HashMap<String, AllocationTaskState>,
}

#[derive(Deserialize)]
struct AllocationTaskState {
    #[serde(rename = "State")]
    state: String,
}

impl NomadClient {
    pub fn new(config: NomadBackendConfig) -> io::Result<Self> {
        let mut headers = HeaderMap::new();
        let mut diagnostic_secrets = Vec::new();
        if let Ok(endpoint) = reqwest::Url::parse(config.endpoint()) {
            super::diagnostics::collect_endpoint_secrets(&endpoint, &mut diagnostic_secrets);
        }
        if let Some(path) = config.token_file() {
            let token = fs::read_to_string(path).map_err(|error| {
                super::diagnostics::failure("Nomad client configuration failed", error)
            })?;
            let token = token.trim();
            if token.is_empty() {
                return Err(io::Error::other("Nomad client configuration failed"));
            }
            diagnostic_secrets.push(token.to_owned());
            headers.insert(
                "X-Nomad-Token",
                HeaderValue::from_str(token).map_err(|error| {
                    super::diagnostics::failure("Nomad client configuration failed", error)
                })?,
            );
        }
        let mut builder = Client::builder()
            .default_headers(headers)
            .timeout(config.runtime_limit());
        if let Some(path) = config.ca_certificate_file() {
            let pem = fs::read(path).map_err(|error| {
                super::diagnostics::failure("Nomad client configuration failed", error)
            })?;
            let certificates = Certificate::from_pem_bundle(&pem).map_err(|error| {
                super::diagnostics::failure("Nomad client configuration failed", error)
            })?;
            if certificates.is_empty() {
                return Err(io::Error::other("Nomad client configuration failed"));
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        if let (Some(certificate_path), Some(key_path)) =
            (config.client_certificate_file(), config.client_key_file())
        {
            let mut pem = fs::read(certificate_path).map_err(|error| {
                super::diagnostics::failure("Nomad client configuration failed", error)
            })?;
            pem.extend_from_slice(&fs::read(key_path).map_err(|error| {
                super::diagnostics::failure("Nomad client configuration failed", error)
            })?);
            builder = builder.identity(Identity::from_pem(&pem).map_err(|error| {
                super::diagnostics::failure("Nomad client configuration failed", error)
            })?);
        }
        let client = builder.build().map_err(|error| {
            super::diagnostics::failure("Nomad client configuration failed", error)
        })?;
        Ok(Self {
            config,
            client,
            diagnostic_secrets: diagnostic_secrets.into(),
            request_deadline: None,
        })
    }

    pub fn verify_allocation(
        &self,
        allocation_id: &str,
        job_id: &str,
        task: &str,
    ) -> io::Result<Option<String>> {
        if !valid_nomad_identity(allocation_id) {
            return Err(io::Error::other(format!(
                "Nomad allocation verification failed: invalid allocation ID {allocation_id:?}"
            )));
        }
        if !valid_nomad_identity(job_id) {
            return Err(io::Error::other(format!(
                "Nomad allocation verification failed: invalid job ID {job_id:?}"
            )));
        }
        if !valid_nomad_identity(task) {
            return Err(io::Error::other(format!(
                "Nomad allocation verification failed: invalid task {task:?}"
            )));
        }
        let response = self
            .client
            .get(format!(
                "{}/v1/allocation/{allocation_id}",
                self.config.endpoint()
            ))
            .query(&[("namespace", self.config.namespace())])
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(|error| {
                super::diagnostics::failure("Nomad allocation verification failed", error)
            })?;
        let bytes = bounded_response(response, "Nomad allocation verification failed")?;
        let allocation: ExactAllocationResponse =
            serde_json::from_slice(&bytes).map_err(|error| {
                super::diagnostics::failure("Nomad allocation response decoding failed", error)
            })?;
        if allocation.id != allocation_id {
            return Err(io::Error::other("Nomad allocation ID verification failed"));
        }
        if allocation.namespace != self.config.namespace() {
            return Err(io::Error::other(
                "Nomad allocation namespace verification failed",
            ));
        }
        if allocation.job_id != job_id {
            return Err(io::Error::other("Nomad allocation job verification failed"));
        }
        if allocation.task_group != "build" {
            return Err(io::Error::other(
                "Nomad allocation task group verification failed",
            ));
        }
        if !matches!(allocation.client_status.as_str(), "pending" | "running") {
            return Err(io::Error::other(
                "Nomad allocation status verification failed",
            ));
        }
        let node_id = (!allocation.node_id.is_empty() && valid_nomad_identity(&allocation.node_id))
            .then_some(allocation.node_id);
        if allocation.task_states.is_empty() {
            return Ok(node_id);
        }
        let task_state = allocation
            .task_states
            .get(task)
            .ok_or_else(|| io::Error::other("Nomad allocation task verification failed"))?;
        tracing::debug!(
            event = "nomad.allocation.verified",
            task_state = task_state.state,
            "Nomad allocation verified"
        );
        Ok(node_id)
    }

    fn request_timeout(&self) -> io::Result<std::time::Duration> {
        match self.request_deadline {
            Some(deadline) => deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::TimedOut, "Nomad request deadline expired")
                }),
            None => Ok(self.config.runtime_limit()),
        }
    }

    pub fn execution_cleanup_complete(&self, job_id: &str) -> io::Result<bool> {
        self.execution_cleanup_before(job_id, Instant::now() + self.config.cleanup_timeout())
    }

    pub(crate) fn execution_cleanup_before(
        &self,
        job_id: &str,
        deadline: Instant,
    ) -> io::Result<bool> {
        let cleanup = Self {
            config: self.config.clone(),
            client: self.client.clone(),
            diagnostic_secrets: self.diagnostic_secrets.clone(),
            request_deadline: Some(deadline.min(Instant::now() + self.config.cleanup_timeout())),
        };
        let status = cleanup.execution_status(job_id)?;
        if !status.cleanup_complete && !status.stopped {
            cleanup.stop_with_deadline(job_id)?;
        }
        Ok(status.cleanup_complete)
    }

    fn await_execution_cleanup(&self, job_id: &str, deadline: Instant) -> io::Result<()> {
        loop {
            if self.execution_cleanup_before(job_id, deadline)? {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Nomad execution cleanup unconfirmed; retry withheld",
                ));
            }
            std::thread::sleep(Duration::from_millis(50).min(remaining));
        }
    }

    pub fn status(&self, job_id: &str) -> io::Result<NomadExecutionState> {
        Self {
            config: self.config.clone(),
            client: self.client.clone(),
            diagnostic_secrets: self.diagnostic_secrets.clone(),
            request_deadline: Some(Instant::now() + self.config.cleanup_timeout()),
        }
        .execution_status(job_id)
        .map(|status| status.state)
    }

    fn execution_status(&self, job_id: &str) -> io::Result<NomadExecutionStatus> {
        let started = Instant::now();
        let span = tracing::info_span!(
            "nomad.api.request",
            operation = "status",
            job_id,
            backend = self.config.target().name(),
            namespace = self.config.namespace()
        );
        let _entered = span.enter();
        tracing::trace!(
            event = "nomad.api.request.started",
            operation = "status",
            backend_name = self.config.target().name(),
            "Nomad API request started"
        );
        if job_id.is_empty() || job_id.len() > 256 {
            return Err(io::Error::other("Nomad job monitoring failed"));
        }
        let response = self
            .client
            .get(format!("{}/v1/job/{job_id}", self.config.endpoint()))
            .timeout(self.request_timeout()?)
            .query(&[("namespace", self.config.namespace())])
            .send()
            .map_err(|error| super::diagnostics::failure("Nomad job monitoring failed", error))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            tracing::trace!(
                event = "nomad.api.request.completed",
                operation = "status",
                backend_name = self.config.target().name(),
                result = "missing",
                duration_ms = started.elapsed().as_millis(),
                "Nomad API request completed"
            );
            return Ok(NomadExecutionStatus {
                cleanup_complete: true,
                stopped: true,
                lost: false,
                state: NomadExecutionState::Missing,
                allocations: Vec::new(),
            });
        }
        let job: JobResponse = bounded_json(
            response.error_for_status().map_err(|error| {
                super::diagnostics::failure("Nomad job monitoring failed", error)
            })?,
            "Nomad job monitoring failed",
        )?;
        if job.id != job_id
            || job.namespace != self.config.namespace()
            || job.job_type != "batch"
            || job.meta.get("telchar_backend").map(String::as_str)
                != Some(self.config.target().name())
            || job.meta.get("telchar_system").map(String::as_str)
                != Some(self.config.target().system())
        {
            return Err(io::Error::other(format!(
                "Nomad job identity mismatch: expected id={job_id:?} namespace={:?} type=batch backend={:?} system={:?}; received id={:?} namespace={:?} type={:?} backend={:?} system={:?}",
                self.config.namespace(),
                self.config.target().name(),
                self.config.target().system(),
                job.id,
                job.namespace,
                job.job_type,
                job.meta.get("telchar_backend"),
                job.meta.get("telchar_system")
            )));
        }
        let allocations: Vec<AllocationResponse> = bounded_json(
            self.client
                .get(format!(
                    "{}/v1/job/{job_id}/allocations",
                    self.config.endpoint()
                ))
                .timeout(self.request_timeout()?)
                .query(&[("namespace", self.config.namespace())])
                .send()
                .and_then(reqwest::blocking::Response::error_for_status)
                .map_err(|error| {
                    super::diagnostics::failure("Nomad job monitoring failed", error)
                })?,
            "Nomad job monitoring failed",
        )?;
        let cleanup_complete = job.stopped
            && allocations.iter().all(|allocation| {
                matches!(
                    allocation.client_status.as_str(),
                    "complete" | "failed" | "lost"
                )
            });
        let current_allocations = allocations
            .iter()
            .filter(|allocation| allocation.job_version == job.version)
            .collect::<Vec<_>>();
        // Stopping increments the job version without creating new allocations.
        // A stopped job cannot prove build success, even when a killed allocation
        // reports complete. Recovery still checks validated gateway outputs first.
        let state = if job.stopped {
            NomadExecutionState::Failed
        } else if current_allocations.is_empty() {
            NomadExecutionState::Pending
        } else if current_allocations
            .iter()
            .any(|allocation| matches!(allocation.client_status.as_str(), "failed" | "lost"))
        {
            NomadExecutionState::Failed
        } else if current_allocations
            .iter()
            .all(|allocation| allocation.client_status == "complete")
        {
            NomadExecutionState::Succeeded
        } else {
            NomadExecutionState::Placed
        };
        let lost = current_allocations
            .iter()
            .any(|allocation| allocation.client_status == "lost");
        let allocations = current_allocations
            .into_iter()
            .map(|allocation| NomadAllocation {
                id: allocation.id.clone(),
                node_name: (!allocation.node_name.is_empty()).then(|| allocation.node_name.clone()),
            })
            .collect::<Vec<_>>();
        tracing::debug!(
            event = "nomad.api.request.completed",
            operation = "status",
            job_id,
            namespace = self.config.namespace(),
            backend_name = self.config.target().name(),
            result = ?state,
            allocation_count = allocations.len(),
            duration_ms = started.elapsed().as_millis(),
            "Nomad API request completed"
        );
        Ok(NomadExecutionStatus {
            cleanup_complete,
            stopped: job.stopped,
            lost,
            state,
            allocations,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &self,
        database: &(impl crate::persistence::DatabaseSource + ?Sized),
        execution: &BuildExecution<'_>,
        shared_build_key: &[u8],
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        shared_builds: &crate::shared_build::SharedBuildRegistry,
        live_log_queue_bytes: usize,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<BuildResult> {
        if !shared_builds.callback_available() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Nomad callback listener unavailable",
            ));
        }
        let profile = self
            .config
            .select_resource_profile(execution.build().required_system_features())
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Nomad resource profile selection is ambiguous",
                )
            })?;
        let started = Instant::now();
        let deadline = started.checked_add(execution.timeout()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::TimedOut, "Nomad job execution timed out")
        })?;
        let bounded = Self {
            config: self.config.clone(),
            client: self.client.clone(),
            diagnostic_secrets: self.diagnostic_secrets.clone(),
            request_deadline: Some(deadline),
        };
        let shared_build_key_text = std::str::from_utf8(shared_build_key)
            .map_err(|_| io::Error::other("Nomad shared build key is invalid"))?;
        let derivation_path = std::str::from_utf8(execution.build().derivation_path())
            .map_err(|_| io::Error::other("Nomad derivation path is invalid"))?;
        let mut live_logs = shared_builds
            .subscribe_logs(shared_build_key_text, live_log_queue_bytes)
            .ok_or_else(|| io::Error::other("Nomad shared build live logs are unavailable"))?;
        let attempt = crate::persistence::read_shared_build_attempt(database, derivation_path)
            .map_err(|error| {
                super::diagnostics::failure("Nomad shared build attempt is unavailable", error)
            })?
            .ok_or_else(|| io::Error::other("Nomad shared build attempt is unavailable"))?;
        let mut attempt_ordinal = usize::try_from(attempt.ordinal)
            .map_err(|_| io::Error::other("Nomad shared build attempt ordinal is invalid"))?;
        let execution_id =
            deterministic_job_name_for_attempt(&self.config, shared_build_key, attempt_ordinal)?;
        if attempt.backend_execution_id.as_deref() != Some(execution_id.as_str()) {
            crate::persistence::reassign_running_shared_build(
                database,
                derivation_path,
                self.config.target().name(),
                crate::backend::BackendKind::Nomad,
                crate::backend::BackendKind::Nomad.capabilities(),
                Some(&execution_id),
            )
            .map_err(|error| {
                super::diagnostics::failure(
                    "Nomad shared build execution identity could not be assigned",
                    error,
                )
            })?;
        }
        crate::persistence::set_attempt_output_substitution(
            database,
            attempt.attempt_id,
            execution.output_substitution(),
        )?;
        let mut attempt_count = 1_usize;
        let result = loop {
            let active_attempt =
                crate::persistence::read_shared_build_attempt(database, derivation_path)
                    .map_err(io::Error::other)?
                    .ok_or_else(|| io::Error::other("Nomad attempt unavailable"))?;
            crate::persistence::set_attempt_output_substitution(
                database,
                active_attempt.attempt_id,
                execution.output_substitution(),
            )?;
            if !shared_builds.callback_available() {
                break Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Nomad callback listener unavailable",
                ));
            }
            let result = bounded.execute_attempt(
                database,
                execution,
                shared_build_key,
                attempt_ordinal,
                deadline,
                &profile,
                logs,
                &mut live_logs,
                shared_builds,
                cancelled,
            );
            if let Err(NomadAttemptFailure::Retryable(error) | NomadAttemptFailure::Terminal(error)) =
                &result
                && !is_placement_withdrawn(error)
            {
                tracing::warn!(
                    event = "nomad.attempt.failed",
                    derivation_path,
                    backend = self.config.target().name(),
                    namespace = self.config.namespace(),
                    attempt_ordinal,
                    error = %error,
                    error_chain = ?error,
                    "Nomad execution attempt failed"
                );
            }
            match result {
                Ok(result) => break Ok(result),
                Err(NomadAttemptFailure::Terminal(error)) => break Err(error),
                Err(NomadAttemptFailure::Retryable(error))
                    if attempt_count <= self.config.max_retries() =>
                {
                    let next_ordinal = attempt_ordinal + 1;
                    let current_execution_id = deterministic_job_name_for_attempt(
                        &self.config,
                        shared_build_key,
                        attempt_ordinal,
                    )?;
                    let next_execution_id = deterministic_job_name_for_attempt(
                        &self.config,
                        shared_build_key,
                        next_ordinal,
                    )?;
                    crate::persistence::retry_shared_build(
                        database,
                        derivation_path,
                        &current_execution_id,
                        &next_execution_id,
                        "nomad-infrastructure-lost",
                        &serde_json::json!({"reason": error.to_string()}),
                    )
                    .map_err(|error| {
                        super::diagnostics::failure("Nomad shared build retry failed", error)
                    })?;
                    let delay = retry_delay(attempt_count);
                    tracing::warn!(
                        event = "nomad.execution.retrying",
                        derivation_path,
                        backend = self.config.target().name(),
                        namespace = self.config.namespace(),
                        job_id = current_execution_id,
                        next_job_id = next_execution_id,
                        attempt_ordinal,
                        next_attempt_ordinal = next_ordinal,
                        delay_ms = delay.as_millis(),
                        error = %error,
                        error_chain = ?error,
                        "Retrying Nomad execution after control-plane failure"
                    );
                    wait_for_retry(delay, deadline, cancelled)?;
                    attempt_ordinal = next_ordinal;
                    attempt_count += 1;
                }
                Err(NomadAttemptFailure::Retryable(error)) => break Err(error),
            }
        };
        for chunk in live_logs.drain() {
            logs(&chunk)?;
        }
        if let Err(error) = &result
            && !is_placement_withdrawn(error)
        {
            tracing::error!(
                event = "nomad.execution.failed",
                derivation_path,
                backend = self.config.target().name(),
                namespace = self.config.namespace(),
                attempt_count,
                error = %error,
                error_chain = ?error,
                "Nomad execution failed"
            );
        }
        let result_name = execution_outcome(&result);
        crate::service::metrics::nomad_execution_finished(
            self.config.target().name(),
            started.elapsed(),
            result_name,
        );
        tracing::info!(
            event = "nomad.execution.completed",
            derivation_path,
            backend = self.config.target().name(),
            namespace = self.config.namespace(),
            result = result_name,
            attempt_count,
            duration_ms = started.elapsed().as_millis(),
            "Nomad execution completed"
        );
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_attempt(
        &self,
        database: &(impl crate::persistence::DatabaseSource + ?Sized),
        execution: &BuildExecution<'_>,
        shared_build_key: &[u8],
        attempt_ordinal: usize,
        deadline: Instant,
        profile: &crate::service::config::SelectedNomadResourceProfile<'_>,
        logs: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        live_logs: &mut crate::shared_build::SharedBuildLogReceiver,
        shared_builds: &crate::shared_build::SharedBuildRegistry,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> Result<BuildResult, NomadAttemptFailure> {
        if Instant::now() >= deadline {
            return Err(NomadAttemptFailure::Terminal(io::Error::new(
                io::ErrorKind::TimedOut,
                "Nomad job execution timed out",
            )));
        }
        let submission_started = Instant::now();
        let execution_id =
            deterministic_job_name_for_attempt(&self.config, shared_build_key, attempt_ordinal)
                .map_err(NomadAttemptFailure::Terminal)?;
        if execution.trace_context().trace_id().is_some() {
            crate::persistence::record_shared_build_attempt_trace_context(
                database,
                std::str::from_utf8(execution.build().derivation_path()).map_err(|_| {
                    NomadAttemptFailure::Terminal(io::Error::other(
                        "Nomad derivation path is invalid",
                    ))
                })?,
                &execution_id,
                execution.trace_context(),
            )
            .map_err(|error| {
                NomadAttemptFailure::Terminal(super::diagnostics::failure(
                    "Nomad shared build trace context could not be recorded",
                    error,
                ))
            })?;
        }
        let derivation_path =
            std::str::from_utf8(execution.build().derivation_path()).map_err(|_| {
                NomadAttemptFailure::Terminal(io::Error::other("Nomad derivation path is invalid"))
            })?;
        let obligation = crate::persistence::retain_nomad_execution_obligation(
            database,
            derivation_path,
            &execution_id,
        )
        .map_err(|error| {
            NomadAttemptFailure::Terminal(super::diagnostics::failure(
                "Nomad execution obligation could not be retained",
                error,
            ))
        })?;
        shared_builds
            .retain_input_closure(execution, &execution_id, obligation)
            .map_err(NomadAttemptFailure::Terminal)?;
        let rendered_job =
            render_job_for_execution(&self.config, execution, shared_build_key, attempt_ordinal)
                .map_err(NomadAttemptFailure::Terminal)?;
        let submitted_priority = rendered_job["Job"]["Priority"]
            .as_u64()
            .unwrap_or(u64::from(profile.priority().default()))
            as u8;
        let authority = database
            .database()
            .map_err(|error| NomadAttemptFailure::Terminal(io::Error::other(error)))?;
        let submission = self
            .submit_rendered_job_with_recovery(
                shared_build_key,
                attempt_ordinal,
                execution.trace_context(),
                rendered_job,
                deadline.min(
                    submission_started + self.config.transfer_limits().authentication_lifetime(),
                ),
                &mut || {
                    if cancelled()? {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "Nomad job execution cancelled",
                        ));
                    }
                    authority.check_ownership()
                },
            )
            .map_err(NomadAttemptFailure::Terminal);
        crate::service::metrics::nomad_submission_finished(
            self.config.target().name(),
            profile.name(),
            submitted_priority,
            submission_started.elapsed(),
            if submission.is_ok() {
                "succeeded"
            } else {
                "failed"
            },
        );
        let submission = submission?;
        let derivation_path =
            std::str::from_utf8(execution.build().derivation_path()).map_err(|_| {
                NomadAttemptFailure::Terminal(io::Error::other("Nomad derivation path is invalid"))
            })?;
        log_dispatched_build(
            derivation_path,
            submission.job_id(),
            submission.evaluation_id(),
            self.config.target().name(),
            self.config.namespace(),
            attempt_ordinal,
            profile.name(),
            execution.build().system(),
            execution.build().required_system_features(),
        );
        crate::service::metrics::nomad_pending_changed(self.config.target().name(), 1);
        let attempt_started = Instant::now();
        let result = (|| {
            let mut placement_recorded = false;
            let poll_interval = if execution.required_node().is_some() {
                self.config.poll_interval().min(Duration::from_secs(1))
            } else {
                self.config.poll_interval()
            };
            let mut status_poll = StatusPoll::new(Instant::now(), poll_interval);
            loop {
                for chunk in live_logs.drain() {
                    logs(&chunk).map_err(NomadAttemptFailure::Terminal)?;
                }
                if cancelled().map_err(NomadAttemptFailure::Terminal)? {
                    self.stop(submission.job_id())
                        .map_err(NomadAttemptFailure::Terminal)?;
                    return Err(NomadAttemptFailure::Terminal(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Nomad job execution cancelled",
                    )));
                }
                if Instant::now() >= deadline {
                    self.stop(submission.job_id())
                        .map_err(NomadAttemptFailure::Terminal)?;
                    return Err(NomadAttemptFailure::Terminal(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Nomad job execution timed out",
                    )));
                }
                let build = crate::persistence::read_shared_build(
                    database,
                    std::str::from_utf8(execution.build().derivation_path()).map_err(|_| {
                        NomadAttemptFailure::Terminal(io::Error::other(
                            "Nomad derivation path is invalid",
                        ))
                    })?,
                )
                .map_err(|error| {
                    NomadAttemptFailure::Terminal(super::diagnostics::failure(
                        "Nomad shared build state is unavailable",
                        error,
                    ))
                })?
                .ok_or_else(|| {
                    NomadAttemptFailure::Terminal(io::Error::other(
                        "Nomad shared build is unavailable",
                    ))
                })?;
                if matches!(
                    build.state,
                    crate::persistence::SharedBuildState::Succeeded
                        | crate::persistence::SharedBuildState::Failed
                ) {
                    for chunk in live_logs.drain() {
                        logs(&chunk).map_err(NomadAttemptFailure::Terminal)?;
                    }
                    let cleanup_deadline =
                        deadline.min(Instant::now() + self.config.cleanup_timeout());
                    match self.await_execution_cleanup(submission.job_id(), cleanup_deadline) {
                        Ok(()) => {
                            crate::persistence::resolve_nomad_execution_obligation(
                                database, obligation,
                            )
                            .map_err(|error| {
                                NomadAttemptFailure::Terminal(super::diagnostics::failure(
                                    "Nomad execution obligation could not be resolved",
                                    error,
                                ))
                            })?;
                        }
                        Err(error) => {
                            tracing::warn!(event = "nomad.execution.cleanup.pending", error = %error,
                                    "terminal build result retains unresolved execution obligation");
                        }
                    }
                }
                match build.state {
                    crate::persistence::SharedBuildState::Provisional => {
                        self.await_execution_cleanup(
                            submission.job_id(),
                            Instant::now() + self.config.cleanup_timeout(),
                        )
                        .map_err(NomadAttemptFailure::Terminal)?;
                        crate::persistence::resolve_nomad_execution_obligation(
                            database, obligation,
                        )
                        .map_err(|error| NomadAttemptFailure::Terminal(io::Error::other(error)))?;
                        return BuildResult::new(
                            BuildStatus::Built,
                            execution.build().expected_outputs().to_vec(),
                            OutputTrust::TrustedExecutor,
                        )
                        .map_err(NomadAttemptFailure::Terminal);
                    }
                    crate::persistence::SharedBuildState::Succeeded => {
                        return BuildResult::new(
                            if build
                                .result_metadata
                                .as_ref()
                                .and_then(|metadata| metadata.get("status"))
                                .and_then(Value::as_str)
                                == Some("already-valid")
                            {
                                BuildStatus::AlreadyValid
                            } else {
                                BuildStatus::Built
                            },
                            execution.build().expected_outputs().to_vec(),
                            OutputTrust::TrustedExecutor,
                        )
                        .map_err(NomadAttemptFailure::Terminal);
                    }
                    crate::persistence::SharedBuildState::Failed => {
                        if let Some(failure) = build
                            .result_metadata
                            .as_ref()
                            .and_then(|metadata| metadata.get("nix_failure"))
                            .filter(|value| !value.is_null())
                        {
                            let failure =
                                serde_json::from_value(failure.clone()).map_err(|_| {
                                    NomadAttemptFailure::Terminal(io::Error::other(
                                        "invalid Nix build failure",
                                    ))
                                })?;
                            return BuildResult::failed(failure)
                                .map_err(NomadAttemptFailure::Terminal);
                        }
                        let message = build
                            .result_metadata
                            .as_ref()
                            .and_then(|metadata| metadata.get("diagnostic"))
                            .and_then(serde_json::Value::as_str)
                            .and_then(nomad_failure_diagnostic)
                            .unwrap_or("Nomad build transfer failed");
                        return Err(NomadAttemptFailure::Terminal(io::Error::other(message)));
                    }
                    crate::persistence::SharedBuildState::Claimed
                    | crate::persistence::SharedBuildState::Running
                    | crate::persistence::SharedBuildState::Collecting => {}
                }
                if status_poll.due(Instant::now()) {
                    let status = self
                        .execution_status(submission.job_id())
                        .map_err(NomadAttemptFailure::Terminal)?;
                    match status.state {
                        NomadExecutionState::Pending => {
                            if execution.required_node().is_some()
                                && (attempt_started.elapsed()
                                    >= self.config.speculative_placement_timeout()
                                    || matches!(
                                        crate::persistence::read_provisional_prerequisites(
                                            database,
                                            derivation_path
                                        )
                                        .map_err(
                                            |error| NomadAttemptFailure::Terminal(
                                                io::Error::other(error)
                                            )
                                        )?,
                                        crate::persistence::PrerequisiteState::Succeeded
                                    ))
                            {
                                self.stop(submission.job_id())
                                    .map_err(NomadAttemptFailure::Terminal)?;
                                self.await_execution_cleanup(
                                    submission.job_id(),
                                    Instant::now() + self.config.cleanup_timeout(),
                                )
                                .map_err(NomadAttemptFailure::Terminal)?;
                                crate::persistence::resolve_nomad_execution_obligation(
                                    database, obligation,
                                )
                                .map_err(|error| {
                                    NomadAttemptFailure::Terminal(io::Error::other(error))
                                })?;
                                return Err(NomadAttemptFailure::Terminal(io::Error::other(
                                    SpeculativePlacementWithdrawn,
                                )));
                            }
                        }
                        NomadExecutionState::Placed | NomadExecutionState::Succeeded => {
                            if !placement_recorded {
                                crate::service::metrics::nomad_placed(
                                    self.config.target().name(),
                                    attempt_started.elapsed(),
                                );
                                for allocation in &status.allocations {
                                    log_placed_build(
                                        derivation_path,
                                        &submission,
                                        allocation,
                                        self.config.target().name(),
                                        self.config.namespace(),
                                        attempt_ordinal,
                                    );
                                }
                                placement_recorded = true;
                            }
                        }
                        NomadExecutionState::Failed | NomadExecutionState::Missing => {
                            let cleanup_deadline =
                                deadline.min(Instant::now() + self.config.cleanup_timeout());
                            if status.lost {
                                if !status.stopped
                                    && let Err(error) = self.stop_with_deadline(submission.job_id())
                                {
                                    tracing::warn!(event = "nomad.lost.stop_failed", job_id = submission.job_id(), diagnostic = %error, "lost execution stop could not be confirmed");
                                }
                            } else if !status.cleanup_complete {
                                self.await_execution_cleanup(submission.job_id(), cleanup_deadline)
                                    .map_err(NomadAttemptFailure::Terminal)?;
                            }
                            crate::persistence::resolve_nomad_execution_obligation(
                                database, obligation,
                            )
                            .map_err(|error| {
                                NomadAttemptFailure::Terminal(super::diagnostics::failure(
                                    "Nomad execution obligation could not be resolved",
                                    error,
                                ))
                            })?;
                            tracing::warn!(
                                event = "nomad.job.unavailable",
                                job_id = submission.job_id(),
                                evaluation_id = submission.evaluation_id(),
                                state = ?status.state,
                                allocation_ids = ?status.allocations.iter().map(|allocation| &allocation.id).collect::<Vec<_>>(),
                                "Nomad job cannot continue execution"
                            );
                            return Err(NomadAttemptFailure::Retryable(io::Error::other(
                                "Nomad job execution failed",
                            )));
                        }
                    }
                    status_poll.completed(Instant::now());
                }
                let wait = status_poll.wait(Instant::now(), deadline);
                for chunk in live_logs.wait_and_drain(wait) {
                    logs(&chunk).map_err(NomadAttemptFailure::Terminal)?;
                }
            }
        })();
        crate::service::metrics::nomad_pending_changed(self.config.target().name(), -1);
        result
    }

    fn stop(&self, job_id: &str) -> io::Result<()> {
        Self {
            config: self.config.clone(),
            client: self.client.clone(),
            diagnostic_secrets: self.diagnostic_secrets.clone(),
            request_deadline: Some(Instant::now() + self.config.cleanup_timeout()),
        }
        .stop_with_deadline(job_id)
    }

    fn stop_with_deadline(&self, job_id: &str) -> io::Result<()> {
        let started = Instant::now();
        tracing::trace!(
            event = "nomad.api.request.started",
            operation = "stop",
            backend_name = self.config.target().name(),
            "Nomad API request started"
        );
        if !valid_nomad_identity(job_id) {
            return Err(io::Error::other("Nomad job cancellation failed"));
        }
        bounded_json::<serde_json::Value>(
            self.client
                .delete(format!("{}/v1/job/{job_id}", self.config.endpoint()))
                .timeout(self.request_timeout()?)
                .query(&[("namespace", self.config.namespace()), ("purge", "false")])
                .send()
                .and_then(reqwest::blocking::Response::error_for_status)
                .map_err(|error| {
                    super::diagnostics::failure("Nomad job cancellation failed", error)
                })?,
            "Nomad job cancellation failed",
        )?;
        tracing::trace!(
            event = "nomad.api.request.completed",
            operation = "stop",
            backend_name = self.config.target().name(),
            result = "succeeded",
            duration_ms = started.elapsed().as_millis(),
            "Nomad API request completed"
        );
        Ok(())
    }

    pub fn submit(&self, shared_build_key: &[u8]) -> io::Result<NomadSubmission> {
        self.submit_for_attempt(shared_build_key, 1)
    }

    pub fn submit_for_attempt(
        &self,
        shared_build_key: &[u8],
        attempt_ordinal: usize,
    ) -> io::Result<NomadSubmission> {
        self.submit_for_features_at_attempt(shared_build_key, &[] as &[&str], attempt_ordinal)
    }

    pub fn submit_for_features<S: AsRef<str>>(
        &self,
        shared_build_key: &[u8],
        required_features: &[S],
    ) -> io::Result<NomadSubmission> {
        self.submit_for_features_at_attempt(shared_build_key, required_features, 1)
    }

    pub fn submit_for_features_at_attempt<S: AsRef<str>>(
        &self,
        shared_build_key: &[u8],
        required_features: &[S],
        attempt_ordinal: usize,
    ) -> io::Result<NomadSubmission> {
        self.submit_for_features_with_trace_context_at_attempt(
            shared_build_key,
            required_features,
            attempt_ordinal,
            &telchar_telemetry::TraceContext::default(),
        )
    }

    fn submit_for_features_with_trace_context_at_attempt<S: AsRef<str>>(
        &self,
        shared_build_key: &[u8],
        required_features: &[S],
        attempt_ordinal: usize,
        trace_context: &telchar_telemetry::TraceContext,
    ) -> io::Result<NomadSubmission> {
        self.submit_rendered_job(
            shared_build_key,
            attempt_ordinal,
            trace_context,
            &render_job_for_features_with_trace_context_at_attempt(
                &self.config,
                shared_build_key,
                required_features,
                attempt_ordinal,
                trace_context,
            )?,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_rendered_job_with_recovery(
        &self,
        shared_build_key: &[u8],
        attempt_ordinal: usize,
        trace_context: &telchar_telemetry::TraceContext,
        mut job: Value,
        deadline: Instant,
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<NomadSubmission> {
        let deadline = deadline
            .min(Instant::now() + NOMAD_SUBMISSION_RECOVERY_WINDOW)
            .min(Instant::now() + self.config.transfer_limits().authentication_lifetime());
        let job_id =
            deterministic_job_name_for_attempt(&self.config, shared_build_key, attempt_ordinal)?;
        // Freeze capability, timestamps, and all execution constraints across HTTP replays.
        // The digest identifies this submission, not a new execution generation.
        let digest = Sha256::digest(serde_json::to_vec(&job).map_err(io::Error::other)?)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        job["Job"]["Meta"]["telchar_submission_sha256"] = Value::String(digest.clone());
        // Registration is create-only: a delayed prior commit must not become an update.
        job["EnforceIndex"] = json!(true);
        job["JobModifyIndex"] = json!(0);
        let mut reconcile = false;
        let mut retries = 0;
        let mut last_error = None;
        loop {
            if Instant::now() >= deadline {
                return Err(submission_recovery_exhausted(last_error));
            }
            let authority = check();
            let error = match authority {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => error,
                Err(error) => return Err(error),
                Ok(()) => {
                    let bounded = Self {
                        config: self.config.clone(),
                        client: self.client.clone(),
                        diagnostic_secrets: self.diagnostic_secrets.clone(),
                        request_deadline: Some(
                            deadline.min(Instant::now() + NOMAD_SUBMISSION_CALL_TIMEOUT),
                        ),
                    };
                    if reconcile {
                        match bounded.reconcile_submission(&job_id, &digest) {
                            Ok(Some(submission)) => return Ok(submission),
                            Ok(None) => {
                                reconcile = false;
                                continue;
                            }
                            Err(error) => error,
                        }
                    } else {
                        match bounded.submit_rendered_job(
                            shared_build_key,
                            attempt_ordinal,
                            trace_context,
                            &job,
                        ) {
                            Ok(submission) => return Ok(submission),
                            Err(error) => {
                                // Never repeat a write until a leader-consistent read confirms absence.
                                reconcile = true;
                                error
                            }
                        }
                    }
                }
            };
            if !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::AlreadyExists
            ) && !super::diagnostics::transient_submission_failure(&error)
            {
                return Err(error);
            }
            retries += 1;
            let delay = retry_delay(retries);
            tracing::warn!(
                event = "nomad.submission.recovering",
                job_id,
                backend = self.config.target().name(),
                namespace = self.config.namespace(),
                stage = if reconcile { "reconcile" } else { "submit" },
                retry = retries,
                delay_ms = delay.as_millis(),
                error = %error,
                "Recovering Nomad submission under the same execution identity"
            );
            last_error = Some(error);
            if let Err(error) = wait_for_retry(delay, deadline, &mut || match check() {
                Ok(()) => Ok(false),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
                Err(error) => Err(error),
            }) {
                return if error.kind() == io::ErrorKind::TimedOut {
                    Err(submission_recovery_exhausted(last_error))
                } else {
                    Err(error)
                };
            }
        }
    }

    fn reconcile_submission(
        &self,
        job_id: &str,
        digest: &str,
    ) -> io::Result<Option<NomadSubmission>> {
        let response = self
            .client
            .get(format!("{}/v1/job/{job_id}", self.config.endpoint()))
            .query(&[("namespace", self.config.namespace()), ("stale", "false")])
            .timeout(self.request_timeout()?)
            .send()
            .map_err(|error| {
                super::diagnostics::failure(
                    "Nomad submission reconciliation failed",
                    error.without_url(),
                )
            })?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response.error_for_status().map_err(|error| {
            super::diagnostics::failure(
                "Nomad submission reconciliation failed",
                error.without_url(),
            )
        })?;
        let job: JobResponse = bounded_json(response, "Nomad submission reconciliation failed")?;
        if job.id != job_id
            || job.namespace != self.config.namespace()
            || job.job_type != "batch"
            || job.stopped
            || job.meta.get("telchar_backend").map(String::as_str)
                != Some(self.config.target().name())
            || job.meta.get("telchar_system").map(String::as_str)
                != Some(self.config.target().system())
            || job
                .meta
                .get("telchar_submission_sha256")
                .map(String::as_str)
                != Some(digest)
        {
            return Err(io::Error::other(
                "Nomad submission reconciliation identity mismatch",
            ));
        }
        tracing::info!(
            event = "nomad.submission.reconciled",
            job_id,
            backend = self.config.target().name(),
            namespace = self.config.namespace(),
            "Adopted exact Nomad job after uncertain submission response"
        );
        Ok(Some(NomadSubmission {
            job_id: job_id.to_owned(),
            evaluation_id: String::new(),
        }))
    }

    fn submit_rendered_job(
        &self,
        shared_build_key: &[u8],
        attempt_ordinal: usize,
        trace_context: &telchar_telemetry::TraceContext,
        job: &Value,
    ) -> io::Result<NomadSubmission> {
        let started = Instant::now();
        let job_id =
            deterministic_job_name_for_attempt(&self.config, shared_build_key, attempt_ordinal)?;
        let span = tracing::info_span!(
            "nomad.api.request",
            operation = "submit",
            job_id,
            attempt_ordinal,
            backend = self.config.target().name(),
            namespace = self.config.namespace()
        );
        trace_context.set_parent(&span);
        let _entered = span.enter();
        tracing::trace!(
            event = "nomad.api.request.started",
            operation = "submit",
            backend_name = self.config.target().name(),
            "Nomad API request started"
        );
        let response = self
            .client
            .post(format!("{}/v1/jobs", self.config.endpoint()))
            .timeout(self.request_timeout()?)
            .query(&[("namespace", self.config.namespace())])
            .json(job)
            .send()
            .map_err(|error| {
                super::diagnostics::failure("Nomad job submission failed", error.without_url())
            })?;
        let response = super::diagnostics::submission_response(
            response,
            &job_id,
            self.config.namespace(),
            &self.diagnostic_secrets,
            job,
        )?;
        let parsed: SubmissionResponse = bounded_json(response, "Nomad job submission failed")?;
        if parsed.eval_id.is_empty() || parsed.eval_id.len() > 256 {
            return Err(io::Error::other(format!(
                "Nomad job submission returned invalid evaluation ID: {:?}",
                parsed.eval_id
            )));
        }
        tracing::debug!(
            event = "nomad.api.request.completed",
            operation = "submit",
            job_id,
            evaluation_id = parsed.eval_id,
            namespace = self.config.namespace(),
            backend_name = self.config.target().name(),
            result = "succeeded",
            duration_ms = started.elapsed().as_millis(),
            "Nomad API request completed"
        );
        Ok(NomadSubmission {
            job_id,
            evaluation_id: parsed.eval_id,
        })
    }
}

fn submission_recovery_exhausted(last_error: Option<io::Error>) -> io::Error {
    let source = last_error.unwrap_or_else(|| io::Error::other("submission deadline expired"));
    io::Error::new(
        io::ErrorKind::TimedOut,
        super::diagnostics::failure(
            "Nomad submission recovery exhausted; execution identity retained for cleanup",
            source,
        ),
    )
}

fn is_placement_withdrawn(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<SpeculativePlacementWithdrawn>())
}

fn execution_outcome(result: &io::Result<BuildResult>) -> &'static str {
    match result {
        Ok(result) if result.failure().is_none() => "succeeded",
        Err(error) if is_placement_withdrawn(error) => "withdrawn",
        _ => "failed",
    }
}

#[derive(Debug)]
pub(crate) struct SpeculativePlacementWithdrawn;

impl std::fmt::Display for SpeculativePlacementWithdrawn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("speculative placement withdrawn")
    }
}

impl std::error::Error for SpeculativePlacementWithdrawn {}

enum NomadAttemptFailure {
    Retryable(io::Error),
    Terminal(io::Error),
}

fn retry_delay(attempt_ordinal: usize) -> std::time::Duration {
    let exponent = u32::try_from(attempt_ordinal.saturating_sub(1).min(16)).unwrap_or(16);
    let base = NOMAD_RETRY_INITIAL_DELAY
        .checked_mul(2_u32.saturating_pow(exponent))
        .unwrap_or(NOMAD_RETRY_MAXIMUM_DELAY)
        .min(NOMAD_RETRY_MAXIMUM_DELAY);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.subsec_nanos());
    let jitter_millis = u64::from(nanos % 100);
    base.saturating_add(std::time::Duration::from_millis(jitter_millis))
        .min(NOMAD_RETRY_MAXIMUM_DELAY)
}

fn wait_for_retry(
    delay: std::time::Duration,
    deadline: Instant,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let wake = Instant::now()
        .checked_add(delay)
        .unwrap_or(deadline)
        .min(deadline);
    while Instant::now() < wake {
        if cancelled()? {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Nomad job execution cancelled",
            ));
        }
        std::thread::sleep(
            std::time::Duration::from_millis(25)
                .min(wake.saturating_duration_since(Instant::now())),
        );
    }
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Nomad job execution timed out",
        ));
    }
    Ok(())
}

pub(crate) fn valid_nomad_identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn bounded_response(
    response: reqwest::blocking::Response,
    failure: &'static str,
) -> io::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > MAXIMUM_NOMAD_RESPONSE_BYTES)
    {
        return Err(io::Error::other(format!(
            "{failure}: response Content-Length exceeds {MAXIMUM_NOMAD_RESPONSE_BYTES} bytes"
        )));
    }
    let mut bytes = Vec::new();
    response
        .take(MAXIMUM_NOMAD_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| super::diagnostics::failure(failure, error))?;
    if bytes.len() as u64 > MAXIMUM_NOMAD_RESPONSE_BYTES {
        return Err(io::Error::other(format!(
            "{failure}: response body exceeds {MAXIMUM_NOMAD_RESPONSE_BYTES} bytes"
        )));
    }
    Ok(bytes)
}

fn bounded_json<T: serde::de::DeserializeOwned>(
    response: reqwest::blocking::Response,
    failure: &'static str,
) -> io::Result<T> {
    let bytes = bounded_response(response, failure)?;
    serde_json::from_slice(&bytes).map_err(|error| super::diagnostics::failure(failure, error))
}

pub fn deterministic_job_name(config: &NomadBackendConfig, shared_build_key: &[u8]) -> String {
    deterministic_job_name_for_attempt(config, shared_build_key, 1)
        .expect("initial Nomad attempt ordinal is valid")
}

pub fn deterministic_job_name_for_attempt(
    config: &NomadBackendConfig,
    shared_build_key: &[u8],
    attempt_ordinal: usize,
) -> io::Result<String> {
    if attempt_ordinal == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Nomad attempt ordinal is invalid",
        ));
    }
    let digest = Sha256::digest(shared_build_key);
    let suffix = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!(
        "{}-{suffix}-{attempt_ordinal}",
        config.job_name_scope()
    ))
}

pub fn render_job(config: &NomadBackendConfig, shared_build_key: &[u8]) -> io::Result<Value> {
    render_job_for_features(config, shared_build_key, &[] as &[&str])
}

pub fn render_job_for_features<S: AsRef<str>>(
    config: &NomadBackendConfig,
    shared_build_key: &[u8],
    required_features: &[S],
) -> io::Result<Value> {
    render_job_for_features_at_attempt(config, shared_build_key, required_features, 1)
}

pub fn render_job_for_execution(
    config: &NomadBackendConfig,
    execution: &BuildExecution<'_>,
    shared_build_key: &[u8],
    attempt_ordinal: usize,
) -> io::Result<Value> {
    let mut job = render_job_for_features_with_trace_context_at_attempt(
        config,
        shared_build_key,
        execution.build().required_system_features(),
        attempt_ordinal,
        execution.trace_context(),
    )?;
    if let Some(node) = execution.required_node() {
        job["Job"]["Constraints"]
            .as_array_mut()
            .ok_or_else(|| io::Error::other("Nomad job constraints unavailable"))?
            .push(json!({"LTarget": "${node.unique.id}", "Operand": "=", "RTarget": node}));
    }
    let mut locations = std::collections::BTreeMap::<&str, u64>::new();
    for producer in execution.producers().iter().filter(|producer| {
        producer.backend_kind == crate::backend::BackendKind::Nomad
            && producer.backend_name == config.target().name()
    }) {
        if let Some(location) = producer
            .location
            .as_deref()
            .filter(|value| valid_nomad_identity(value))
        {
            let bytes = locations.entry(location).or_default();
            *bytes = bytes.saturating_add(producer.nar_size);
        }
    }
    if let Some((location, _)) = locations.into_iter().max_by_key(|(_, bytes)| *bytes) {
        if config.producer_affinity_priority() {
            let profile = config
                .select_resource_profile(execution.build().required_system_features())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
            job["Job"]["Priority"] = json!(
                profile
                    .priority()
                    .default()
                    .saturating_add(5)
                    .min(profile.priority().maximum())
                    .min(100)
            );
        }
        job["Job"]["Affinities"] = json!([{
            "LTarget": "${node.unique.id}", "Operand": "=", "RTarget": location, "Weight": 50,
        }]);
    }
    Ok(job)
}

pub fn render_job_with_trace_context(
    config: &NomadBackendConfig,
    shared_build_key: &[u8],
    trace_context: &telchar_telemetry::TraceContext,
) -> io::Result<Value> {
    render_job_for_features_with_trace_context_at_attempt(
        config,
        shared_build_key,
        &[] as &[&str],
        1,
        trace_context,
    )
}

pub fn render_job_for_features_at_attempt<S: AsRef<str>>(
    config: &NomadBackendConfig,
    shared_build_key: &[u8],
    required_features: &[S],
    attempt_ordinal: usize,
) -> io::Result<Value> {
    render_job_for_features_with_trace_context_at_attempt(
        config,
        shared_build_key,
        required_features,
        attempt_ordinal,
        &telchar_telemetry::TraceContext::default(),
    )
}

pub fn render_job_for_features_with_trace_context_at_attempt<S: AsRef<str>>(
    config: &NomadBackendConfig,
    shared_build_key: &[u8],
    required_features: &[S],
    attempt_ordinal: usize,
    trace_context: &telchar_telemetry::TraceContext,
) -> io::Result<Value> {
    render_job_at(
        config,
        shared_build_key,
        required_features,
        attempt_ordinal,
        SystemTime::now(),
        trace_context,
    )
}

fn render_resources(resources: NomadResources) -> Value {
    let mut rendered = json!({
        "CPU": resources.cpu_mhz(),
        "MemoryMB": resources.memory_mb(),
        "DiskMB": resources.disk_mb(),
    });
    if let Some(memory_max_mb) = resources.memory_max_mb() {
        rendered["MemoryMaxMB"] = Value::from(memory_max_mb);
    }
    rendered
}

fn render_job_at<S: AsRef<str>>(
    config: &NomadBackendConfig,
    shared_build_key: &[u8],
    required_features: &[S],
    attempt_ordinal: usize,
    issued_at: SystemTime,
    trace_context: &telchar_telemetry::TraceContext,
) -> io::Result<Value> {
    let job_id = deterministic_job_name_for_attempt(config, shared_build_key, attempt_ordinal)?;
    let profile = config
        .select_resource_profile(required_features)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Nomad resource profile selection is ambiguous",
            )
        })?;
    tracing::debug!(
        event = "nomad.resource_profile.selected",
        backend_name = config.target().name(),
        resource_profile = profile.name(),
        priority = profile.priority().default(),
        cpu_mhz = profile.resources().cpu_mhz(),
        memory_mb = profile.resources().memory_mb(),
        memory_max_mb = profile.resources().memory_max_mb(),
        disk_mb = profile.resources().disk_mb(),
        "Nomad resource profile selected"
    );
    let mut task = json!({
        "Name": "build",
        "Driver": config.driver(),
        "Config": Value::Object(config.driver_config().clone()),
        "Resources": render_resources(profile.resources()),
        "Env": {
            "TELCHAR_INPUT_SOURCE": config.input_source().as_str(),
            "TELCHAR_INPUT_SUBSTITUTION_TIMEOUT_SECONDS": config.input_substitution_timeout().as_secs().to_string(),
            "TELCHAR_TRANSFER_ENDPOINT": config.transfer_endpoint(),
            "TELCHAR_TRANSFER_COMPRESSION": config.transfer_compression().as_str(),
            "TELCHAR_NIX_STORE_URI": config.store().uri(),
            "TELCHAR_TRANSFER_CHUNK_BYTES": config.transfer_limits().stream_buffer_bytes().to_string(),
            "TELCHAR_MAXIMUM_MANIFEST_BYTES": config.transfer_limits().maximum_manifest_bytes().to_string(),
            "TELCHAR_TRANSFER_IDLE_TIMEOUT_SECONDS": config.transfer_limits().transfer_idle_timeout().as_secs().to_string(),
            "TELCHAR_SETUP_TIMEOUT_SECONDS": config.transfer_limits().setup_timeout().as_secs().to_string(),
            "TELCHAR_OUTPUT_COLLECTION_TIMEOUT_SECONDS": config.transfer_limits().output_collection_timeout().as_secs().to_string(),
            "TELCHAR_MAXIMUM_CONNECTION_LIFETIME_SECONDS": config.transfer_limits().maximum_connection_lifetime().as_secs().to_string(),
            "TELCHAR_MAXIMUM_DIAGNOSTIC_BYTES": config.transfer_limits().maximum_diagnostic_bytes().to_string(),
        },
    });
    if let Some(traceparent) = trace_context.traceparent() {
        task["Env"]["TRACEPARENT"] = Value::from(traceparent);
    }
    if let Some(tracestate) = trace_context.tracestate() {
        task["Env"]["TRACESTATE"] = Value::from(tracestate);
    }
    copy_environment_variable(&mut task, "OTEL_EXPORTER_OTLP_ENDPOINT");
    copy_environment_variable(&mut task, "OTEL_EXPORTER_OTLP_PROTOCOL");
    for (name, value) in config.environment() {
        task["Env"][name] = Value::from(value.clone());
    }
    match config.transfer_authentication() {
        NomadTransferAuthentication::WorkloadIdentity { .. } => {
            task["Env"]["TELCHAR_TRANSFER_AUTHENTICATION"] = Value::from("workload-identity");
            task["Env"]["TELCHAR_BACKEND"] = Value::from(config.target().name());
            task["Env"]["TELCHAR_NAMESPACE"] = Value::from(config.namespace());
            task["Env"]["TELCHAR_JOB_ID"] = Value::from(job_id.clone());
            task["Env"]["TELCHAR_SHARED_BUILD_DIGEST"] =
                Value::from(URL_SAFE_NO_PAD.encode(Sha256::digest(shared_build_key)));
            task["Env"]["TELCHAR_TASK"] = Value::from("build");
            task["Identities"] = json!([{
                "Name": "telchar_transfer",
                "Env": true,
                "File": false,
                "Audience": [config
                    .transfer_authentication()
                    .audience()
                    .expect("workload identity audience is configured")],
                "TTL": 3_600_000_000_000_u64,
            }]);
        }
        NomadTransferAuthentication::Hmac {
            key_id,
            secret_file,
        } => {
            task["Env"]["TELCHAR_TRANSFER_AUTHENTICATION"] = Value::from("hmac");
            task["Env"]["TELCHAR_TRANSFER_CAPABILITY"] = Value::from(hmac_capability(
                config,
                shared_build_key,
                &job_id,
                key_id,
                secret_file,
                issued_at,
            )?);
        }
    }
    if let Some(hook) = config.completion_hook() {
        task["Env"]["TELCHAR_COMPLETION_HOOK"] = Value::from(
            serde_json::to_string(hook)
                .map_err(|_| io::Error::other("Nomad completion hook encoding failed"))?,
        );
        task["Env"]["TELCHAR_COMPLETION_ENVIRONMENT"] = Value::from(
            serde_json::to_string(&config.environment().keys().collect::<Vec<_>>())
                .map_err(|_| io::Error::other("Nomad completion environment encoding failed"))?,
        );
        task["Env"]["TELCHAR_COMPLETION_IDENTITIES"] = Value::from(
            serde_json::to_string(config.workload_identities())
                .map_err(|_| io::Error::other("Nomad completion identities encoding failed"))?,
        );
        task["Env"]["TELCHAR_RUNTIME_LIMIT_SECONDS"] =
            Value::from(config.runtime_limit().as_secs().to_string());
    }
    if !config.workload_identities().is_empty() {
        if task["Identities"].is_null() {
            task["Identities"] = json!([]);
        }
        let identities = task["Identities"]
            .as_array_mut()
            .expect("task identities are an array");
        for identity in config.workload_identities() {
            identities.push(json!({
                "Name": identity.name,
                "Audience": identity.audiences,
                "TTL": identity.ttl_seconds * 1_000_000_000,
                "Env": identity.env,
                "File": identity.file,
            }));
        }
    }
    let mut tasks = Vec::with_capacity(2);
    if let Some(prestart) = config.prestart() {
        tasks.push(json!({
            "Name": "prestart",
            "Driver": prestart.driver(),
            "Config": Value::Object(prestart.driver_config().clone()),
            "Resources": render_resources(prestart.resources()),
            "Lifecycle": {
                "Hook": "prestart",
                "Sidecar": false,
            },
            "KillTimeout": duration_nanoseconds(prestart.timeout()),
        }));
    }
    tasks.push(task);
    for sidecar in config.sidecars() {
        tasks.push(json!({
            "Name": sidecar.name,
            "Driver": sidecar.driver,
            "Config": sidecar.driver_config,
            "Resources": render_resources(sidecar.resources),
            "Env": sidecar.environment,
            "Lifecycle": { "Hook": "prestart", "Sidecar": true },
            "KillTimeout": duration_nanoseconds(sidecar.kill_timeout),
            "Templates": sidecar.templates.iter().map(|template| json!({
                "DestPath": template.destination,
                "EmbeddedTmpl": template.data,
                "ChangeMode": "noop",
                "Perms": "0600",
            })).collect::<Vec<_>>(),
        }));
    }
    let mut group = Map::new();
    group.insert("Name".to_owned(), Value::String("build".to_owned()));
    group.insert("Count".to_owned(), Value::from(1));
    group.insert(
        "RestartPolicy".to_owned(),
        json!({
            "Attempts": 0,
            "Mode": "fail",
        }),
    );
    group.insert(
        "ReschedulePolicy".to_owned(),
        json!({
            "Attempts": 0,
            "Unlimited": false,
        }),
    );
    group.insert("Tasks".to_owned(), Value::Array(tasks));
    if !config.sidecars().is_empty() || config.callback_connect().is_some() {
        group.insert("Networks".to_owned(), json!([{ "Mode": "bridge" }]));
    }
    if let Some(connect) = config.callback_connect() {
        let sidecar_service = json!({
            "Proxy": {
                "Upstreams": [{
                    "DestinationName": connect.destination_service(),
                    "LocalBindPort": connect.local_bind_port(),
                }],
            },
        });
        let mut connect_config = json!({
            "SidecarService": sidecar_service,
        });
        if let Some(image) = connect.sidecar_image() {
            connect_config["SidecarTask"] = json!({
                "Config": {
                    "image": image,
                },
            });
        }
        group.insert(
            "Services".to_owned(),
            json!([{
                "Name": connect.source_service(),
                "Connect": connect_config,
            }]),
        );
    }
    let constraints = config
        .constraints()
        .iter()
        .chain(profile.constraints())
        .map(render_constraint)
        .collect::<Vec<_>>();
    Ok(json!({
        "Job": {
            "ID": job_id,
            "Name": job_id,
            "Type": "batch",
            "Namespace": config.namespace(),
            "NodePool": config.node_pool(),
            "Datacenters": ["*"],
            "Priority": profile.priority().default(),
            "Constraints": constraints,
            "TaskGroups": [Value::Object(group)],
            "Meta": {
                "telchar_backend": config.target().name(),
                "telchar_system": config.target().system(),
                "telchar_resource_profile": profile.name(),
            },
        }
    }))
}

fn copy_environment_variable(task: &mut Value, name: &str) {
    if let Some(value) = std::env::var_os(name).and_then(|value| value.into_string().ok()) {
        task["Env"][name] = Value::from(value);
    }
}

fn render_constraint(constraint: &NomadConstraint) -> Value {
    json!({
        "LTarget": constraint.attribute(),
        "Operand": constraint.operator(),
        "RTarget": constraint.value(),
    })
}

fn hmac_capability(
    config: &NomadBackendConfig,
    shared_build_key: &[u8],
    job_id: &str,
    key_id: &str,
    secret_file: &std::path::Path,
    issued_at: SystemTime,
) -> io::Result<String> {
    let secret = fs::read(secret_file)
        .map_err(|_| io::Error::other("Nomad transfer HMAC secret could not be read"))?;
    let issued_at = issued_at
        .duration_since(UNIX_EPOCH)
        .map_err(|_| io::Error::other("Nomad transfer HMAC clock is invalid"))?
        .as_secs();
    let expires_at = issued_at
        .checked_add(config.transfer_limits().authentication_lifetime().as_secs())
        .ok_or_else(|| io::Error::other("Nomad transfer HMAC lifetime is invalid"))?;
    let shared_build_digest = Sha256::digest(shared_build_key);
    let nonce = Sha256::digest(
        [
            shared_build_key,
            config.target().name().as_bytes(),
            config.namespace().as_bytes(),
            job_id.as_bytes(),
            &issued_at.to_be_bytes(),
        ]
        .concat(),
    );
    let request_key = Sha256::digest([secret.as_slice(), shared_build_key, &nonce].concat());
    let claims = json!({
        "version": 1,
        "key_id": key_id,
        "backend": config.target().name(),
        "namespace": config.namespace(),
        "job_id": job_id,
        "shared_build_digest": URL_SAFE_NO_PAD.encode(shared_build_digest),
        "issued_at": issued_at,
        "expires_at": expires_at,
        "nonce": URL_SAFE_NO_PAD.encode(nonce),
        "request_key": URL_SAFE_NO_PAD.encode(request_key),
    });
    let encoded_claims = URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&claims).map_err(|_| {
            io::Error::other("Nomad transfer HMAC capability could not be encoded")
        })?);
    let mut signer = Hmac::<Sha256>::new_from_slice(&secret)
        .map_err(|_| io::Error::other("Nomad transfer HMAC secret is invalid"))?;
    signer.update(encoded_claims.as_bytes());
    let signature = signer.finalize().into_bytes();
    Ok(format!(
        "{encoded_claims}.{}",
        URL_SAFE_NO_PAD.encode(signature)
    ))
}

fn duration_nanoseconds(duration: std::time::Duration) -> u64 {
    duration
        .as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(duration.subsec_nanos()))
}

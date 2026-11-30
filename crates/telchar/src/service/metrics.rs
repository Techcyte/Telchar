//! Defines gateway OpenTelemetry instruments, including exact autoscaling labels.

mod autoscaling;

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use opentelemetry::metrics::{Counter, Gauge, Histogram};
use opentelemetry::{KeyValue, global};

struct Instruments {
    input_paths: Counter<u64>,
    input_nar_bytes: Counter<u64>,
    service_sessions: Gauge<u64>,
    service_session_limit: Gauge<u64>,
    service_session_rejections: Counter<u64>,
    build_requests: Counter<u64>,
    direct_store_failure_responses: Counter<u64>,
    build_request_duration: Histogram<f64>,
    build_executions: Counter<u64>,
    build_execution_duration: Histogram<f64>,
    build_output_count: Histogram<u64>,
    speculative_starts: Counter<u64>,
    speculative_promotions: Counter<u64>,
    speculative_discards: Counter<u64>,
    speculative_overlap: Histogram<f64>,
    shared_build_leaders: Counter<u64>,
    shared_build_followers: Counter<u64>,
    shared_build_reused_results: Counter<u64>,
    shared_build_in_flight: Gauge<u64>,
    shared_build_waiting_followers: Gauge<u64>,
    shared_build_follower_wait_duration: Histogram<f64>,
    shared_build_queue_depth: Gauge<u64>,
    shared_build_active: Gauge<u64>,
    shared_build_collecting: Gauge<u64>,
    shared_build_queue_wait_duration: Histogram<f64>,
    shared_build_queue_admissions: Counter<u64>,
    shared_build_live_log_truncations: Counter<u64>,
    shared_build_live_log_dropped_bytes: Counter<u64>,
    backend_permits_active: Gauge<u64>,
    backend_permits_limit: Gauge<u64>,
    backend_permits_waiting: Gauge<u64>,
    backend_permit_wait_duration: Histogram<f64>,
    backend_selections: Counter<u64>,
    trivial_local_builds: Counter<u64>,
    trivial_local_duration: Histogram<f64>,
    backend_executions: Counter<u64>,
    backend_execution_duration: Histogram<f64>,
    static_ssh_available: Gauge<u64>,
    static_ssh_unavailable: Gauge<u64>,
    static_ssh_health_checks: Counter<u64>,
    static_ssh_health_check_duration: Histogram<f64>,
    configuration_reloads: Counter<u64>,
    configuration_reload_duration: Histogram<f64>,
    configuration_reload_static_ssh_added: Histogram<u64>,
    configuration_reload_static_ssh_removed: Histogram<u64>,
    cache_substitutions: Counter<u64>,
    cache_substitution_duration: Histogram<f64>,
    publication_wait_failures: Counter<u64>,
    post_build_hook_runs: Counter<u64>,
    post_build_hook_duration: Histogram<f64>,
    hook_delivery_pending: Gauge<u64>,
    hook_delivery_oldest_age: Gauge<f64>,
    hook_delivery_abandoned: Counter<u64>,
    store_validations: Counter<u64>,
    store_validation_duration: Histogram<f64>,
    transfer_active: Gauge<u64>,
    transfer_objects: Counter<u64>,
    transfer_bytes: Counter<u64>,
    transfer_object_size: Histogram<u64>,
    transfer_duration: Histogram<f64>,
    transfer_rejections: Counter<u64>,
    transfer_failures: Counter<u64>,
    recovery_attempts: Counter<u64>,
    recovery_duration: Histogram<f64>,
    recovery_outcomes: Counter<u64>,
    recovery_monitoring: Gauge<u64>,
    nomad_submissions: Counter<u64>,
    nomad_submission_duration: Histogram<f64>,
    nomad_pending: Gauge<u64>,
    nomad_placement_duration: Histogram<f64>,
    nomad_executions: Counter<u64>,
    nomad_execution_duration: Histogram<f64>,
    nomad_callback_connections: Gauge<u64>,
    nomad_callback_outcomes: Counter<u64>,
}

#[derive(Default)]
struct GaugeState {
    service_sessions: u64,
    shared_build_queue_depth: u64,
    shared_build_active: u64,
    shared_build_collecting: u64,
    shared_build_in_flight: u64,
    shared_build_waiting_followers: u64,
    backend_permits: BTreeMap<(String, &'static str), (String, u64, u64, u64)>,
    static_ssh_health: (u64, u64),
    transfer_active: BTreeMap<(String, String, String), u64>,
    recovery_monitoring: u64,
    nomad_pending: BTreeMap<String, u64>,
    nomad_callback_connections: u64,
}

impl GaugeState {
    fn shared_build_started(&mut self) {
        self.shared_build_active = self.shared_build_active.saturating_add(1);
    }

    fn shared_build_collecting(&mut self) {
        self.shared_build_active = self.shared_build_active.saturating_sub(1);
        self.shared_build_collecting = self.shared_build_collecting.saturating_add(1);
    }

    fn shared_build_finished(&mut self, previous_state: crate::persistence::SharedBuildState) {
        match previous_state {
            crate::persistence::SharedBuildState::Running => {
                self.shared_build_active = self.shared_build_active.saturating_sub(1);
            }
            crate::persistence::SharedBuildState::Collecting
            | crate::persistence::SharedBuildState::Provisional => {
                self.shared_build_collecting = self.shared_build_collecting.saturating_sub(1);
            }
            crate::persistence::SharedBuildState::Claimed
            | crate::persistence::SharedBuildState::Succeeded
            | crate::persistence::SharedBuildState::Failed => {}
        }
    }
}

pub(crate) fn speculative_started() {
    instruments().speculative_starts.add(1, &[]);
}

pub(crate) fn speculative_finished(promoted: bool, overlap: Option<f64>) {
    if promoted {
        instruments().speculative_promotions.add(1, &[]);
    } else {
        instruments().speculative_discards.add(1, &[]);
    }
    if let Some(seconds) = overlap {
        instruments()
            .speculative_overlap
            .record(seconds.max(0.0), &[]);
    }
}

fn instruments() -> &'static Instruments {
    static INSTRUMENTS: OnceLock<Instruments> = OnceLock::new();
    INSTRUMENTS.get_or_init(|| {
        let meter = global::meter("telchar");
        Instruments {
            input_paths: meter
                .u64_counter("telchar.backend.input.paths")
                .with_unit("{path}")
                .build(),
            input_nar_bytes: meter
                .u64_counter("telchar.backend.input.nar_bytes")
                .with_unit("By")
                .build(),
            service_sessions: meter
                .u64_gauge("telchar.service.sessions")
                .with_unit("{session}")
                .build(),
            service_session_limit: meter
                .u64_gauge("telchar.service.session.limit")
                .with_unit("{session}")
                .build(),
            service_session_rejections: meter
                .u64_counter("telchar.service.session.rejections")
                .with_unit("{session}")
                .build(),
            build_requests: meter
                .u64_counter("telchar.build.requests")
                .with_unit("{request}")
                .build(),
            direct_store_failure_responses: meter
                .u64_counter("telchar.direct_store.failure_responses")
                .with_unit("{request}")
                .build(),
            build_request_duration: meter
                .f64_histogram("telchar.build.request.duration")
                .with_unit("s")
                .build(),
            build_executions: meter
                .u64_counter("telchar.build.executions")
                .with_unit("{execution}")
                .build(),
            build_execution_duration: meter
                .f64_histogram("telchar.build.execution.duration")
                .with_unit("s")
                .build(),
            build_output_count: meter
                .u64_histogram("telchar.build.output.count")
                .with_unit("{output}")
                .build(),
            speculative_starts: meter
                .u64_counter("telchar.speculative.starts")
                .with_unit("{build}")
                .build(),
            speculative_promotions: meter
                .u64_counter("telchar.speculative.promotions")
                .with_unit("{build}")
                .build(),
            speculative_discards: meter
                .u64_counter("telchar.speculative.discards")
                .with_unit("{build}")
                .build(),
            speculative_overlap: meter
                .f64_histogram("telchar.speculative.readiness_overlap")
                .with_unit("s")
                .build(),
            shared_build_leaders: meter
                .u64_counter("telchar.shared_build.leaders")
                .with_unit("{build}")
                .build(),
            shared_build_followers: meter
                .u64_counter("telchar.shared_build.followers")
                .with_unit("{build}")
                .build(),
            shared_build_reused_results: meter
                .u64_counter("telchar.shared_build.reused_results")
                .with_unit("{build}")
                .build(),
            shared_build_in_flight: meter
                .u64_gauge("telchar.shared_build.in_flight")
                .with_unit("{build}")
                .build(),
            shared_build_waiting_followers: meter
                .u64_gauge("telchar.shared_build.waiting_followers")
                .with_unit("{request}")
                .build(),
            shared_build_follower_wait_duration: meter
                .f64_histogram("telchar.shared_build.follower.wait.duration")
                .with_unit("s")
                .build(),
            shared_build_queue_depth: meter
                .u64_gauge("telchar.shared_build.queue.depth")
                .with_unit("{build}")
                .build(),
            shared_build_active: meter
                .u64_gauge("telchar.shared_build.active")
                .with_unit("{build}")
                .build(),
            shared_build_collecting: meter
                .u64_gauge("telchar.shared_build.collecting")
                .with_unit("{build}")
                .build(),
            shared_build_queue_wait_duration: meter
                .f64_histogram("telchar.shared_build.queue.wait.duration")
                .with_unit("s")
                .build(),
            shared_build_queue_admissions: meter
                .u64_counter("telchar.shared_build.queue.admissions")
                .with_unit("{build}")
                .build(),
            shared_build_live_log_truncations: meter
                .u64_counter("telchar.shared_build.live_log.truncations")
                .with_unit("{truncation}")
                .build(),
            shared_build_live_log_dropped_bytes: meter
                .u64_counter("telchar.shared_build.live_log.dropped_bytes")
                .with_unit("By")
                .build(),
            backend_permits_active: meter
                .u64_gauge("telchar.backend.permits.active")
                .with_unit("{permit}")
                .build(),
            backend_permits_limit: meter
                .u64_gauge("telchar.backend.permits.limit")
                .with_unit("{permit}")
                .build(),
            backend_permits_waiting: meter
                .u64_gauge("telchar.backend.permits.waiting")
                .with_unit("{request}")
                .build(),
            backend_permit_wait_duration: meter
                .f64_histogram("telchar.backend.permit.wait.duration")
                .with_unit("s")
                .build(),
            trivial_local_builds: meter
                .u64_counter("telchar.build.trivial_local.dispatches")
                .with_unit("{build}")
                .build(),
            trivial_local_duration: meter
                .f64_histogram("telchar.build.trivial_local.duration")
                .with_unit("s")
                .build(),
            backend_selections: meter
                .u64_counter("telchar.backend.selections")
                .with_unit("{selection}")
                .build(),
            backend_executions: meter
                .u64_counter("telchar.backend.executions")
                .with_unit("{execution}")
                .build(),
            backend_execution_duration: meter
                .f64_histogram("telchar.backend.execution.duration")
                .with_unit("s")
                .build(),
            static_ssh_available: meter
                .u64_gauge("telchar.static_ssh.hosts.available")
                .with_unit("{host}")
                .build(),
            static_ssh_unavailable: meter
                .u64_gauge("telchar.static_ssh.hosts.unavailable")
                .with_unit("{host}")
                .build(),
            static_ssh_health_checks: meter
                .u64_counter("telchar.static_ssh.health.checks")
                .with_unit("{check}")
                .build(),
            static_ssh_health_check_duration: meter
                .f64_histogram("telchar.static_ssh.health.check.duration")
                .with_unit("s")
                .build(),
            configuration_reloads: meter
                .u64_counter("telchar.configuration.reloads")
                .with_unit("{reload}")
                .build(),
            configuration_reload_duration: meter
                .f64_histogram("telchar.configuration.reload.duration")
                .with_unit("s")
                .build(),
            configuration_reload_static_ssh_added: meter
                .u64_histogram("telchar.configuration.reload.static_ssh.added")
                .with_unit("{host}")
                .build(),
            configuration_reload_static_ssh_removed: meter
                .u64_histogram("telchar.configuration.reload.static_ssh.removed")
                .with_unit("{host}")
                .build(),
            cache_substitutions: meter
                .u64_counter("telchar.cache.substitutions")
                .with_unit("{attempt}")
                .build(),
            cache_substitution_duration: meter
                .f64_histogram("telchar.cache.substitution.duration")
                .with_unit("s")
                .build(),
            publication_wait_failures: meter
                .u64_counter("telchar.post_build_hook.wait_failures")
                .with_unit("{request}")
                .build(),
            post_build_hook_runs: meter
                .u64_counter("telchar.post_build_hook.runs")
                .with_unit("{attempt}")
                .build(),
            post_build_hook_duration: meter
                .f64_histogram("telchar.post_build_hook.duration")
                .with_unit("s")
                .build(),
            hook_delivery_pending: meter
                .u64_gauge("telchar.post_build_hook.pending")
                .with_unit("{hook}")
                .build(),
            hook_delivery_oldest_age: meter
                .f64_gauge("telchar.post_build_hook.oldest_age")
                .with_unit("s")
                .build(),
            hook_delivery_abandoned: meter
                .u64_counter("telchar.post_build_hook.abandoned")
                .with_unit("{hook}")
                .build(),
            store_validations: meter
                .u64_counter("telchar.store.validations")
                .with_unit("{validation}")
                .build(),
            store_validation_duration: meter
                .f64_histogram("telchar.store.validation.duration")
                .with_unit("s")
                .build(),
            transfer_active: meter
                .u64_gauge("telchar.transfer.active")
                .with_unit("{transfer}")
                .build(),
            transfer_objects: meter
                .u64_counter("telchar.transfer.objects")
                .with_unit("{object}")
                .build(),
            transfer_bytes: meter
                .u64_counter("telchar.transfer.bytes")
                .with_unit("By")
                .build(),
            transfer_object_size: meter
                .u64_histogram("telchar.transfer.object.size")
                .with_unit("By")
                .build(),
            transfer_duration: meter
                .f64_histogram("telchar.transfer.duration")
                .with_unit("s")
                .build(),
            transfer_rejections: meter
                .u64_counter("telchar.transfer.rejections")
                .with_unit("{rejection}")
                .build(),
            transfer_failures: meter
                .u64_counter("telchar.transfer.failures")
                .with_unit("{failure}")
                .build(),
            recovery_attempts: meter
                .u64_counter("telchar.recovery.attempts")
                .with_unit("{attempt}")
                .build(),
            recovery_duration: meter
                .f64_histogram("telchar.recovery.duration")
                .with_unit("s")
                .build(),
            recovery_outcomes: meter
                .u64_counter("telchar.recovery.outcomes")
                .with_unit("{build}")
                .build(),
            recovery_monitoring: meter
                .u64_gauge("telchar.recovery.monitoring")
                .with_unit("{build}")
                .build(),
            nomad_submissions: meter
                .u64_counter("telchar.nomad.submissions")
                .with_unit("{submission}")
                .build(),
            nomad_submission_duration: meter
                .f64_histogram("telchar.nomad.submission.duration")
                .with_unit("s")
                .build(),
            nomad_pending: meter
                .u64_gauge("telchar.nomad.pending")
                .with_unit("{allocation}")
                .build(),
            nomad_placement_duration: meter
                .f64_histogram("telchar.nomad.placement.duration")
                .with_unit("s")
                .build(),
            nomad_executions: meter
                .u64_counter("telchar.nomad.executions")
                .with_unit("{execution}")
                .build(),
            nomad_execution_duration: meter
                .f64_histogram("telchar.nomad.execution.duration")
                .with_unit("s")
                .build(),
            nomad_callback_connections: meter
                .u64_gauge("telchar.nomad.callback.connections")
                .with_unit("{connection}")
                .build(),
            nomad_callback_outcomes: meter
                .u64_counter("telchar.nomad.callback.outcomes")
                .with_unit("{connection}")
                .build(),
        }
    })
}

fn gauge_state() -> &'static Mutex<GaugeState> {
    static STATE: OnceLock<Mutex<GaugeState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(GaugeState::default()))
}

fn seconds(duration: Duration) -> f64 {
    duration.as_secs_f64()
}

pub fn io_failure_class(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::TimedOut => "timeout",
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput => "validation",
        std::io::ErrorKind::NotFound => "missing",
        std::io::ErrorKind::PermissionDenied => "permission",
        std::io::ErrorKind::WouldBlock => "capacity",
        std::io::ErrorKind::Interrupted => "cancelled",
        std::io::ErrorKind::UnexpectedEof
        | std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::ConnectionRefused
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::NotConnected => "transport",
        _ => "internal",
    }
}

fn backend_attributes(name: &str, kind: &str) -> [KeyValue; 2] {
    [
        KeyValue::new("backend.name", name.to_owned()),
        KeyValue::new("backend.kind", kind.to_owned()),
    ]
}

pub fn record_service_session_limit(limit: u64) {
    instruments().service_session_limit.record(limit, &[]);
}

pub fn session_rejected(reason: &str) {
    instruments()
        .service_session_rejections
        .add(1, &[KeyValue::new("reason", reason.to_owned())]);
}

pub fn session_started() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.service_sessions = state.service_sessions.saturating_add(1);
    instruments()
        .service_sessions
        .record(state.service_sessions, &[]);
}

pub fn session_finished() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.service_sessions = state.service_sessions.saturating_sub(1);
    instruments()
        .service_sessions
        .record(state.service_sessions, &[]);
}

pub fn build_admitted(build_mode: &str, fixed_output: bool, output_count: usize) {
    let attributes = [
        KeyValue::new("build_mode", build_mode.to_owned()),
        KeyValue::new("fixed_output", fixed_output),
    ];
    instruments().build_requests.add(1, &attributes);
    instruments()
        .build_output_count
        .record(output_count as u64, &attributes);
}

pub fn direct_store_failure_response(continued: bool) {
    instruments().direct_store_failure_responses.add(
        1,
        &[KeyValue::new(
            "continuation",
            if continued { "continued" } else { "stopped" },
        )],
    );
}

pub fn build_request_finished(duration: Duration, outcome: &str, failure_class: Option<&str>) {
    let mut attributes = vec![KeyValue::new("outcome", outcome.to_owned())];
    if let Some(failure_class) = failure_class {
        attributes.push(KeyValue::new("failure_class", failure_class.to_owned()));
    }
    instruments()
        .build_request_duration
        .record(seconds(duration), &attributes);
}

pub fn build_execution_finished(duration: Duration, outcome: &str, failure_class: Option<&str>) {
    let mut attributes = vec![KeyValue::new("outcome", outcome.to_owned())];
    if let Some(failure_class) = failure_class {
        attributes.push(KeyValue::new("failure_class", failure_class.to_owned()));
    }
    instruments().build_executions.add(1, &attributes);
    instruments()
        .build_execution_duration
        .record(seconds(duration), &attributes);
}

pub fn shared_build_leader() {
    instruments().shared_build_leaders.add(1, &[]);
}

pub fn shared_build_follower() {
    instruments().shared_build_followers.add(1, &[]);
}

pub fn shared_build_reused_result() {
    instruments().shared_build_reused_results.add(1, &[]);
}

pub fn shared_build_in_flight_started() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_in_flight = state.shared_build_in_flight.saturating_add(1);
    instruments()
        .shared_build_in_flight
        .record(state.shared_build_in_flight, &[]);
}

pub fn shared_build_in_flight_finished() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_in_flight = state.shared_build_in_flight.saturating_sub(1);
    instruments()
        .shared_build_in_flight
        .record(state.shared_build_in_flight, &[]);
}

pub fn shared_build_follower_wait_started() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_waiting_followers = state.shared_build_waiting_followers.saturating_add(1);
    instruments()
        .shared_build_waiting_followers
        .record(state.shared_build_waiting_followers, &[]);
}

pub fn shared_build_follower_wait_finished(duration: Duration, outcome: &str) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_waiting_followers = state.shared_build_waiting_followers.saturating_sub(1);
    instruments()
        .shared_build_waiting_followers
        .record(state.shared_build_waiting_followers, &[]);
    instruments().shared_build_follower_wait_duration.record(
        seconds(duration),
        &[KeyValue::new("outcome", outcome.to_owned())],
    );
}

pub fn record_shared_build_operational_counts(
    counts: crate::persistence::SharedBuildOperationalCounts,
) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_queue_depth = counts.queued;
    state.shared_build_active = counts.running;
    state.shared_build_collecting = counts.collecting;
    instruments()
        .shared_build_queue_depth
        .record(counts.queued, &[]);
    instruments()
        .shared_build_active
        .record(counts.running, &[]);
    instruments()
        .shared_build_collecting
        .record(counts.collecting, &[]);
}

pub fn shared_build_started() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_started();
    instruments()
        .shared_build_active
        .record(state.shared_build_active, &[]);
}

pub fn shared_build_collecting() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_collecting();
    instruments()
        .shared_build_active
        .record(state.shared_build_active, &[]);
    instruments()
        .shared_build_collecting
        .record(state.shared_build_collecting, &[]);
}

pub fn shared_build_finished(previous_state: crate::persistence::SharedBuildState) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_finished(previous_state);
    instruments()
        .shared_build_active
        .record(state.shared_build_active, &[]);
    instruments()
        .shared_build_collecting
        .record(state.shared_build_collecting, &[]);
}

pub fn shared_build_live_logs_truncated(dropped_bytes: u64) {
    instruments().shared_build_live_log_truncations.add(1, &[]);
    instruments()
        .shared_build_live_log_dropped_bytes
        .add(dropped_bytes, &[]);
}

pub fn shared_build_enqueued() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_queue_depth = state.shared_build_queue_depth.saturating_add(1);
    instruments()
        .shared_build_queue_depth
        .record(state.shared_build_queue_depth, &[]);
}

pub fn shared_build_admitted(wait: Duration) {
    shared_build_left_queue();
    instruments().shared_build_queue_admissions.add(1, &[]);
    instruments()
        .shared_build_queue_wait_duration
        .record(seconds(wait), &[]);
}

pub fn shared_build_left_queue() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.shared_build_queue_depth = state.shared_build_queue_depth.saturating_sub(1);
    instruments()
        .shared_build_queue_depth
        .record(state.shared_build_queue_depth, &[]);
}

pub fn backend_configured(name: &str, kind: &str, limit: u64, capacity_class: &'static str) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = state
        .backend_permits
        .entry((name.to_owned(), capacity_class))
        .or_insert((kind.to_owned(), 0, limit, 0));
    entry.2 = limit;
    let attributes = capacity_attributes(name, kind, capacity_class);
    instruments()
        .backend_permits_active
        .record(entry.1, &attributes);
    instruments()
        .backend_permits_limit
        .record(limit, &attributes);
}

pub fn configuration_reload(
    duration: Duration,
    outcome: &str,
    failure_class: Option<&str>,
    changes: Option<crate::service::config::StaticSshReloadChanges>,
) {
    let mut attributes = vec![KeyValue::new("outcome", outcome.to_owned())];
    if let Some(failure_class) = failure_class {
        attributes.push(KeyValue::new("failure_class", failure_class.to_owned()));
    }
    instruments().configuration_reloads.add(1, &attributes);
    instruments()
        .configuration_reload_duration
        .record(seconds(duration), &attributes);
    if let Some(changes) = changes {
        instruments()
            .configuration_reload_static_ssh_added
            .record(changes.added as u64, &[]);
        instruments()
            .configuration_reload_static_ssh_removed
            .record(changes.removed as u64, &[]);
    }
}

pub fn static_ssh_health_check(duration: Duration, outcome: &str) {
    let attributes = [KeyValue::new("outcome", outcome.to_owned())];
    instruments().static_ssh_health_checks.add(1, &attributes);
    instruments()
        .static_ssh_health_check_duration
        .record(seconds(duration), &attributes);
}

pub fn record_static_ssh_health(ready: u64, unavailable: u64) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.static_ssh_health = (ready, unavailable);
    instruments().static_ssh_available.record(ready, &[]);
    instruments()
        .static_ssh_unavailable
        .record(unavailable, &[]);
}

pub fn backend_selection(
    name: Option<&str>,
    kind: Option<&str>,
    outcome: &str,
    failure_class: Option<&str>,
) {
    let mut attributes = vec![KeyValue::new("outcome", outcome.to_owned())];
    if let (Some(name), Some(kind)) = (name, kind) {
        attributes.extend(backend_attributes(name, kind));
    }
    if let Some(failure_class) = failure_class {
        attributes.push(KeyValue::new("failure_class", failure_class.to_owned()));
    }
    instruments().backend_selections.add(1, &attributes);
}

pub fn backend_permit_wait_started(name: &str, kind: &str, capacity_class: &'static str) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = state
        .backend_permits
        .entry((name.to_owned(), capacity_class))
        .or_insert_with(|| (kind.to_owned(), 0, 0, 0));
    entry.3 = entry.3.saturating_add(1);
    instruments()
        .backend_permits_waiting
        .record(entry.3, &capacity_attributes(name, kind, capacity_class));
}

pub fn backend_permit_wait_finished(name: &str, kind: &str, capacity_class: &'static str) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = state
        .backend_permits
        .entry((name.to_owned(), capacity_class))
        .or_insert_with(|| (kind.to_owned(), 0, 0, 0));
    entry.3 = entry.3.saturating_sub(1);
    instruments()
        .backend_permits_waiting
        .record(entry.3, &capacity_attributes(name, kind, capacity_class));
}

pub fn backend_permit_acquired(
    name: &str,
    kind: &str,
    wait: Duration,
    capacity_class: &'static str,
) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = state
        .backend_permits
        .entry((name.to_owned(), capacity_class))
        .or_insert_with(|| (kind.to_owned(), 0, 0, 0));
    entry.1 = entry.1.saturating_add(1);
    let attributes = capacity_attributes(name, kind, capacity_class);
    instruments()
        .backend_permits_active
        .record(entry.1, &attributes);
    instruments()
        .backend_permit_wait_duration
        .record(seconds(wait), &attributes);
}

pub fn backend_permit_released(name: &str, kind: &str, capacity_class: &'static str) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = state
        .backend_permits
        .entry((name.to_owned(), capacity_class))
        .or_insert_with(|| (kind.to_owned(), 0, 0, 0));
    entry.1 = entry.1.saturating_sub(1);
    instruments()
        .backend_permits_active
        .record(entry.1, &capacity_attributes(name, kind, capacity_class));
}

pub fn backend_execution_finished(
    name: &str,
    kind: &str,
    duration: Duration,
    outcome: &str,
    failure_class: Option<&str>,
) {
    let mut attributes = backend_attributes(name, kind).to_vec();
    attributes.push(KeyValue::new("outcome", outcome.to_owned()));
    if let Some(failure_class) = failure_class {
        attributes.push(KeyValue::new("failure_class", failure_class.to_owned()));
    }
    instruments().backend_executions.add(1, &attributes);
    instruments()
        .backend_execution_duration
        .record(seconds(duration), &attributes);
}

pub fn cache_substitution_finished(duration: Duration, outcome: &str) {
    let attributes = [KeyValue::new("outcome", outcome.to_owned())];
    instruments().cache_substitutions.add(1, &attributes);
    instruments()
        .cache_substitution_duration
        .record(seconds(duration), &attributes);
}

pub fn publication_wait_failed(policy: crate::service::hook_delivery::PublicationFailure) {
    let outcome = match policy {
        crate::service::hook_delivery::PublicationFailure::Warn => "warn",
        crate::service::hook_delivery::PublicationFailure::Fail => "fail",
    };
    instruments()
        .publication_wait_failures
        .add(1, &[KeyValue::new("outcome", outcome)]);
}

pub fn post_build_hook_finished(duration: Duration, outcome: &str) {
    let attributes = [KeyValue::new("outcome", outcome.to_owned())];
    instruments().post_build_hook_runs.add(1, &attributes);
    instruments()
        .post_build_hook_duration
        .record(seconds(duration), &attributes);
}

pub fn hook_delivery_backlog(pending: u64, oldest_age: f64) {
    instruments().hook_delivery_pending.record(pending, &[]);
    instruments()
        .hook_delivery_oldest_age
        .record(oldest_age, &[]);
}

pub fn hook_delivery_abandoned(failure_class: &'static str) {
    instruments()
        .hook_delivery_abandoned
        .add(1, &[KeyValue::new("failure_class", failure_class)]);
}

pub fn store_validation_finished(duration: Duration, outcome: &str, authority: &str) {
    let attributes = [
        KeyValue::new("outcome", outcome.to_owned()),
        KeyValue::new("authority", authority.to_owned()),
    ];
    instruments().store_validations.add(1, &attributes);
    instruments()
        .store_validation_duration
        .record(seconds(duration), &attributes);
}

fn transfer_attributes(direction: &str, purpose: &str, transport: &str) -> [KeyValue; 3] {
    [
        KeyValue::new("direction", direction.to_owned()),
        KeyValue::new("purpose", purpose.to_owned()),
        KeyValue::new("transport", transport.to_owned()),
    ]
}

pub fn transfer_started(direction: &str, purpose: &str, transport: &str) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (
        direction.to_owned(),
        purpose.to_owned(),
        transport.to_owned(),
    );
    let active = state.transfer_active.entry(key).or_default();
    *active = active.saturating_add(1);
    instruments()
        .transfer_active
        .record(*active, &transfer_attributes(direction, purpose, transport));
}

pub fn transfer_finished(
    direction: &str,
    purpose: &str,
    transport: &str,
    bytes: u64,
    duration: Duration,
) {
    transfer_left(direction, purpose, transport);
    let attributes = transfer_attributes(direction, purpose, transport);
    instruments().transfer_objects.add(1, &attributes);
    instruments().transfer_bytes.add(bytes, &attributes);
    instruments()
        .transfer_object_size
        .record(bytes, &attributes);
    instruments()
        .transfer_duration
        .record(seconds(duration), &attributes);
}

pub fn transfer_failed(
    direction: &str,
    purpose: &str,
    transport: &str,
    failure_class: &str,
    duration: Duration,
) {
    transfer_left(direction, purpose, transport);
    let mut attributes = transfer_attributes(direction, purpose, transport).to_vec();
    attributes.push(KeyValue::new("failure_class", failure_class.to_owned()));
    instruments().transfer_failures.add(1, &attributes);
    instruments()
        .transfer_duration
        .record(seconds(duration), &attributes);
}

fn transfer_left(direction: &str, purpose: &str, transport: &str) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (
        direction.to_owned(),
        purpose.to_owned(),
        transport.to_owned(),
    );
    let active = state.transfer_active.entry(key).or_default();
    *active = active.saturating_sub(1);
    instruments()
        .transfer_active
        .record(*active, &transfer_attributes(direction, purpose, transport));
}

pub fn transfer_rejected(direction: &str, reason: &str) {
    instruments().transfer_rejections.add(
        1,
        &[
            KeyValue::new("direction", direction.to_owned()),
            KeyValue::new("reason", reason.to_owned()),
        ],
    );
}

pub fn recovery_started(operation: &str) {
    instruments()
        .recovery_attempts
        .add(1, &[KeyValue::new("operation", operation.to_owned())]);
}

pub fn recovery_finished(
    operation: &str,
    duration: Duration,
    succeeded: usize,
    failed: usize,
    monitoring: usize,
) {
    let operation_attribute = KeyValue::new("operation", operation.to_owned());
    instruments().recovery_duration.record(
        seconds(duration),
        std::slice::from_ref(&operation_attribute),
    );
    for (outcome, count) in [
        ("succeeded", succeeded),
        ("failed", failed),
        ("monitoring", monitoring),
    ] {
        if count > 0 {
            instruments().recovery_outcomes.add(
                u64::try_from(count).unwrap_or(u64::MAX),
                &[
                    operation_attribute.clone(),
                    KeyValue::new("outcome", outcome),
                ],
            );
        }
    }
}

pub fn recovery_failed(operation: &str, duration: Duration, failure_class: &str) {
    let attributes = [
        KeyValue::new("operation", operation.to_owned()),
        KeyValue::new("outcome", "failed"),
        KeyValue::new("failure_class", failure_class.to_owned()),
    ];
    instruments().recovery_outcomes.add(1, &attributes);
    instruments()
        .recovery_duration
        .record(seconds(duration), &attributes);
}

pub fn recovery_monitoring_changed(delta: i64) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.recovery_monitoring = state.recovery_monitoring.saturating_add_signed(delta);
    instruments()
        .recovery_monitoring
        .record(state.recovery_monitoring, &[]);
}

pub fn nomad_submission_finished(
    backend: &str,
    resource_profile: &str,
    priority: u8,
    duration: Duration,
    outcome: &str,
) {
    let attributes = [
        KeyValue::new("backend.name", backend.to_owned()),
        KeyValue::new("resource.profile", resource_profile.to_owned()),
        KeyValue::new("nomad.priority", i64::from(priority)),
        KeyValue::new("outcome", outcome.to_owned()),
    ];
    instruments().nomad_submissions.add(1, &attributes);
    instruments()
        .nomad_submission_duration
        .record(seconds(duration), &attributes);
}

pub fn nomad_pending_changed(backend: &str, delta: i64) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let pending = state.nomad_pending.entry(backend.to_owned()).or_default();
    *pending = pending.saturating_add_signed(delta);
    instruments().nomad_pending.record(
        *pending,
        &[KeyValue::new("backend.name", backend.to_owned())],
    );
}

pub fn nomad_placed(backend: &str, duration: Duration) {
    instruments().nomad_placement_duration.record(
        seconds(duration),
        &[KeyValue::new("backend.name", backend.to_owned())],
    );
}

pub fn nomad_execution_finished(backend: &str, duration: Duration, outcome: &str) {
    let attributes = [
        KeyValue::new("backend.name", backend.to_owned()),
        KeyValue::new("outcome", outcome.to_owned()),
    ];
    instruments().nomad_executions.add(1, &attributes);
    instruments()
        .nomad_execution_duration
        .record(seconds(duration), &attributes);
}

pub fn nomad_callback_started() {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.nomad_callback_connections = state.nomad_callback_connections.saturating_add(1);
    instruments()
        .nomad_callback_connections
        .record(state.nomad_callback_connections, &[]);
}

pub fn nomad_callback_finished(outcome: &str) {
    let mut state = gauge_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.nomad_callback_connections = state.nomad_callback_connections.saturating_sub(1);
    instruments()
        .nomad_callback_connections
        .record(state.nomad_callback_connections, &[]);
    instruments()
        .nomad_callback_outcomes
        .add(1, &[KeyValue::new("outcome", outcome.to_owned())]);
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::GaugeState;
    use crate::persistence::SharedBuildState;

    #[test]
    fn durable_shared_build_gauges_follow_committed_state_transitions() {
        let mut state = GaugeState::default();

        state.shared_build_started();
        assert_eq!(state.shared_build_active, 1);
        assert_eq!(state.shared_build_collecting, 0);

        state.shared_build_collecting();
        assert_eq!(state.shared_build_active, 0);
        assert_eq!(state.shared_build_collecting, 1);

        state.shared_build_finished(SharedBuildState::Collecting);
        assert_eq!(state.shared_build_active, 0);
        assert_eq!(state.shared_build_collecting, 0);
    }

    #[test]
    fn backend_permit_gauges_keep_capacity_classes_independent_across_reload() {
        use super::*;
        let name = "capacity-class-test";
        backend_configured(name, "local", 1, "ordinary");
        backend_configured(name, "local", 4, "trivial");
        backend_permit_acquired(name, "local", Duration::ZERO, "ordinary");
        backend_permit_acquired(name, "local", Duration::ZERO, "trivial");
        backend_permit_acquired(name, "local", Duration::ZERO, "trivial");
        backend_configured(name, "local", 4, "trivial");
        {
            let state = gauge_state().lock().unwrap();
            assert_eq!(state.backend_permits[&(name.to_owned(), "ordinary")].1, 1);
            assert_eq!(state.backend_permits[&(name.to_owned(), "ordinary")].2, 1);
            assert_eq!(state.backend_permits[&(name.to_owned(), "trivial")].1, 2);
            assert_eq!(state.backend_permits[&(name.to_owned(), "trivial")].2, 4);
        }
        backend_permit_released(name, "local", "ordinary");
        backend_permit_released(name, "local", "trivial");
        backend_permit_released(name, "local", "trivial");
    }

    #[test]
    fn failed_claim_does_not_change_running_or_collecting_gauges() {
        let mut state = GaugeState::default();

        state.shared_build_finished(SharedBuildState::Claimed);

        assert_eq!(state.shared_build_active, 0);
        assert_eq!(state.shared_build_collecting, 0);
    }
}

pub fn emit_smoke_metrics() {
    drop(TrivialLocalExecution::start(
        crate::build::TrivialBuildReason::PreferLocalBuild,
    ));
    drop(TrivialLocalExecution::start(
        crate::build::TrivialBuildReason::Builtin,
    ));
    input_supplied("static_ssh", "smoke", "substituters", 17);
    input_supplied("static_ssh", "smoke", "gateway", 23);
    input_supplied("nomad", "smoke", "substituters", 31);
    input_supplied("nomad", "smoke", "gateway", 47);
    record_service_session_limit(8);
    session_rejected("capacity");
    session_started();
    session_finished();
    build_admitted("normal", false, 1);
    build_request_finished(Duration::from_millis(20), "succeeded", None);
    build_execution_finished(Duration::from_millis(15), "succeeded", None);
    shared_build_leader();
    shared_build_follower();
    shared_build_reused_result();
    shared_build_live_logs_truncated(4);
    shared_build_in_flight_started();
    shared_build_follower_wait_started();
    shared_build_follower_wait_finished(Duration::from_millis(3), "succeeded");
    shared_build_in_flight_finished();
    record_shared_build_operational_counts(crate::persistence::SharedBuildOperationalCounts {
        queued: 1,
        running: 1,
        collecting: 1,
    });
    shared_build_enqueued();
    shared_build_admitted(Duration::from_millis(5));
    backend_configured("smoke", "local", 2, "ordinary");
    backend_selection(Some("smoke"), Some("local"), "selected", None);
    backend_permit_wait_started("smoke", "local", "ordinary");
    backend_permit_wait_finished("smoke", "local", "ordinary");
    backend_permit_acquired("smoke", "local", Duration::from_millis(2), "ordinary");
    backend_permit_released("smoke", "local", "ordinary");
    backend_execution_finished(
        "smoke",
        "local",
        Duration::from_millis(10),
        "succeeded",
        None,
    );
    record_static_ssh_health(1, 1);
    static_ssh_health_check(Duration::from_millis(1), "ready");
    configuration_reload(
        Duration::from_millis(2),
        "succeeded",
        None,
        Some(crate::service::config::StaticSshReloadChanges {
            added: 1,
            removed: 1,
        }),
    );
    cache_substitution_finished(Duration::from_millis(1), "miss");
    post_build_hook_finished(Duration::from_millis(1), "succeeded");
    store_validation_finished(Duration::from_millis(1), "succeeded", "input_addressed");
    transfer_started("outbound", "output", "smoke");
    transfer_finished(
        "outbound",
        "output",
        "smoke",
        1024,
        Duration::from_millis(1),
    );
    transfer_started("inbound", "output", "smoke");
    transfer_failed(
        "inbound",
        "output",
        "smoke",
        "protocol",
        Duration::from_millis(1),
    );
    transfer_rejected("inbound", "limit");
    recovery_started("startup");
    recovery_finished("startup", Duration::from_millis(2), 1, 1, 1);
    recovery_monitoring_changed(1);
    recovery_monitoring_changed(-1);
    nomad_submission_finished(
        "smoke",
        "default",
        50,
        Duration::from_millis(1),
        "succeeded",
    );
    nomad_pending_changed("smoke", 1);
    nomad_placed("smoke", Duration::from_millis(3));
    nomad_pending_changed("smoke", -1);
    speculative_started();
    speculative_finished(true, Some(0.25));
    speculative_finished(false, None);
    nomad_execution_finished("smoke", Duration::from_millis(9), "succeeded");
    nomad_callback_started();
    nomad_callback_finished("succeeded");
}

/// Replaces sampled autoscaling demand/capacity after a successful complete read.
pub fn refresh_autoscaling(
    database: &(impl crate::persistence::DatabaseSource + ?Sized),
    backends: &crate::backend::routing::ConfiguredBackends,
) -> std::io::Result<()> {
    autoscaling::refresh(database, backends)
}

fn capacity_attributes(name: &str, kind: &str, capacity_class: &'static str) -> Vec<KeyValue> {
    let mut attributes = backend_attributes(name, kind).to_vec();
    attributes.push(KeyValue::new("capacity_class", capacity_class));
    attributes
}

pub(crate) struct TrivialLocalExecution {
    reason: crate::build::TrivialBuildReason,
    started: std::time::Instant,
}

impl TrivialLocalExecution {
    pub(crate) fn start(reason: crate::build::TrivialBuildReason) -> Self {
        instruments()
            .trivial_local_builds
            .add(1, &[KeyValue::new("reason", reason.as_str())]);
        Self {
            reason,
            started: std::time::Instant::now(),
        }
    }
}

impl Drop for TrivialLocalExecution {
    fn drop(&mut self) {
        instruments().trivial_local_duration.record(
            seconds(self.started.elapsed()),
            &[KeyValue::new("reason", self.reason.as_str())],
        );
    }
}

/// Successfully supplied inputs only; preexisting valid paths are excluded.
/// Bytes are admitted uncompressed NAR sizes, not cache wire/compression bytes.
pub fn input_supplied(
    backend_kind: &'static str,
    backend_name: &str,
    source: &'static str,
    nar_bytes: u64,
) {
    let attributes = [
        KeyValue::new("backend_kind", backend_kind),
        KeyValue::new("backend_name", backend_name.to_owned()),
        KeyValue::new("source", source),
    ];
    instruments().input_paths.add(1, &attributes);
    instruments().input_nar_bytes.add(nar_bytes, &attributes);
}

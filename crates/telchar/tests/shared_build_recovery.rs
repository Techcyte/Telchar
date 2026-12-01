//! Tests shared build recovery contracts and failure boundaries, including claim.

use telchar_test_support::postgres::PostgresFixture;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::Duration;

use telchar::backend::{BackendCapabilities, BackendKind};
use telchar::persistence::{SharedBuild, SharedBuildState};
use telchar::shared_build::recovery::{
    AdoptedExecution, RecoveryBackend, SharedBuildOutputStore, reconcile_active_shared_builds,
};

const DERIVATION: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-recovery.drv";
const OUTPUT: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-recovery";

#[derive(Default)]
struct OutputStore {
    valid: BTreeSet<String>,
    checked: Vec<String>,
    validation_failure: bool,
    expire_on_retention: bool,
    discarded: Vec<String>,
    hook: Option<telchar::service::output_hook::OutputHook>,
    validated: bool,
    hooked: bool,
}

impl SharedBuildOutputStore for OutputStore {
    fn run_output_hook(&mut self, outputs: &[String]) -> io::Result<()> {
        assert!(self.validated, "hook preceded validation");
        self.hooked = true;
        match &self.hook {
            Some(hook) => hook.run(outputs),
            None => Ok(()),
        }
    }
    fn retain_outputs(
        &mut self,
        database: &dyn telchar::persistence::DatabaseSource,
        build: &SharedBuild,
        _: Duration,
    ) -> io::Result<()> {
        assert!(!self.hooked, "retention must precede the output hook");
        if self.expire_on_retention {
            let attempt =
                telchar::persistence::read_shared_build_attempt(database, &build.derivation_path)
                    .unwrap()
                    .unwrap();
            let database = database.database().map_err(io::Error::other)?;
            database.connection().map_err(io::Error::other)?.execute(
                "UPDATE speculative_deadlines SET deadline = clock_timestamp() - interval '1 second' WHERE attempt_id = $1", &[&attempt.attempt_id],
            ).map_err(io::Error::other)?;
        }
        Ok(())
    }
    fn discard_outputs(
        &mut self,
        _: &dyn telchar::persistence::DatabaseSource,
        build: &SharedBuild,
    ) -> io::Result<()> {
        self.discarded
            .extend(build.expected_outputs.iter().cloned());
        Ok(())
    }

    fn validate_outputs(&mut self, _: &telchar::build::BuildRequest) -> io::Result<()> {
        self.validated = true;
        if self.validation_failure {
            Err(io::Error::other("output authority rejected"))
        } else {
            Ok(())
        }
    }
    fn protect_hook_delivery(
        &mut self,
        database: &dyn telchar::persistence::DatabaseSource,
        build: &SharedBuild,
    ) -> io::Result<()> {
        assert!(
            self.hooked,
            "publication protection preceded the output hook"
        );
        for root in
            telchar::persistence::prepare_post_build_hook_roots(database, &build.derivation_path)
                .map_err(io::Error::other)?
        {
            telchar::persistence::retain_post_build_hook_root(database, &root)
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    fn contains_all(&mut self, outputs: &[String]) -> io::Result<bool> {
        self.checked.extend(outputs.iter().cloned());
        Ok(outputs.iter().all(|output| self.valid.contains(output)))
    }
}

#[derive(Default)]
struct Backends {
    capabilities: BTreeMap<String, (BackendKind, BackendCapabilities)>,
    recovered_outputs: Vec<String>,
    recovery_result: bool,
    recovery_error: Option<io::ErrorKind>,
    adopted: Vec<String>,
    adoption: Option<AdoptedExecution>,
    cancelled: Vec<String>,
    cleanup_complete: bool,
}

impl RecoveryBackend for Backends {
    fn capabilities(&self, backend_name: &str) -> Option<(BackendKind, BackendCapabilities)> {
        self.capabilities.get(backend_name).copied()
    }

    fn recover_outputs(&mut self, build: &SharedBuild) -> io::Result<bool> {
        self.recovered_outputs.push(build.backend_name.clone());
        match self.recovery_error {
            Some(kind) => Err(io::Error::new(kind, "output recovery failed")),
            None => Ok(self.recovery_result),
        }
    }

    fn cancel(&mut self, build: &SharedBuild) -> io::Result<bool> {
        self.cancelled
            .push(build.backend_execution_id.clone().unwrap());
        Ok(self.cleanup_complete)
    }

    fn adopt(&mut self, build: &SharedBuild) -> io::Result<AdoptedExecution> {
        self.adopted.push(
            build
                .backend_execution_id
                .clone()
                .expect("adoptable execution has durable identity"),
        );
        Ok(self.adoption.unwrap_or(AdoptedExecution::Monitoring))
    }
}

#[path = "support/build_request.rs"]
mod build_request;

fn recovery_request() -> telchar::build::BuildRequest {
    let mut value = serde_json::to_value(build_request::admitted_request()).unwrap();
    value["derivation_path"] = serde_json::json!(DERIVATION.as_bytes());
    value["expected_outputs"] = serde_json::json!([[b"out".as_slice(), OUTPUT.as_bytes()]]);
    value["output_authorities"][0]["path"] = serde_json::json!(OUTPUT.as_bytes());
    value["environment"][1][1] = serde_json::json!(b"recovery".as_slice());
    value["environment"][2][1] = serde_json::json!(OUTPUT.as_bytes());
    serde_json::from_value(value).unwrap()
}

fn claim(
    fixture: &PostgresFixture,
    backend_name: &str,
    backend_kind: BackendKind,
    backend_execution_id: Option<&str>,
) {
    let request = recovery_request();
    telchar::persistence::claim_shared_build_with_request(
        fixture.url(),
        DERIVATION,
        &request.shared_build_digest(),
        backend_name,
        backend_kind,
        backend_kind.capabilities(),
        backend_execution_id,
        &[OUTPUT],
        &request,
    )
    .expect("shared build claims");
}

#[test]
fn provisional_recovery_waits_promotes_or_discards_before_retaining_outputs() {
    for (case, (parent_succeeds, expired)) in
        [(true, false), (false, false), (true, true), (true, false)]
            .into_iter()
            .enumerate()
    {
        let mut fixture = PostgresFixture::start();
        telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
        let parent = "/nix/store/11111111111111111111111111111111-parent.drv";
        telchar::persistence::claim_shared_build(
            fixture.url(),
            parent,
            &[1; 32],
            "ssh",
            BackendKind::StaticSsh,
            BackendKind::StaticSsh.capabilities(),
            None,
            &["/nix/store/22222222222222222222222222222222-parent"],
        )
        .unwrap();
        telchar::persistence::start_shared_build(fixture.url(), parent).unwrap();
        telchar::persistence::collect_shared_build(fixture.url(), parent).unwrap();
        claim(&fixture, "ssh", BackendKind::StaticSsh, None);
        telchar::persistence::start_shared_build(fixture.url(), DERIVATION).unwrap();
        let child_attempt =
            telchar::persistence::read_shared_build_attempt(fixture.url(), DERIVATION)
                .unwrap()
                .unwrap()
                .attempt_id;
        let parent_attempt = telchar::persistence::read_shared_build_attempt(fixture.url(), parent)
            .unwrap()
            .unwrap()
            .attempt_id;
        telchar::persistence::record_provisional_prerequisites(
            fixture.url(),
            child_attempt,
            &[parent_attempt],
        )
        .unwrap();
        telchar::persistence::record_speculative_deadline(
            fixture.url(),
            child_attempt,
            Duration::from_secs(3600),
        )
        .unwrap();
        telchar::persistence::collect_shared_build(fixture.url(), DERIVATION).unwrap();
        let retention = Duration::from_secs(3600);
        telchar::persistence::complete_shared_build_success(
            fixture.url(),
            DERIVATION,
            &serde_json::json!({"status": "built"}),
            retention,
        )
        .unwrap();
        fixture.restart();
        let mut outputs = OutputStore {
            valid: BTreeSet::from([OUTPUT.to_owned()]),
            ..Default::default()
        };
        let mut backends = Backends::default();
        let paths = [DERIVATION.to_owned()];
        let waiting = telchar::shared_build::recovery::reconcile_adopted_shared_builds(
            fixture.url(),
            retention,
            &paths,
            &mut outputs,
            &mut backends,
        )
        .expect("provisional recovery waits");
        assert_eq!(waiting.monitoring, 1);
        assert!(
            outputs.checked.is_empty(),
            "waiting outputs must not be considered cache success"
        );
        if parent_succeeds {
            telchar::persistence::complete_shared_build_success(
                fixture.url(),
                parent,
                &serde_json::json!({"status": "built"}),
                retention,
            )
            .unwrap();
        } else {
            telchar::persistence::complete_shared_build_failure(
                fixture.url(),
                parent,
                "output-validation-failure",
                &serde_json::json!({}),
                retention,
            )
            .unwrap();
        }
        if expired {
            fixture.connect().execute(
                "UPDATE speculative_deadlines SET deadline = transaction_timestamp() - interval '1 second' WHERE attempt_id = $1",
                &[&child_attempt],
            ).unwrap();
        }
        outputs.expire_on_retention = case == 3;
        let expired = expired || outputs.expire_on_retention;
        let resolved = telchar::shared_build::recovery::reconcile_adopted_shared_builds(
            fixture.url(),
            retention,
            &paths,
            &mut outputs,
            &mut backends,
        )
        .expect("prerequisite resolves recovery");
        let build = telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
            .unwrap()
            .unwrap();
        if parent_succeeds && !expired {
            assert_eq!(resolved.succeeded, 1);
            assert_eq!(build.state, SharedBuildState::Succeeded);
        } else {
            assert_eq!(resolved.failed, 1);
            assert_eq!(build.state, SharedBuildState::Failed);
            assert_eq!(
                build.failure_classification.as_deref(),
                Some(if expired {
                    "timeout"
                } else {
                    "dependency-failure"
                })
            );
            if case == 3 {
                assert_eq!(outputs.discarded, [OUTPUT]);
            } else {
                assert!(outputs.checked.is_empty());
            }
        }
        assert!(backends.recovered_outputs.is_empty());
        assert!(backends.adopted.is_empty());
    }
}

#[test]
fn running_dependent_recovery_adopts_exact_job_while_prerequisite_waits() {
    check_running_dependent_cleanup(false);
    check_running_dependent_cleanup(true);
}

#[test]
fn withdrawn_placement_recovery_never_adopts_placeholder_execution() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    claim(&fixture, "nomad", BackendKind::Nomad, Some("child-job"));
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION).unwrap();
    telchar::persistence::retry_shared_build(
        fixture.url(),
        DERIVATION,
        "child-job",
        "child-placement",
        "speculative-placement-withdrawn",
        &serde_json::json!({}),
    )
    .unwrap();
    let mut backends = Backends::default();
    let mut outputs = OutputStore::default();
    let result = telchar::shared_build::recovery::reconcile_adopted_shared_builds(
        fixture.url(),
        Duration::from_secs(3600),
        &[DERIVATION.into()],
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(result.failed, 1);
    assert!(backends.adopted.is_empty());
    assert!(backends.cancelled.is_empty());
    assert!(outputs.checked.is_empty());
}

#[test]
fn withdrawn_placement_waits_after_restart_and_expires_without_backend_access() {
    let mut fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let parent = "/nix/store/11111111111111111111111111111111-parent.drv";
    telchar::persistence::claim_shared_build(
        fixture.url(),
        parent,
        &[1; 32],
        "nomad",
        BackendKind::Nomad,
        BackendKind::Nomad.capabilities(),
        Some("parent-job"),
        &[OUTPUT],
    )
    .unwrap();
    telchar::persistence::start_shared_build(fixture.url(), parent).unwrap();
    telchar::persistence::collect_shared_build(fixture.url(), parent).unwrap();
    claim(&fixture, "nomad", BackendKind::Nomad, Some("child-job"));
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION).unwrap();
    let child = telchar::persistence::read_shared_build_attempt(fixture.url(), DERIVATION)
        .unwrap()
        .unwrap();
    let parent = telchar::persistence::read_shared_build_attempt(fixture.url(), parent)
        .unwrap()
        .unwrap();
    telchar::persistence::record_provisional_prerequisites(
        fixture.url(),
        child.attempt_id,
        &[parent.attempt_id],
    )
    .unwrap();
    telchar::persistence::record_speculative_deadline(
        fixture.url(),
        child.attempt_id,
        Duration::from_secs(300),
    )
    .unwrap();
    telchar::persistence::retry_shared_build(
        fixture.url(),
        DERIVATION,
        "child-job",
        "child-placement",
        "speculative-placement-withdrawn",
        &serde_json::json!({}),
    )
    .unwrap();
    fixture.restart();
    let mut backends = Backends::default();
    let mut outputs = OutputStore::default();
    let result = telchar::shared_build::recovery::reconcile_adopted_shared_builds(
        fixture.url(),
        Duration::from_secs(3600),
        &[DERIVATION.into()],
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(result.monitoring, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(
        telchar::persistence::read_provisional_prerequisites(fixture.url(), DERIVATION).unwrap(),
        telchar::persistence::PrerequisiteState::Waiting
    );
    fixture.connect().execute("UPDATE speculative_deadlines SET deadline = clock_timestamp() - interval '1 second'
        WHERE attempt_id IN (SELECT attempt_id FROM shared_build_attempts WHERE derivation_path = $1)", &[&DERIVATION]).unwrap();
    let result = telchar::shared_build::recovery::reconcile_adopted_shared_builds(
        fixture.url(),
        Duration::from_secs(3600),
        &[DERIVATION.into()],
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(result.failed, 1);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
            .unwrap()
            .unwrap()
            .failure_classification
            .as_deref(),
        Some("timeout")
    );
    assert!(backends.adopted.is_empty());
    assert!(backends.cancelled.is_empty());
    assert!(outputs.checked.is_empty());
}

fn check_running_dependent_cleanup(expired: bool) {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let parent = "/nix/store/11111111111111111111111111111111-parent.drv";
    telchar::persistence::claim_shared_build(
        fixture.url(),
        parent,
        &[1; 32],
        "nomad",
        BackendKind::Nomad,
        BackendKind::Nomad.capabilities(),
        Some("parent-job"),
        &[OUTPUT],
    )
    .unwrap();
    telchar::persistence::start_shared_build(fixture.url(), parent).unwrap();
    telchar::persistence::collect_shared_build(fixture.url(), parent).unwrap();
    claim(&fixture, "nomad", BackendKind::Nomad, Some("child-job"));
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION).unwrap();
    let child = telchar::persistence::read_shared_build_attempt(fixture.url(), DERIVATION)
        .unwrap()
        .unwrap();
    let parent = telchar::persistence::read_shared_build_attempt(fixture.url(), parent)
        .unwrap()
        .unwrap();
    telchar::persistence::record_provisional_prerequisites(
        fixture.url(),
        child.attempt_id,
        &[parent.attempt_id],
    )
    .unwrap();
    let mut backends = Backends::default();
    backends.capabilities.insert(
        "nomad".into(),
        (BackendKind::Nomad, BackendKind::Nomad.capabilities()),
    );
    let mut outputs = OutputStore::default();
    let result = telchar::shared_build::recovery::reconcile_adopted_shared_builds(
        fixture.url(),
        Duration::from_secs(3600),
        &[DERIVATION.into()],
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(backends.adopted, ["child-job"]);
    assert_eq!(result.monitoring, 1);
    assert!(outputs.checked.is_empty());
    if expired {
        telchar::persistence::record_speculative_deadline(
            fixture.url(),
            child.attempt_id,
            Duration::ZERO,
        )
        .unwrap();
    } else {
        telchar::persistence::complete_shared_build_failure(
            fixture.url(),
            &parent.derivation_path,
            "output-validation-failure",
            &serde_json::json!({}),
            Duration::from_secs(3600),
        )
        .unwrap();
    }
    let result = telchar::shared_build::recovery::reconcile_adopted_shared_builds(
        fixture.url(),
        Duration::from_secs(3600),
        &[DERIVATION.into()],
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(result.monitoring, 1);
    assert_eq!(backends.cancelled, ["child-job"]);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
            .unwrap()
            .unwrap()
            .state,
        SharedBuildState::Running
    );
    backends.cleanup_complete = true;
    let result = telchar::shared_build::recovery::reconcile_adopted_shared_builds(
        fixture.url(),
        Duration::from_secs(3600),
        &[DERIVATION.into()],
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(result.failed, 1);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
            .unwrap()
            .unwrap()
            .state,
        SharedBuildState::Failed
    );
    assert!(outputs.checked.is_empty());
}

#[test]
fn running_output_retention_cannot_create_request_before_collection() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    claim(&fixture, "nomad", BackendKind::Nomad, Some("job-running"));
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION).unwrap();
    let build = telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
        .unwrap()
        .unwrap();
    let attempt = telchar::persistence::read_shared_build_attempt(fixture.url(), DERIVATION)
        .unwrap()
        .unwrap();
    let mut outputs =
        telchar::shared_build::recovery::GatewaySharedBuildOutputStore::with_endpoint(None);
    assert!(
        outputs
            .retain_outputs(
                &telchar::persistence::Database::connect(fixture.url()).unwrap(),
                &build,
                Duration::from_secs(60)
            )
            .is_err()
    );
    assert!(
        telchar::persistence::read_build_request(
            fixture.url(),
            &format!("recovery-{}", attempt.attempt_id)
        )
        .unwrap()
        .is_none(),
        "running attempt acquired retention request before collection"
    );
}

#[test]
fn stale_output_retention_cannot_create_successor_request() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    claim(&fixture, "nomad", BackendKind::Nomad, Some("job-first"));
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION).unwrap();
    let predecessor = telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
        .unwrap()
        .unwrap();
    telchar::persistence::retry_shared_build(
        fixture.url(),
        DERIVATION,
        "job-first",
        "job-second",
        "infrastructure-lost",
        &serde_json::json!({}),
    )
    .unwrap();
    let successor = telchar::persistence::read_shared_build_attempt(fixture.url(), DERIVATION)
        .unwrap()
        .unwrap();
    let mut outputs =
        telchar::shared_build::recovery::GatewaySharedBuildOutputStore::with_endpoint(None);
    assert!(
        outputs
            .retain_outputs(
                &telchar::persistence::Database::connect(fixture.url()).unwrap(),
                &predecessor,
                Duration::from_secs(60)
            )
            .is_err()
    );
    assert!(
        telchar::persistence::read_build_request(
            fixture.url(),
            &format!("recovery-{}", successor.attempt_id)
        )
        .unwrap()
        .is_none(),
        "stale retention attributed request to successor"
    );
}

#[test]
fn recovery_traverses_monitoring_records_beyond_first_page() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    for index in 0..257 {
        let path = format!("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-recovery-{index:03}.drv");
        telchar::persistence::claim_shared_build(
            fixture.url(),
            &path,
            &[1; 32],
            "nomad",
            BackendKind::Nomad,
            BackendKind::Nomad.capabilities(),
            Some(&format!("job-{index}")),
            &[OUTPUT],
        )
        .unwrap();
        telchar::persistence::start_shared_build(fixture.url(), &path).unwrap();
        if index % 2 == 0 {
            telchar::persistence::collect_shared_build(fixture.url(), &path).unwrap();
        }
    }
    let mut outputs = OutputStore::default();
    let mut backends = Backends::default();
    backends.capabilities.insert(
        "nomad".into(),
        (BackendKind::Nomad, BackendKind::Nomad.capabilities()),
    );
    let outcome = reconcile_active_shared_builds(
        fixture.url(),
        Duration::from_secs(60),
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(outcome.monitoring, 257);
    assert_eq!(backends.adopted.len(), 257);
    assert_eq!(backends.adopted.iter().collect::<BTreeSet<_>>().len(), 257);
}

#[test]
fn invalid_registered_outputs_cannot_become_recovered_success() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    claim(&fixture, "local", BackendKind::Local, None);
    let mut outputs = OutputStore {
        valid: BTreeSet::from([OUTPUT.to_owned()]),
        validation_failure: true,
        ..Default::default()
    };
    let result = reconcile_active_shared_builds(
        fixture.url(),
        Duration::from_secs(60),
        &mut outputs,
        &mut Backends::default(),
    );
    assert!(result.is_err());
    assert_ne!(
        telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
            .unwrap()
            .unwrap()
            .state,
        SharedBuildState::Succeeded
    );
}

#[test]
fn complete_expected_outputs_win_before_backend_recovery() {
    let name = "complete_expected_outputs_win_before_backend_recovery";
    if !telchar_test_support::process::is_child(name) {
        let output = telchar_test_support::process::assert_success(
            &mut telchar_test_support::process::command(name),
        );
        let logs = String::from_utf8_lossy(&output.stdout);
        for marker in [
            "shared_build.recovery.examine",
            "gateway-outputs-present",
            "shared_build.recovery.completed",
            DERIVATION,
        ] {
            assert!(logs.contains(marker), "{marker}: {logs}");
        }
        return;
    }
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .without_time()
        .init();
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    claim(&fixture, "missing-backend", BackendKind::Local, None);
    let mut outputs = OutputStore {
        valid: BTreeSet::from([OUTPUT.to_owned()]),
        ..OutputStore::default()
    };
    let mut backends = Backends::default();
    let database = telchar::persistence::Database::connect(fixture.url())
        .unwrap()
        .with_post_build_hooks(true);
    let outcome = reconcile_active_shared_builds(
        &database,
        Duration::from_secs(3_600),
        &mut outputs,
        &mut backends,
    )
    .expect("reconciliation succeeds");
    let hook_delivery = telchar::persistence::claim_post_build_hooks(
        &database,
        "recovery",
        Duration::from_secs(30),
    )
    .unwrap()
    .unwrap();
    assert_eq!(hook_delivery.output_paths, [OUTPUT]);

    assert_eq!(outcome.succeeded, 1);
    assert_eq!(outcome.failed, 0);
    assert_eq!(outcome.monitoring, 0);
    assert_eq!(outputs.checked, [OUTPUT]);
    assert!(backends.adopted.is_empty());
    let build = telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
        .expect("shared build reads")
        .expect("shared build exists");
    assert_eq!(build.state, SharedBuildState::Succeeded);
    assert_eq!(
        build.result_metadata,
        Some(
            serde_json::json!({"status": "built", "outputs": [{"name": "out", "path": OUTPUT}], "recovered": true})
        )
    );
}

#[test]
fn static_ssh_output_only_execution_imports_exact_remote_outputs() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    claim(&fixture, "ssh", BackendKind::StaticSsh, None);
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION)
        .expect("shared build starts");
    let mut outputs = OutputStore::default();
    let mut backends = Backends {
        capabilities: BTreeMap::from([(
            "ssh".to_owned(),
            (
                BackendKind::StaticSsh,
                BackendKind::StaticSsh.capabilities(),
            ),
        )]),
        recovery_result: true,
        ..Backends::default()
    };

    let outcome = reconcile_active_shared_builds(
        fixture.url(),
        Duration::from_secs(3_600),
        &mut outputs,
        &mut backends,
    )
    .expect("reconciliation succeeds");

    assert_eq!(outcome.succeeded, 1);
    assert_eq!(backends.recovered_outputs, ["ssh"]);
    let build = telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
        .expect("shared build reads")
        .expect("shared build exists");
    assert_eq!(build.state, SharedBuildState::Succeeded);
}

#[test]
fn static_ssh_output_recovery_failure_fails_cleanly() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    claim(&fixture, "ssh", BackendKind::StaticSsh, None);
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION)
        .expect("shared build starts");
    let mut outputs = OutputStore::default();
    let mut backends = Backends {
        capabilities: BTreeMap::from([(
            "ssh".to_owned(),
            (
                BackendKind::StaticSsh,
                BackendKind::StaticSsh.capabilities(),
            ),
        )]),
        recovery_error: Some(io::ErrorKind::TimedOut),
        ..Backends::default()
    };

    let outcome = reconcile_active_shared_builds(
        fixture.url(),
        Duration::from_secs(3_600),
        &mut outputs,
        &mut backends,
    )
    .expect("reconciliation succeeds");

    assert_eq!(outcome.failed, 1);
    assert_eq!(backends.recovered_outputs, ["ssh"]);
    let build = telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
        .expect("shared build reads")
        .expect("shared build exists");
    assert_eq!(build.state, SharedBuildState::Failed);
    assert_eq!(
        build.failure_classification.as_deref(),
        Some("restart-recovery-failed")
    );
}

#[test]
fn output_only_execution_uses_configured_backend_recovery_capability() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    claim(&fixture, "local", BackendKind::Local, None);
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION)
        .expect("shared build starts");
    let mut outputs = OutputStore::default();
    let mut backends = Backends {
        capabilities: BTreeMap::from([(
            "local".to_owned(),
            (BackendKind::Local, BackendKind::Local.capabilities()),
        )]),
        recovery_result: true,
        ..Backends::default()
    };

    let outcome = reconcile_active_shared_builds(
        fixture.url(),
        Duration::from_secs(3_600),
        &mut outputs,
        &mut backends,
    )
    .expect("reconciliation succeeds");

    assert_eq!(outcome.succeeded, 1);
    assert_eq!(backends.recovered_outputs, ["local"]);
    let build = telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
        .expect("shared build reads")
        .expect("shared build exists");
    assert_eq!(build.state, SharedBuildState::Succeeded);
}

#[test]
fn adoptable_execution_resumes_only_with_matching_persisted_capabilities() {
    let name = "adoptable_execution_resumes_only_with_matching_persisted_capabilities";
    if !telchar_test_support::process::is_child(name) {
        let output = telchar_test_support::process::assert_success(
            &mut telchar_test_support::process::command(name),
        );
        let logs = String::from_utf8_lossy(&output.stdout);
        for marker in [
            "exact-execution-identity",
            "adopted-active",
            "attempt_id=Some(",
        ] {
            assert!(logs.contains(marker), "{marker}: {logs}");
        }
        return;
    }
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .without_time()
        .init();
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    claim(
        &fixture,
        "nomad",
        BackendKind::Nomad,
        Some("telchar-recovery-job"),
    );
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION)
        .expect("shared build starts");
    let mut outputs = OutputStore::default();
    let mut backends = Backends {
        capabilities: BTreeMap::from([(
            "nomad".to_owned(),
            (BackendKind::Nomad, BackendKind::Nomad.capabilities()),
        )]),
        ..Backends::default()
    };

    let outcome = reconcile_active_shared_builds(
        fixture.url(),
        Duration::from_secs(3_600),
        &mut outputs,
        &mut backends,
    )
    .expect("reconciliation succeeds");

    assert_eq!(outcome.monitoring, 1);
    assert_eq!(outcome.monitoring_derivations, [DERIVATION]);
    assert_eq!(backends.adopted, ["telchar-recovery-job"]);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
            .expect("shared build reads")
            .expect("shared build exists")
            .state,
        SharedBuildState::Running
    );
}

#[test]
fn recovery_adopts_the_rotated_nomad_retry_identity() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    claim(
        &fixture,
        "nomad",
        BackendKind::Nomad,
        Some("telchar-recovery-job-1"),
    );
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION)
        .expect("shared build starts");
    telchar::persistence::retry_shared_build(
        fixture.url(),
        DERIVATION,
        "telchar-recovery-job-1",
        "telchar-recovery-job-2",
        "nomad-infrastructure-lost",
        &serde_json::json!({"reason": "allocation-missing"}),
    )
    .expect("shared build retries");
    let mut outputs = OutputStore::default();
    let mut backends = Backends {
        capabilities: BTreeMap::from([(
            "nomad".to_owned(),
            (BackendKind::Nomad, BackendKind::Nomad.capabilities()),
        )]),
        ..Backends::default()
    };

    let outcome = reconcile_active_shared_builds(
        fixture.url(),
        Duration::from_secs(3_600),
        &mut outputs,
        &mut backends,
    )
    .expect("reconciliation succeeds");

    assert_eq!(outcome.monitoring, 1);
    assert_eq!(backends.adopted, ["telchar-recovery-job-2"]);
    assert_eq!(
        telchar::persistence::read_shared_build_attempt(fixture.url(), DERIVATION)
            .expect("attempt reads")
            .expect("attempt exists")
            .ordinal,
        2
    );
}

#[test]
fn adopted_execution_can_be_reconciled_to_terminal_state() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    claim(
        &fixture,
        "nomad",
        BackendKind::Nomad,
        Some("telchar-recovery-job"),
    );
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION)
        .expect("shared build starts");
    let mut outputs = OutputStore::default();
    let mut backends = Backends {
        capabilities: BTreeMap::from([(
            "nomad".to_owned(),
            (BackendKind::Nomad, BackendKind::Nomad.capabilities()),
        )]),
        adoption: Some(AdoptedExecution::Succeeded),
        ..Backends::default()
    };

    let outcome = telchar::shared_build::recovery::reconcile_adopted_shared_builds(
        fixture.url(),
        Duration::from_secs(3_600),
        &[DERIVATION.to_owned()],
        &mut outputs,
        &mut backends,
    )
    .expect("adopted execution reconciliation succeeds");

    assert_eq!(outcome.failed, 1);
    assert_eq!(outcome.monitoring, 0);
    assert!(outcome.monitoring_derivations.is_empty());
    assert_eq!(backends.adopted, ["telchar-recovery-job"]);
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
            .expect("shared build reads")
            .expect("shared build exists")
            .state,
        SharedBuildState::Failed
    );
}

#[test]
fn attempt_execution_identity_disagreement_fails_closed() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
    claim(
        &fixture,
        "nomad",
        BackendKind::Nomad,
        Some("telchar-recovery-job"),
    );
    telchar::persistence::start_shared_build(fixture.url(), DERIVATION)
        .expect("shared build starts");
    fixture
        .connect()
        .execute(
            "UPDATE shared_build_attempts SET backend_execution_id = 'different-job' WHERE derivation_path = $1",
            &[&DERIVATION],
        )
        .expect("attempt identity diverges");
    let mut outputs = OutputStore::default();
    let mut backends = Backends {
        capabilities: BTreeMap::from([(
            "nomad".to_owned(),
            (BackendKind::Nomad, BackendKind::Nomad.capabilities()),
        )]),
        ..Backends::default()
    };

    let outcome = reconcile_active_shared_builds(
        fixture.url(),
        Duration::from_secs(3_600),
        &mut outputs,
        &mut backends,
    )
    .expect("reconciliation succeeds");

    assert_eq!(outcome.failed, 1);
    assert!(backends.adopted.is_empty());
    assert_eq!(
        telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
            .expect("shared build reads")
            .expect("shared build exists")
            .state,
        SharedBuildState::Failed
    );
}

#[test]
fn capability_disagreement_and_missing_adopted_execution_fail_closed() {
    for adoption in [None, Some(AdoptedExecution::Missing)] {
        let fixture = PostgresFixture::start();
        telchar::persistence::migrate(fixture.url()).expect("migration succeeds");
        claim(
            &fixture,
            "nomad",
            BackendKind::Nomad,
            Some("telchar-missing-job"),
        );
        let mut outputs = OutputStore::default();
        let capabilities = adoption.map(|_| {
            BTreeMap::from([(
                "nomad".to_owned(),
                (BackendKind::Nomad, BackendKind::Nomad.capabilities()),
            )])
        });
        let mut backends = Backends {
            capabilities: capabilities.unwrap_or_default(),
            adoption,
            ..Backends::default()
        };

        let outcome = reconcile_active_shared_builds(
            fixture.url(),
            Duration::from_secs(3_600),
            &mut outputs,
            &mut backends,
        )
        .expect("reconciliation succeeds");

        assert_eq!(outcome.failed, 1);
        assert_eq!(
            telchar::persistence::read_shared_build(fixture.url(), DERIVATION)
                .expect("shared build reads")
                .expect("shared build exists")
                .state,
            SharedBuildState::Failed
        );
    }
}

#[test]
fn recovered_output_hook_failure_precedes_success_and_publication() {
    for command in [
        "cat >/dev/null; exit 7",
        "cat >/dev/null; while :; do :; done",
    ] {
        let fixture = PostgresFixture::start();
        telchar::persistence::migrate(fixture.url()).unwrap();
        claim(&fixture, "local", BackendKind::Local, None);
        let hook = telchar::service::output_hook::OutputHook::new(
            "/bin/sh",
            ["-c", command],
            Duration::from_millis(100),
            1024,
        )
        .unwrap();
        let mut outputs = OutputStore {
            valid: BTreeSet::from([OUTPUT.to_owned()]),
            hook: Some(hook),
            ..Default::default()
        };
        let database = telchar::persistence::Database::connect(fixture.url())
            .unwrap()
            .with_post_build_hooks(true);
        let outcome = reconcile_active_shared_builds(
            &database,
            Duration::from_secs(60),
            &mut outputs,
            &mut Backends::default(),
        )
        .unwrap();
        assert_eq!(outcome.failed, 1);
        assert_eq!(outcome.succeeded, 0);
        assert!(outputs.hooked);
        assert_eq!(outputs.discarded, [OUTPUT]);
        let build = telchar::persistence::read_shared_build(&database, DERIVATION)
            .unwrap()
            .unwrap();
        assert_eq!(
            build.failure_classification.as_deref(),
            Some("output-hook-failure")
        );
        assert_eq!(
            fixture
                .connect()
                .query_one("SELECT count(*) FROM post_build_hooks_outbox", &[])
                .unwrap()
                .get::<_, i64>(0),
            0
        );
    }
}

#[test]
fn recovered_output_hook_success_precedes_publication_and_is_not_replayed_for_durable_success() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    claim(&fixture, "local", BackendKind::Local, None);
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("hook-input");
    let hook = telchar::service::output_hook::OutputHook::new(
        "/bin/sh",
        ["-c", "cat >> \"$1\"", "hook", input.to_str().unwrap()],
        Duration::from_secs(1),
        1024,
    )
    .unwrap();
    let mut outputs = OutputStore {
        valid: BTreeSet::from([OUTPUT.to_owned()]),
        hook: Some(hook),
        ..Default::default()
    };
    let database = telchar::persistence::Database::connect(fixture.url())
        .unwrap()
        .with_post_build_hooks(true);
    let mut backends = Backends::default();
    let outcome = reconcile_active_shared_builds(
        &database,
        Duration::from_secs(60),
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(outcome.succeeded, 1);
    assert!(outputs.hooked);
    assert_eq!(
        fixture
            .connect()
            .query_one("SELECT count(*) FROM post_build_hooks_outbox", &[])
            .unwrap()
            .get::<_, i64>(0),
        1
    );
    let outcome = reconcile_active_shared_builds(
        &database,
        Duration::from_secs(60),
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(outcome.succeeded, 0);
    assert_eq!(
        std::fs::read_to_string(input).unwrap(),
        format!("[\"{OUTPUT}\"]\n")
    );
}

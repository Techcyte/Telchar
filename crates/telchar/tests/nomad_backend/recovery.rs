//! Connects exact-job HTTP monitoring, restart recovery and retained-capacity cleanup.

use super::*;
use std::collections::BTreeMap;
use std::sync::Mutex;
use telchar::persistence::{Database, SharedBuild, SharedBuildState};
use telchar::shared_build::recovery::{
    SharedBuildOutputStore, reconcile_active_shared_builds, reconcile_adopted_shared_builds,
};

type Jobs = Arc<Mutex<BTreeMap<String, bool>>>;

struct NomadRecoveryFixture {
    endpoint: String,
    jobs: Jobs,
    stops: Arc<Mutex<Vec<String>>>,
    server: Option<thread::JoinHandle<()>>,
}

impl NomadRecoveryFixture {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let jobs = Jobs::default();
        let stops = Arc::new(Mutex::new(Vec::new()));
        let served_jobs = Arc::clone(&jobs);
        let served_stops = Arc::clone(&stops);
        let server = thread::spawn(move || {
            loop {
                let (mut request, _) = listener.accept().unwrap();
                let headers = read_http_request(&mut request);
                let mut parts = headers.split_whitespace();
                let method = parts.next().unwrap();
                let path = parts.next().unwrap().split('?').next().unwrap();
                if path == "/done" {
                    write_json_response(&mut request, 200, "{}");
                    break;
                }
                let suffix = path.strip_prefix("/v1/job/").unwrap();
                let job = suffix.split('/').next().unwrap();
                let mut jobs = served_jobs.lock().unwrap();
                let stopped = jobs
                    .get_mut(job)
                    .expect("only persisted exact jobs are queried");
                let response = if method == "DELETE" {
                    served_stops.lock().unwrap().push(job.to_owned());
                    *stopped = true;
                    r#"{"EvalID":"stop"}"#.to_owned()
                } else if suffix.ends_with("/allocations") {
                    format!(
                        r#"[{{"ID":"{job}-allocation","JobVersion":0,"ClientStatus":"{}","DesiredStatus":"{}","TaskStates":{{"build":{{"State":"{}","Events":[{{"Type":"Terminated","ExitCode":137}}]}}}}}}]"#,
                        if *stopped { "complete" } else { "running" },
                        if *stopped { "stop" } else { "run" },
                        if *stopped { "dead" } else { "running" },
                    )
                } else {
                    format!(
                        r#"{{"ID":"{job}","Namespace":"telchar","Type":"batch","Stop":{stopped},"Version":{},"Status":"{}","Meta":{{"telchar_backend":"nomad-test","telchar_system":"x86_64-linux"}}}}"#,
                        u8::from(*stopped),
                        if *stopped { "dead" } else { "running" },
                    )
                };
                write_json_response(&mut request, 200, &response);
            }
        });
        Self {
            endpoint,
            jobs,
            stops,
            server: Some(server),
        }
    }
}

impl Drop for NomadRecoveryFixture {
    fn drop(&mut self) {
        let mut stream =
            std::net::TcpStream::connect(self.endpoint.trim_start_matches("http://")).unwrap();
        stream
            .write_all(b"GET /done HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        self.server.take().unwrap().join().unwrap();
    }
}

#[derive(Default)]
struct RecoveryOutputs {
    present: bool,
    validated: bool,
    retained: bool,
}

impl SharedBuildOutputStore for RecoveryOutputs {
    fn contains_all(&mut self, _: &[String]) -> std::io::Result<bool> {
        Ok(self.present)
    }
    fn validate_outputs(&mut self, _: &telchar::build::BuildRequest) -> std::io::Result<()> {
        self.validated = true;
        Ok(())
    }
    fn retain_outputs(
        &mut self,
        _: &dyn telchar::persistence::DatabaseSource,
        _: &SharedBuild,
        _: Duration,
    ) -> std::io::Result<()> {
        assert!(self.validated);
        self.retained = true;
        Ok(())
    }
    fn protect_hook_delivery(
        &mut self,
        _: &dyn telchar::persistence::DatabaseSource,
        _: &SharedBuild,
    ) -> std::io::Result<()> {
        Ok(())
    }
}

fn claim_execution(database: &str, derivation: &str, job: &str) {
    telchar::persistence::claim_shared_build(
        database,
        derivation,
        &[4; 32],
        "nomad-test",
        BackendKind::Nomad,
        BackendKind::Nomad.capabilities(),
        Some(job),
        &["/nix/store/33333333333333333333333333333333-output"],
    )
    .unwrap();
    telchar::persistence::start_shared_build(database, derivation).unwrap();
    telchar::persistence::retain_nomad_execution_obligation(database, derivation, job).unwrap();
}

#[test]
fn adopted_exact_execution_survives_maintenance_but_cancelled_execution_is_cleaned() {
    let root = fixture_root();
    let http = NomadRecoveryFixture::new();
    let config = load_service_config(&root, &http.endpoint, None);
    let mut fixture = telchar_test_support::postgres::PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let active = "/nix/store/11111111111111111111111111111111-active.drv";
    let cancelled = "/nix/store/22222222222222222222222222222222-cancelled.drv";
    for (derivation, job) in [(active, "active-job"), (cancelled, "cancelled-job")] {
        claim_execution(fixture.url(), derivation, job);
        http.jobs.lock().unwrap().insert(job.to_owned(), false);
    }
    telchar::persistence::complete_shared_build_failure(
        fixture.url(),
        cancelled,
        "cancelled",
        &serde_json::json!({}),
        Duration::from_secs(3600),
    )
    .unwrap();
    fixture.restart();
    let database = Database::connect(fixture.url()).unwrap();
    let mut backends = ConfiguredBackends::new(&config, gateway_store_endpoint()).unwrap();
    backends.restore_nomad_capacity(&database).unwrap();
    let mut outputs = RecoveryOutputs::default();
    let recovered = reconcile_active_shared_builds(
        &database,
        Duration::from_secs(3600),
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(recovered.monitoring_derivations, [active]);
    // Running liabilities without a recovery owner must not receive protection.
    let orphan = "/nix/store/44444444444444444444444444444444-orphan.drv";
    claim_execution(fixture.url(), orphan, "orphan-job");
    http.jobs
        .lock()
        .unwrap()
        .insert("orphan-job".to_owned(), false);
    backends.restore_nomad_capacity(&database).unwrap();
    backends.reconcile_nomad_capacity(&database).unwrap();
    backends.reconcile_nomad_capacity(&database).unwrap();
    let first_stops = http.stops.lock().unwrap().clone();
    let health = backends.static_ssh_health();
    let mut health_service = telchar::service::daemon_services::StaticSshHealthService::start(
        health,
        Duration::from_secs(60),
    )
    .unwrap();
    let reloadable = telchar::backend::routing::ReloadableBackends::new(backends);
    let mut current_config = config.clone();
    telchar::service::config_reload::BackendReload::prepare_config(
        &config,
        config.clone(),
        Some(gateway_store_endpoint()),
        None,
        Duration::from_secs(60),
    )
    .unwrap()
    .apply(&mut current_config, &reloadable, &mut health_service)
    .unwrap();
    let mut backends = reloadable.snapshot();
    backends.reconcile_nomad_capacity(&database).unwrap();
    health_service.shutdown().unwrap();
    assert_eq!(*http.stops.lock().unwrap(), first_stops);
    let pending = telchar::persistence::read_nomad_execution_obligations(&database).unwrap();
    let monitored = reconcile_adopted_shared_builds(
        &database,
        Duration::from_secs(3600),
        &[active.to_owned()],
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    // Once the adopted aggregate is terminal, the same retained liability must be cleaned.
    telchar::persistence::complete_shared_build_failure(
        &database,
        active,
        "cancelled",
        &serde_json::json!({}),
        Duration::from_secs(3600),
    )
    .unwrap();
    backends.reconcile_nomad_capacity(&database).unwrap();
    backends.reconcile_nomad_capacity(&database).unwrap();
    assert_eq!(first_stops, ["cancelled-job", "orphan-job"]);
    assert_eq!(pending.len(), 1);
    assert_eq!(monitored.monitoring, 1);
    assert_eq!(
        *http.stops.lock().unwrap(),
        ["cancelled-job", "orphan-job", "active-job"]
    );
    assert!(
        telchar::persistence::read_nomad_execution_obligations(&database)
            .unwrap()
            .is_empty()
    );
    let executor = backends
        .executor(
            database,
            Arc::new(telchar::shared_build::SharedBuildRegistry::new()),
        )
        .unwrap();
    assert!(
        executor
            .reserve_target("x86_64-linux", &[])
            .unwrap()
            .is_some()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn stopped_version_advanced_execution_reconciles_terminal_after_restart() {
    stopped_execution_recovery(false);
}

#[test]
fn validated_gateway_outputs_win_over_stopped_execution_after_restart() {
    stopped_execution_recovery(true);
}

fn stopped_execution_recovery(outputs_present: bool) {
    let root = fixture_root();
    let http = NomadRecoveryFixture::new();
    let config = load_service_config(&root, &http.endpoint, None);
    let mut fixture = telchar_test_support::postgres::PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let request = admitted_request();
    let derivation = std::str::from_utf8(request.derivation_path()).unwrap();
    let expected = request
        .expected_outputs()
        .iter()
        .map(|(_, path)| std::str::from_utf8(path).unwrap())
        .collect::<Vec<_>>();
    telchar::persistence::claim_shared_build_with_request(
        fixture.url(),
        derivation,
        &request.shared_build_digest(),
        "nomad-test",
        BackendKind::Nomad,
        BackendKind::Nomad.capabilities(),
        Some("stopped-job"),
        &expected,
        &request,
    )
    .unwrap();
    telchar::persistence::start_shared_build(fixture.url(), derivation).unwrap();
    telchar::persistence::retain_nomad_execution_obligation(
        fixture.url(),
        derivation,
        "stopped-job",
    )
    .unwrap();
    http.jobs
        .lock()
        .unwrap()
        .insert("stopped-job".to_owned(), false);
    fixture.restart();
    let database = Database::connect(fixture.url()).unwrap();
    let mut backends = ConfiguredBackends::new(&config, gateway_store_endpoint()).unwrap();
    backends.restore_nomad_capacity(&database).unwrap();
    let mut outputs = RecoveryOutputs::default();
    let recovered = reconcile_active_shared_builds(
        &database,
        Duration::from_secs(3600),
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(recovered.monitoring, 1);
    let joined = telchar::persistence::claim_shared_build_with_request(
        &database,
        derivation,
        &request.shared_build_digest(),
        "nomad-test",
        BackendKind::Nomad,
        BackendKind::Nomad.capabilities(),
        Some("must-not-dispatch"),
        &expected,
        &request,
    )
    .unwrap();
    assert_eq!(
        joined.ownership,
        telchar::persistence::SharedBuildOwnership::Joined
    );
    http.jobs
        .lock()
        .unwrap()
        .insert("stopped-job".to_owned(), true);
    outputs.present = outputs_present;
    let outcome = reconcile_adopted_shared_builds(
        &database,
        Duration::from_secs(3600),
        &recovered.monitoring_derivations,
        &mut outputs,
        &mut backends,
    )
    .unwrap();
    assert_eq!(outcome.failed, usize::from(!outputs_present));
    assert_eq!(outcome.succeeded, usize::from(outputs_present));
    assert_eq!(outcome.monitoring, 0);
    assert_eq!(outputs.validated, outputs_present);
    assert_eq!(outputs.retained, outputs_present);
    let terminal = telchar::persistence::read_shared_build(&database, derivation)
        .unwrap()
        .unwrap();
    assert_eq!(
        terminal.state,
        if outputs_present {
            SharedBuildState::Succeeded
        } else {
            SharedBuildState::Failed
        }
    );
    assert!(terminal.completed_at.is_some());
    let attempt = telchar::persistence::read_shared_build_attempt(&database, derivation)
        .unwrap()
        .unwrap();
    assert_eq!(
        attempt.state,
        if outputs_present {
            telchar::persistence::SharedBuildAttemptState::Succeeded
        } else {
            telchar::persistence::SharedBuildAttemptState::Failed
        }
    );
    assert!(attempt.completed_at.is_some());
    backends.reconcile_nomad_capacity(&database).unwrap();
    assert!(
        telchar::persistence::read_nomad_execution_obligations(&database)
            .unwrap()
            .is_empty()
    );
    // A later explicit request can reclaim the failed build rather than joining forever.
    let claimed = telchar::persistence::claim_shared_build_with_request(
        &database,
        derivation,
        &request.shared_build_digest(),
        "nomad-test",
        BackendKind::Nomad,
        BackendKind::Nomad.capabilities(),
        Some("new-job"),
        &expected,
        &request,
    )
    .unwrap();
    assert_eq!(
        claimed.ownership,
        if outputs_present {
            telchar::persistence::SharedBuildOwnership::Joined
        } else {
            telchar::persistence::SharedBuildOwnership::Claimed
        }
    );
    assert!(http.stops.lock().unwrap().is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn fenced_maintenance_cannot_stop_or_resolve_retained_execution() {
    let root = fixture_root();
    let http = NomadRecoveryFixture::new();
    let config = load_service_config(&root, &http.endpoint, None);
    let fixture = telchar_test_support::postgres::PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let owner = telchar::service::singleton_ownership::SingletonOwnership::acquire(
        fixture.url(),
        Duration::from_secs(60),
    )
    .unwrap();
    let database = owner.database().clone();
    let derivation = "/nix/store/11111111111111111111111111111111-fenced.drv";
    claim_execution(owner.database_url(), derivation, "fenced-job");
    http.jobs
        .lock()
        .unwrap()
        .insert("fenced-job".to_owned(), false);
    let backends = ConfiguredBackends::new(&config, gateway_store_endpoint()).unwrap();
    backends.restore_nomad_capacity(&database).unwrap();
    fixture.expire_singleton_ownership("daemon");
    let replacement = telchar::service::singleton_ownership::SingletonOwnership::acquire(
        fixture.url(),
        Duration::from_secs(60),
    )
    .unwrap();
    assert!(owner.verify().is_err());
    assert!(backends.reconcile_nomad_capacity(&database).is_err());
    assert!(http.stops.lock().unwrap().is_empty());
    assert_eq!(
        telchar::persistence::read_nomad_execution_obligations(replacement.database())
            .unwrap()
            .len(),
        1
    );
    backends
        .reconcile_nomad_capacity(replacement.database())
        .unwrap();
    backends
        .reconcile_nomad_capacity(replacement.database())
        .unwrap();
    assert_eq!(*http.stops.lock().unwrap(), ["fenced-job"]);
    assert!(
        telchar::persistence::read_nomad_execution_obligations(replacement.database())
            .unwrap()
            .is_empty()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn adopted_identity_does_not_protect_obligation_after_aggregate_identity_changes() {
    let root = fixture_root();
    let http = NomadRecoveryFixture::new();
    let config = load_service_config(&root, &http.endpoint, None);
    let fixture = telchar_test_support::postgres::PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let database = Database::connect(fixture.url()).unwrap();
    let derivation = "/nix/store/11111111111111111111111111111111-mismatched.drv";
    claim_execution(fixture.url(), derivation, "old-job");
    http.jobs
        .lock()
        .unwrap()
        .insert("old-job".to_owned(), false);
    let mut backends = ConfiguredBackends::new(&config, gateway_store_endpoint()).unwrap();
    backends.restore_nomad_capacity(&database).unwrap();
    let outcome = reconcile_active_shared_builds(
        &database,
        Duration::from_secs(3600),
        &mut RecoveryOutputs::default(),
        &mut backends,
    )
    .unwrap();
    assert_eq!(outcome.monitoring, 1);
    // Simulate inconsistent durable state: the historical exact liability must
    // be cleaned, never the execution now named by the aggregate.
    fixture.connect().execute(
        "UPDATE shared_builds SET backend_execution_id = 'foreign-job' WHERE derivation_path = $1",
        &[&derivation],
    ).unwrap();
    backends.reconcile_nomad_capacity(&database).unwrap();
    backends.reconcile_nomad_capacity(&database).unwrap();
    assert_eq!(*http.stops.lock().unwrap(), ["old-job"]);
    assert!(
        telchar::persistence::read_nomad_execution_obligations(&database)
            .unwrap()
            .is_empty()
    );
    fs::remove_dir_all(root).unwrap();
}

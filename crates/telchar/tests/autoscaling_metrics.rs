//! Exercises durable demand, real SDK collection, zeroes and inventory retirement.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use telchar::backend::BackendKind;
use telchar::backend::routing::{ConfiguredBackends, ReloadableBackends};
use telchar::backend::static_ssh::{StaticSshHealth, StaticSshHealthState};
use telchar::service::config::ServiceConfig;
use telchar_test_support::postgres::PostgresFixture;

#[path = "support/build_request.rs"]
mod build_request;

type Points = BTreeMap<(String, String, String, String), u64>;

#[derive(Clone, Default)]
struct Exporter(Arc<Mutex<Points>>);

impl PushMetricExporter for Exporter {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let mut points = Points::new();
        for metric in metrics.scope_metrics().flat_map(|scope| scope.metrics()) {
            if let AggregatedMetrics::U64(MetricData::Gauge(gauge)) = metric.data() {
                for point in gauge.data_points() {
                    let attribute = |key: &str| {
                        point
                            .attributes()
                            .find(|a| a.key.as_str() == key)
                            .map(|a| a.value.to_string())
                            .unwrap_or_default()
                    };
                    points.insert(
                        (
                            metric.name().into(),
                            attribute("system"),
                            attribute("features"),
                            attribute("capacity_class"),
                        ),
                        point.value(),
                    );
                }
            }
        }
        *self.0.lock().unwrap() = points;
        Ok(())
    }
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }
    fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
        Ok(())
    }
    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}

#[test]
fn autoscaling_exports_exact_labels_zeroes_and_replaces_retired_inventory() {
    let fixture = PostgresFixture::start();
    telchar::persistence::migrate(fixture.url()).unwrap();
    let exporter = Exporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(
            PeriodicReader::builder(exporter.clone())
                .with_interval(Duration::from_secs(3600))
                .build(),
        )
        .build();
    opentelemetry::global::set_meter_provider(provider.clone());
    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("telchar.toml");
    std::fs::write(&config_path, "route_trivial_local = false\n[backends.local]\nname = 'local'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 3\nsupported_features = ['kvm', 'big-parallel']\n").unwrap();
    let config = ServiceConfig::load_with_environment(&config_path, |_| None).unwrap();
    let backends = ReloadableBackends::new(ConfiguredBackends::new(&config, None).unwrap());
    let refresh = || {
        telchar::service::metrics::refresh_autoscaling(fixture.url(), &backends.snapshot())
            .unwrap();
        provider.force_flush().unwrap();
        exporter.0.lock().unwrap().clone()
    };
    let get = |points: &Points, metric: &str, system: &str, features: &str| {
        *points
            .get(&(
                metric.into(),
                system.into(),
                features.into(),
                "ordinary".into(),
            ))
            .unwrap_or_else(|| panic!("missing {metric} {system} {features}: {points:?}"))
    };
    let points = refresh();
    assert_eq!(
        get(
            &points,
            "telchar_backend_slots",
            "x86_64-linux",
            "big-parallel,kvm"
        ),
        3
    );
    assert_eq!(
        get(
            &points,
            "telchar_backend_free_slots",
            "x86_64-linux",
            "big-parallel,kvm"
        ),
        3
    );
    assert_eq!(
        get(
            &points,
            "telchar_backends_healthy",
            "x86_64-linux",
            "big-parallel,kvm"
        ),
        1
    );
    assert_eq!(
        get(
            &points,
            "telchar_sched_queued",
            "x86_64-linux",
            "big-parallel,kvm"
        ),
        0
    );
    // More than 64 admitted label sets: exact values must survive the real SDK.
    for index in 0..130 {
        let mut value = serde_json::to_value(build_request::admitted_request()).unwrap();
        let derivation = format!("/nix/store/00000000000000000000000000000000-demand-{index}.drv");
        value["derivation_path"] = serde_json::json!(derivation.as_bytes());
        value["system"] = serde_json::json!(format!("system-{index}"));
        value["environment"] = serde_json::json!([
            [b"builder".as_slice(), b"/bin/sh".as_slice()],
            [
                b"out".as_slice(),
                b"/nix/store/11111111111111111111111111111111-static-ssh-output".as_slice()
            ],
        ]);
        value["required_system_features"] = serde_json::json!([format!("feature-{index}")]);
        let request = serde_json::from_value::<telchar::build::BuildRequest>(value).unwrap();
        telchar::persistence::claim_shared_build_with_request(
            fixture.url(),
            &derivation,
            &request.shared_build_digest(),
            "local",
            BackendKind::Local,
            BackendKind::Local.capabilities(),
            None,
            &["/nix/store/11111111111111111111111111111111-static-ssh-output"],
            &request,
        )
        .unwrap();
        telchar::persistence::enqueue_shared_build(fixture.url(), &derivation, "quota", 256)
            .unwrap();
    }
    let points = refresh();
    for index in 0..130 {
        assert_eq!(
            get(
                &points,
                "telchar_sched_queued",
                &format!("system-{index}"),
                &format!("feature-{index}")
            ),
            1
        );
        assert_eq!(
            get(
                &points,
                "telchar_sched_unplaceable",
                &format!("system-{index}"),
                &format!("feature-{index}")
            ),
            1
        );
    }
    let derivation = "/nix/store/00000000000000000000000000000000-demand-0.drv";
    telchar::persistence::start_shared_build(fixture.url(), derivation).unwrap();
    let points = refresh();
    assert_eq!(
        get(&points, "telchar_sched_queued", "system-0", "feature-0"),
        0
    );
    assert_eq!(
        get(&points, "telchar_sched_running", "system-0", "feature-0"),
        1
    );
    telchar::persistence::collect_shared_build(fixture.url(), derivation).unwrap();
    let points = refresh();
    assert!(!points.contains_key(&(
        "telchar_sched_running".into(),
        "system-0".into(),
        "feature-0".into(),
        "ordinary".into()
    )));

    // A new inventory replaces offers; SSH readiness gates free slots, not slots.
    let identity = root.path().join("identity");
    let known_hosts = root.path().join("known_hosts");
    let ssh = root.path().join("ssh");
    std::fs::write(&ssh, "#!/bin/sh\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(&identity, "fixture").unwrap();
    std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&known_hosts, "fixture.invalid ssh-ed25519 AAAA\n").unwrap();
    std::fs::write(&config_path, format!("route_trivial_local = false\n[[backends.ssh]]\nsystem = 'aarch64-linux'\nmaximum_concurrent_builds = 2\nidentity_file = '{}'\nknown_hosts_file = '{}'\nssh_program = '{}'\n[backends.ssh.pool]\nsource = 'static'\n[backends.ssh.pool.arm]\naddress = 'fixture.invalid'\n", identity.display(), known_hosts.display(), ssh.display())).unwrap();
    let config = ServiceConfig::load_with_environment(&config_path, |_| None).unwrap();
    let health = StaticSshHealth::from_states(
        config.static_ssh_backends(),
        [("pool.arm", StaticSshHealthState::Unavailable)],
    );
    backends.replace(ConfiguredBackends::with_health(&config, None, None, health).unwrap());
    let points = refresh();
    assert_eq!(
        get(&points, "telchar_backend_slots", "aarch64-linux", ""),
        2
    );
    assert_eq!(
        get(&points, "telchar_backend_free_slots", "aarch64-linux", ""),
        0
    );
    assert_eq!(
        get(&points, "telchar_backends_healthy", "aarch64-linux", ""),
        0
    );
    assert!(!points.contains_key(&(
        "telchar_backend_slots".into(),
        "x86_64-linux".into(),
        "big-parallel,kvm".into(),
        "ordinary".into()
    )));
    let health = StaticSshHealth::from_states(
        config.static_ssh_backends(),
        [("pool.arm", StaticSshHealthState::Ready)],
    );
    backends.replace(ConfiguredBackends::with_health(&config, None, None, health).unwrap());
    let points = refresh();
    assert_eq!(
        get(&points, "telchar_backend_free_slots", "aarch64-linux", ""),
        2
    );
    assert_eq!(
        get(&points, "telchar_backends_healthy", "aarch64-linux", ""),
        1
    );
    backends.disable_static_ssh_not_in(&Default::default());
    let points = refresh();
    assert_eq!(
        get(&points, "telchar_backend_free_slots", "aarch64-linux", ""),
        0
    );
    assert_eq!(
        get(&points, "telchar_backends_healthy", "aarch64-linux", ""),
        0
    );
    // A compatible trivial request pins locally; incompatible/disabled requests
    // use ordinary capacity, which strict-only policy may exclude entirely.
    for (name, preferred, features) in [
        ("ordinary", false, vec![]),
        ("trivial", true, vec![]),
        ("incompatible", true, vec!["kvm"]),
    ] {
        let mut value = serde_json::to_value(build_request::admitted_request()).unwrap();
        let path = format!("/nix/store/00000000000000000000000000000000-{name}.drv");
        value["derivation_path"] = serde_json::json!(path.as_bytes());
        value["required_system_features"] = serde_json::json!(features);
        value["environment"] = serde_json::json!([
            [
                b"out".as_slice(),
                b"/nix/store/11111111111111111111111111111111-static-ssh-output".as_slice()
            ],
            [
                b"preferLocalBuild".as_slice(),
                if preferred {
                    b"1".as_slice()
                } else {
                    b"0".as_slice()
                }
            ],
        ]);
        let request = serde_json::from_value::<telchar::build::BuildRequest>(value).unwrap();
        telchar::persistence::claim_shared_build_with_request(
            fixture.url(),
            &path,
            &request.shared_build_digest(),
            "local",
            BackendKind::Local,
            BackendKind::Local.capabilities(),
            None,
            &["/nix/store/11111111111111111111111111111111-static-ssh-output"],
            &request,
        )
        .unwrap();
        telchar::persistence::enqueue_shared_build(fixture.url(), &path, "quota", 256).unwrap();
    }
    for (enabled, strict) in [(true, false), (true, true), (false, false)] {
        std::fs::write(&config_path, format!("route_trivial_local = {enabled}\nlocal_trivial_backend = 'local'\nlocal_trivial_slots = 2\n[backends.local]\nname = 'local'\nsystem = 'x86_64-linux'\nmaximum_concurrent_builds = 3\ntrivial_only = {strict}\n")).unwrap();
        let config = ServiceConfig::load_with_environment(&config_path, |_| None).unwrap();
        backends.replace(ConfiguredBackends::new(&config, None).unwrap());
        let started = std::time::Instant::now();
        let points = refresh();
        eprintln!(
            "autoscaling collection with 133 active leaders: {:?}",
            started.elapsed()
        );
        assert_eq!(
            get(&points, "telchar_sched_queued", "x86_64-linux", ""),
            if enabled { 1 } else { 2 }
        );
        assert_eq!(
            get(&points, "telchar_sched_unplaceable", "x86_64-linux", ""),
            u64::from(strict)
        );
        assert_eq!(
            get(&points, "telchar_sched_unplaceable", "x86_64-linux", "kvm"),
            1
        );
        let class = |metric: &str| {
            points
                .get(&(
                    metric.into(),
                    "x86_64-linux".into(),
                    "".into(),
                    "trivial".into(),
                ))
                .copied()
        };
        if enabled {
            assert_eq!(class("telchar_backend_slots"), Some(2));
            assert_eq!(class("telchar_backend_free_slots"), Some(2));
            assert_eq!(class("telchar_sched_queued"), Some(1));
            assert_eq!(class("telchar_sched_unplaceable"), Some(0));
            assert_eq!(
                get(&points, "telchar_backend_slots", "x86_64-linux", ""),
                if strict { 0 } else { 3 }
            );
        } else {
            assert_eq!(
                class("telchar_backend_slots"),
                None,
                "retired trivial series disappear"
            );
        }
    }
    provider.shutdown().unwrap();
}

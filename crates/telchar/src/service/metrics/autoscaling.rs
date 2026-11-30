//! Autoscaling snapshots: required labels for demand, offered labels for capacity.
//! Label/signal design adapted from Mic92/nix-grpc-store (MIT), docs/farm.md
//! "Autoscale builders": https://github.com/Mic92/nix-grpc-store.

use std::collections::BTreeMap;

use crate::backend::BackendTarget;
use crate::persistence::SharedBuildDemand;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Labels {
    pub system: String,
    pub features: String,
    pub capacity_class: &'static str,
}

impl Labels {
    fn new(system: &str, features: &[String], capacity_class: &'static str) -> Self {
        let mut features = features.to_vec();
        features.sort();
        features.dedup();
        Self {
            system: system.to_owned(),
            features: features.join(","),
            capacity_class,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Counts {
    pub queued: u64,
    pub unplaceable: u64,
    pub running: u64,
    pub slots: u64,
    pub free_slots: u64,
    pub healthy: u64,
}

pub(super) fn snapshot(
    demand: &[SharedBuildDemand],
    capacity: impl IntoIterator<Item = (BackendTarget, usize, usize, bool, &'static str)>,
) -> BTreeMap<Labels, Counts> {
    let capacity = capacity.into_iter().collect::<Vec<_>>();
    let mut counts = BTreeMap::<Labels, Counts>::new();
    for (target, maximum, active, healthy, capacity_class) in &capacity {
        let count = counts
            .entry(Labels::new(
                target.system(),
                target.features(),
                capacity_class,
            ))
            .or_default();
        count.slots += *maximum as u64;
        if *healthy {
            count.free_slots += maximum.saturating_sub(*active) as u64;
            count.healthy += 1;
        }
    }
    for demand in demand {
        let features = demand
            .features
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let capacity_class = if demand.trivial
            && capacity.iter().any(|(target, _, _, _, class)| {
                *class == "trivial" && target.supports(&demand.system, &features)
            }) {
            "trivial"
        } else {
            "ordinary"
        };
        let count = counts
            .entry(Labels::new(
                &demand.system,
                &demand.features,
                capacity_class,
            ))
            .or_default();
        count.queued += demand.queued;
        count.running += demand.running;
        if !capacity.iter().any(|(target, _, _, _, class)| {
            *class == capacity_class && target.supports(&demand.system, &features)
        }) {
            count.unplaceable += demand.queued;
        }
    }
    counts
}

// Observable gauges read the latest complete snapshot. Replacing the map removes
// retired labels at collection time without retaining every historical label set.
fn state() -> &'static std::sync::Mutex<BTreeMap<Labels, Counts>> {
    static STATE: std::sync::OnceLock<std::sync::Mutex<BTreeMap<Labels, Counts>>> =
        std::sync::OnceLock::new();
    STATE.get_or_init(Default::default)
}

pub(super) fn refresh(
    database: &(impl crate::persistence::DatabaseSource + ?Sized),
    backends: &crate::backend::routing::ConfiguredBackends,
) -> std::io::Result<()> {
    let demand = crate::persistence::read_shared_build_demand(database)
        .map_err(|_| std::io::Error::other("autoscaling demand snapshot failed"))?;
    let counts = snapshot(&demand, backends.capacity_snapshot());
    *state().lock().unwrap_or_else(|p| p.into_inner()) = counts;
    static INSTRUMENTS: std::sync::OnceLock<Vec<opentelemetry::metrics::ObservableGauge<u64>>> =
        std::sync::OnceLock::new();
    INSTRUMENTS.get_or_init(|| {
        let meter = opentelemetry::global::meter("telchar");
        type Instrument = (&'static str, fn(&Counts) -> u64);
        let instruments: [Instrument; 6] = [
            ("telchar_sched_queued", |c| c.queued),
            ("telchar_sched_unplaceable", |c| c.unplaceable),
            ("telchar_sched_running", |c| c.running),
            ("telchar_backend_slots", |c| c.slots),
            ("telchar_backend_free_slots", |c| c.free_slots),
            ("telchar_backends_healthy", |c| c.healthy),
        ];
        instruments
            .into_iter()
            .map(|(name, value)| {
                meter
                    .u64_observable_gauge(name)
                    .with_callback(move |observer| {
                        let counts = state().lock().unwrap_or_else(|p| p.into_inner());
                        for (labels, counts) in counts.iter() {
                            observer.observe(
                                value(counts),
                                &[
                                    opentelemetry::KeyValue::new("system", labels.system.clone()),
                                    opentelemetry::KeyValue::new(
                                        "capacity_class",
                                        labels.capacity_class,
                                    ),
                                    opentelemetry::KeyValue::new(
                                        "features",
                                        labels.features.clone(),
                                    ),
                                ],
                            );
                        }
                    })
                    .build()
            })
            .collect()
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BackendKind;

    fn target(name: &str, system: &str, features: &[&str]) -> BackendTarget {
        BackendTarget::new(name, BackendKind::Local, system, features.iter().copied()).unwrap()
    }

    #[test]
    fn mixed_required_and_offered_labels_ignore_temporary_health_for_placeability() {
        let demand = [
            SharedBuildDemand {
                trivial: false,
                system: "x86_64-linux".into(),
                features: vec![],
                queued: 3,
                running: 2,
            },
            SharedBuildDemand {
                trivial: false,
                system: "aarch64-linux".into(),
                features: vec!["kvm".into()],
                queued: 4,
                running: 1,
            },
            SharedBuildDemand {
                trivial: false,
                system: "x86_64-linux".into(),
                features: vec!["missing".into()],
                queued: 5,
                running: 0,
            },
        ];
        let counts = snapshot(
            &demand,
            [
                (
                    target("x86", "x86_64-linux", &["kvm", "big-parallel"]),
                    4,
                    1,
                    true,
                    "ordinary",
                ),
                (
                    target("arm", "aarch64-linux", &["kvm"]),
                    2,
                    2,
                    false,
                    "ordinary",
                ),
            ],
        );
        assert_eq!(
            counts[&Labels::new("x86_64-linux", &[], "ordinary")],
            Counts {
                queued: 3,
                running: 2,
                ..Default::default()
            }
        );
        assert_eq!(
            counts[&Labels::new(
                "x86_64-linux",
                &["kvm".into(), "big-parallel".into()],
                "ordinary"
            )],
            Counts {
                slots: 4,
                free_slots: 3,
                healthy: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            counts[&Labels::new("aarch64-linux", &["kvm".into()], "ordinary")],
            Counts {
                queued: 4,
                running: 1,
                slots: 2,
                ..Default::default()
            }
        );
        assert_eq!(
            counts[&Labels::new("x86_64-linux", &["missing".into()], "ordinary")].unplaceable,
            5
        );
    }

    #[test]
    fn mandatory_features_and_builtin_follow_backend_compatibility() {
        let backend = target("mandatory", "x86_64-linux", &["kvm"])
            .with_mandatory_features(["kvm"])
            .unwrap();
        let counts = snapshot(
            &[
                SharedBuildDemand {
                    trivial: false,
                    system: "x86_64-linux".into(),
                    features: vec![],
                    queued: 1,
                    running: 0,
                },
                SharedBuildDemand {
                    trivial: false,
                    system: "builtin".into(),
                    features: vec!["kvm".into()],
                    queued: 2,
                    running: 0,
                },
            ],
            [(backend, 2, 0, true, "ordinary")],
        );
        assert_eq!(
            counts[&Labels::new("x86_64-linux", &[], "ordinary")].unplaceable,
            1
        );
        assert_eq!(
            counts[&Labels::new("builtin", &["kvm".into()], "ordinary")].unplaceable,
            0
        );
    }

    #[test]
    fn trivial_demand_uses_pinned_class_and_incompatible_demand_uses_ordinary() {
        let counts = snapshot(
            &[
                SharedBuildDemand {
                    system: "x86_64-linux".into(),
                    features: vec![],
                    trivial: true,
                    queued: 2,
                    running: 1,
                },
                SharedBuildDemand {
                    system: "x86_64-linux".into(),
                    features: vec!["kvm".into()],
                    trivial: true,
                    queued: 3,
                    running: 0,
                },
                SharedBuildDemand {
                    system: "aarch64-linux".into(),
                    features: vec![],
                    trivial: true,
                    queued: 4,
                    running: 0,
                },
                SharedBuildDemand {
                    system: "builtin".into(),
                    features: vec![],
                    trivial: true,
                    queued: 5,
                    running: 0,
                },
            ],
            [
                (target("local", "x86_64-linux", &[]), 2, 2, true, "trivial"),
                (
                    target("remote", "x86_64-linux", &["kvm"]),
                    4,
                    0,
                    true,
                    "ordinary",
                ),
                (target("arm", "aarch64-linux", &[]), 1, 0, false, "ordinary"),
            ],
        );
        let pinned = &counts[&Labels::new("x86_64-linux", &[], "trivial")];
        assert_eq!(
            (
                pinned.queued,
                pinned.running,
                pinned.unplaceable,
                pinned.free_slots
            ),
            (2, 1, 0, 0)
        );
        let fallback = &counts[&Labels::new("x86_64-linux", &["kvm".into()], "ordinary")];
        assert_eq!((fallback.queued, fallback.unplaceable), (3, 0));
        let arm = &counts[&Labels::new("aarch64-linux", &[], "ordinary")];
        assert_eq!((arm.queued, arm.unplaceable, arm.free_slots), (4, 0, 0));
        assert_eq!(counts[&Labels::new("builtin", &[], "trivial")].queued, 5);
    }

    #[test]
    fn more_than_64_label_sets_preserve_exact_systems_and_features() {
        let demand = (0..130)
            .map(|index| SharedBuildDemand {
                trivial: false,
                system: format!("system-{index}"),
                features: vec![format!("feature-{index}"), "aaa".into()],
                queued: 1,
                running: 0,
            })
            .collect::<Vec<_>>();
        let counts = snapshot(&demand, []);
        assert_eq!(counts.len(), 130);
        for index in 0..130 {
            let label = Labels {
                system: format!("system-{index}"),
                features: format!("aaa,feature-{index}"),
                capacity_class: "ordinary",
            };
            assert_eq!(counts[&label].queued, 1);
            assert_eq!(counts[&label].unplaceable, 1);
        }
        let capacity = (0..130).map(|index| {
            (
                target(
                    &format!("backend-{index}"),
                    &format!("system-{index}"),
                    &[&format!("feature-{index}"), "aaa"],
                ),
                2,
                1,
                true,
                "ordinary",
            )
        });
        let counts = snapshot(&demand, capacity);
        assert_eq!(counts.len(), 130);
        for index in 0..130 {
            let label = Labels {
                system: format!("system-{index}"),
                features: format!("aaa,feature-{index}"),
                capacity_class: "ordinary",
            };
            assert_eq!(counts[&label].unplaceable, 0);
            assert_eq!(counts[&label].slots, 2);
            assert_eq!(counts[&label].free_slots, 1);
        }
        assert!(snapshot(&[], []).is_empty());
    }
}

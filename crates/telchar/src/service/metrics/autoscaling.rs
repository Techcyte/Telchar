//! Autoscaling snapshots: required labels for demand, offered labels for capacity.

use std::collections::BTreeMap;

use crate::backend::BackendTarget;
use crate::persistence::SharedBuildDemand;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Labels {
    pub system: String,
    pub features: String,
}

impl Labels {
    fn new(system: &str, features: &[String]) -> Self {
        let mut features = features.to_vec();
        features.sort();
        features.dedup();
        Self {
            system: system.to_owned(),
            features: features.join(","),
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
    _demand: &[SharedBuildDemand],
    _capacity: impl IntoIterator<Item = (BackendTarget, usize, usize, bool)>,
) -> BTreeMap<Labels, Counts> {
    BTreeMap::new()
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
                system: "x86_64-linux".into(),
                features: vec![],
                queued: 3,
                running: 2,
            },
            SharedBuildDemand {
                system: "aarch64-linux".into(),
                features: vec!["kvm".into()],
                queued: 4,
                running: 1,
            },
            SharedBuildDemand {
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
                ),
                (target("arm", "aarch64-linux", &["kvm"]), 2, 2, false),
            ],
        );
        assert_eq!(
            counts[&Labels::new("x86_64-linux", &[])],
            Counts {
                queued: 3,
                running: 2,
                ..Default::default()
            }
        );
        assert_eq!(
            counts[&Labels::new("x86_64-linux", &["kvm".into(), "big-parallel".into()])],
            Counts {
                slots: 4,
                free_slots: 3,
                healthy: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            counts[&Labels::new("aarch64-linux", &["kvm".into()])],
            Counts {
                queued: 4,
                running: 1,
                slots: 2,
                ..Default::default()
            }
        );
        assert_eq!(
            counts[&Labels::new("x86_64-linux", &["missing".into()])].unplaceable,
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
                    system: "x86_64-linux".into(),
                    features: vec![],
                    queued: 1,
                    running: 0,
                },
                SharedBuildDemand {
                    system: "builtin".into(),
                    features: vec!["kvm".into()],
                    queued: 2,
                    running: 0,
                },
            ],
            [(backend, 2, 0, true)],
        );
        assert_eq!(counts[&Labels::new("x86_64-linux", &[])].unplaceable, 1);
        assert_eq!(
            counts[&Labels::new("builtin", &["kvm".into()])].unplaceable,
            0
        );
    }

    #[test]
    fn more_than_64_label_sets_preserve_exact_systems_and_features() {
        let demand = (0..130)
            .map(|index| SharedBuildDemand {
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
            };
            assert_eq!(counts[&label].queued, 1);
            assert_eq!(counts[&label].unplaceable, 1);
        }
        assert!(snapshot(&[], []).is_empty());
    }
}

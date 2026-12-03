//! Coordinates durable subject-fair queue admission and active-execution limits.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::persistence::{self, Database, SharedBuild, SharedBuildFailure, SharedBuildState};
use crate::service::config::SchedulingLimits;

const MAXIMUM_SCHEDULING_SUBJECTS: usize = 256;
const RECHECK_INTERVAL: Duration = Duration::from_millis(250);

type LimitsForSubject = dyn Fn(&str) -> SchedulingLimits + Send + Sync;
type ProducerAvailability = Box<dyn Fn() -> bool + Send + Sync>;

pub struct SharedBuildScheduler {
    database: Database,
    limits_for_subject: Box<LimitsForSubject>,
    state: Mutex<SchedulerState>,
    changed: Condvar,
}

struct SchedulerState {
    last_admitted_subject: Option<String>,
    last_examined_subject: Option<String>,
    next_examination: Instant,
    next_registration: u64,
    registrations: BTreeMap<u64, RequestNode>,
    request_fifo: BTreeMap<String, i64>,
    next_preparation: u64,
    preparing: BTreeMap<u64, ReadyCohort>,
    reported_decisions: Option<[usize; 4]>,
    affinities: BTreeMap<u64, (String, ProducerAvailability)>,
    locality_bypasses: BTreeMap<(String, Option<String>), LocalityBypasses>,
}

struct LocalityBypasses {
    count: u8,
    oldest_path: String,
}

struct ReadyCohort {
    paths: BTreeSet<String>,
    remaining: usize,
}

/// Holds admission for an exact ready cohort until every worker has prepared.
/// Drop after enqueue, before following another execution, or on any early exit.
/// This guard must enter the worker before fallible resource setup.
#[must_use = "keep the guard until the node is queued, following, cached, or failed"]
pub struct ReadyNodePreparation<'a> {
    scheduler: &'a SharedBuildScheduler,
    cohort: u64,
}

impl Drop for ReadyNodePreparation<'_> {
    fn drop(&mut self) {
        let mut state = self
            .scheduler
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(cohort) = state.preparing.get_mut(&self.cohort) {
            cohort.remaining -= 1;
            if cohort.remaining == 0 {
                state.preparing.remove(&self.cohort);
                state.next_examination = Instant::now();
                self.scheduler.changed.notify_all();
            }
        }
    }
}

struct RequestNode {
    request_id: String,
    derivation_path: String,
    priority: usize,
}

/// Keeps a graph request's need for a node visible until that request ends.
/// Register every needed node before starting workers, including coalesced followers.
/// Registration does not make a node ready: only durable queued nodes may start.
#[must_use = "keep the registration alive until the graph request ends"]
pub struct RequestNodeRegistration<'a> {
    scheduler: &'a SharedBuildScheduler,
    id: u64,
}

impl Drop for RequestNodeRegistration<'_> {
    fn drop(&mut self) {
        let mut state = self
            .scheduler
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(node) = state.registrations.remove(&self.id)
            && !state
                .registrations
                .values()
                .any(|other| other.request_id == node.request_id)
        {
            state.request_fifo.remove(&node.request_id);
            state
                .locality_bypasses
                .retain(|(_, requests), _| requests.as_deref() != Some(node.request_id.as_str()));
        }
        state.next_examination = Instant::now();
        self.scheduler.changed.notify_all();
    }
}

/// Keeps validated producer hints visible only for this queued execution.
#[must_use = "keep affinity registered while queued"]
pub struct QueueProducerAffinity<'a> {
    scheduler: &'a SharedBuildScheduler,
    id: u64,
}

impl Drop for QueueProducerAffinity<'_> {
    fn drop(&mut self) {
        let mut state = self
            .scheduler
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        state.affinities.remove(&self.id);
    }
}

struct SelectedNode {
    entry: persistence::SharedBuildQueueEntry,
    tier: (String, Option<String>),
    boosted: bool,
    oldest_path: String,
}

impl SharedBuildScheduler {
    pub fn new(
        database: Database,
        limits_for_subject: impl Fn(&str) -> SchedulingLimits + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let last_admitted_subject = persistence::read_shared_build_scheduler_subject(&database)
            .map_err(shared_build_error)?;
        Ok(Self {
            database,
            limits_for_subject: Box::new(limits_for_subject),
            state: Mutex::new(SchedulerState {
                last_examined_subject: last_admitted_subject.clone(),
                last_admitted_subject,
                next_examination: Instant::now(),
                next_registration: 0,
                registrations: BTreeMap::new(),
                request_fifo: BTreeMap::new(),
                next_preparation: 0,
                preparing: BTreeMap::new(),
                reported_decisions: None,
                affinities: BTreeMap::new(),
                locality_bypasses: BTreeMap::new(),
            }),
            changed: Condvar::new(),
        })
    }

    pub fn register_producer_affinity(
        &self,
        derivation_path: &str,
        available: ProducerAvailability,
    ) -> QueueProducerAffinity<'_> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let id = state.next_registration;
        state.next_registration = id.checked_add(1).expect("queue registration overflow");
        state
            .affinities
            .insert(id, (derivation_path.to_owned(), available));
        state.next_examination = Instant::now();
        QueueProducerAffinity {
            scheduler: self,
            id,
        }
    }

    pub fn register_request_node(
        &self,
        request_id: &str,
        derivation_path: &str,
        priority: usize,
    ) -> io::Result<RequestNodeRegistration<'_>> {
        if request_id.is_empty()
            || request_id.len() > 4096
            || request_id.contains('\0')
            || derivation_path.is_empty()
            || derivation_path.len() > 4096
            || derivation_path.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "request node is invalid",
            ));
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let id = state.next_registration;
        state.next_registration = id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("request registration overflow"))?;
        state.registrations.insert(
            id,
            RequestNode {
                request_id: request_id.to_owned(),
                derivation_path: derivation_path.to_owned(),
                priority,
            },
        );
        state.next_examination = Instant::now();
        self.changed.notify_all();
        Ok(RequestNodeRegistration {
            scheduler: self,
            id,
        })
    }

    /// Stage only the nodes being launched now, never unready dependencies.
    /// Guards are returned in input order; dropping all of them releases the cohort.
    pub fn stage_ready_nodes(
        &self,
        derivation_paths: &[&str],
    ) -> io::Result<Vec<ReadyNodePreparation<'_>>> {
        let paths = derivation_paths
            .iter()
            .map(|path| (*path).to_owned())
            .collect::<BTreeSet<_>>();
        if paths.len() != derivation_paths.len()
            || paths
                .iter()
                .any(|path| path.is_empty() || path.len() > 4096 || path.contains('\0'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ready cohort is invalid",
            ));
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let cohort = state.next_preparation;
        state.next_preparation = cohort
            .checked_add(1)
            .ok_or_else(|| io::Error::other("ready cohort overflow"))?;
        state.preparing.insert(
            cohort,
            ReadyCohort {
                paths,
                remaining: derivation_paths.len(),
            },
        );
        Ok(derivation_paths
            .iter()
            .map(|_| ReadyNodePreparation {
                scheduler: self,
                cohort,
            })
            .collect())
    }

    pub fn wait_for_admission(&self, derivation_path: &str) -> io::Result<SharedBuild> {
        self.wait_for_admission_with_cancellation(derivation_path, &mut || Ok(false))
    }

    pub fn wait_for_admission_with_cancellation(
        &self,
        derivation_path: &str,
        cancelled: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<SharedBuild> {
        let started = Instant::now();
        tracing::debug!(
            derivation_path,
            event = "shared_build.scheduler.wait.started",
            "shared build scheduler admission wait started"
        );
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut reported_state = None;
        loop {
            if cancelled()? {
                tracing::debug!(
                    event = "shared_build.scheduler.wait.completed",
                    derivation_path,
                    reason = "cancelled",
                    elapsed_ms = started.elapsed().as_millis()
                );
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "queued build cancelled",
                ));
            }
            self.database.wait_for_ownership()?;
            if Instant::now() >= state.next_examination {
                self.admit_eligible_builds(&mut state)?;
                state.next_examination = Instant::now() + RECHECK_INTERVAL;
            }
            let build = persistence::read_shared_build(&self.database, derivation_path)
                .map_err(shared_build_error)?
                .ok_or_else(|| io::Error::other("queued shared build is unavailable"))?;
            if reported_state != Some(build.state) {
                tracing::debug!(event = "shared_build.scheduler.wait.state", derivation_path, state = ?build.state, reason = if build.state == SharedBuildState::Claimed { "quota-or-ready-cohort" } else { "placement-or-admission" });
                reported_state = Some(build.state);
            }
            match build.state {
                SharedBuildState::Running
                    if persistence::shared_build_waits_for_placement(
                        &self.database,
                        derivation_path,
                    )
                    .map_err(shared_build_error)? => {}
                SharedBuildState::Running => {
                    tracing::debug!(
                        event = "shared_build.scheduler.admitted",
                        derivation_path,
                        duration_ms = started.elapsed().as_millis(),
                        "shared build admitted by scheduler"
                    );
                    return Ok(build);
                }
                SharedBuildState::Claimed => {}
                SharedBuildState::Collecting
                | SharedBuildState::Provisional
                | SharedBuildState::Succeeded
                | SharedBuildState::Failed => {
                    return Err(io::Error::other("queued shared build cannot be admitted"));
                }
            }
            let (next_state, _) = self
                .changed
                .wait_timeout(state, RECHECK_INTERVAL)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next_state;
        }
    }

    pub fn capacity_changed(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .next_examination = Instant::now();
        self.changed.notify_all();
    }

    fn select_subject_node(
        &self,
        state: &mut SchedulerState,
        first: persistence::SharedBuildQueueEntry,
        excluded: &BTreeSet<String>,
    ) -> io::Result<Option<SelectedNode>> {
        if state.registrations.is_empty()
            && state.preparing.is_empty()
            && state.affinities.is_empty()
            && excluded.is_empty()
        {
            return Ok(Some(SelectedNode {
                tier: (first.quota_subject.clone(), None),
                oldest_path: first.derivation_path.clone(),
                entry: first,
                boosted: false,
            }));
        }
        let queued = persistence::read_subject_queued_shared_builds(
            &self.database,
            &first.quota_subject,
            65_536,
        )
        .map_err(shared_build_error)?;
        let (paths, _path_visits) = registration_paths(&state.registrations);
        let mut active = BTreeSet::new();
        let mut positions = BTreeMap::new();
        for batch in paths.chunks(256) {
            for (path, build_state, position) in
                persistence::read_shared_build_scheduling_states(&self.database, batch)
                    .map_err(shared_build_error)?
            {
                if matches!(
                    build_state,
                    SharedBuildState::Running | SharedBuildState::Collecting
                ) {
                    active.insert(path.clone());
                }
                positions.insert(path, position);
            }
        }
        let mut running: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut priorities: BTreeMap<&str, usize> = BTreeMap::new();
        let mut requests_by_path: BTreeMap<&str, Vec<(&str, u64)>> = BTreeMap::new();
        let mut request_order: BTreeMap<&str, u64> = BTreeMap::new();
        for (id, node) in &state.registrations {
            request_order.entry(&node.request_id).or_insert(*id);
            if let Some(position) = positions.get(&node.derivation_path) {
                state
                    .request_fifo
                    .entry(node.request_id.clone())
                    .and_modify(|first| *first = (*first).min(*position))
                    .or_insert(*position);
            }
            if active.contains(&node.derivation_path) {
                running
                    .entry(&node.request_id)
                    .or_default()
                    .insert(&node.derivation_path);
            }
            priorities
                .entry(&node.derivation_path)
                .and_modify(|priority| *priority = (*priority).max(node.priority))
                .or_insert(node.priority);
            requests_by_path
                .entry(&node.derivation_path)
                .or_default()
                .push((&node.request_id, *id));
        }
        let blocked = state
            .preparing
            .values()
            .flat_map(|cohort| cohort.paths.iter())
            .collect::<BTreeSet<_>>();
        // Per-run slot sharing and longest-chain priority follow Mic92's
        // nix-grpc-store farm design (MIT); subject fairness remains the outer gate.
        let mut ranked = queued
            .into_iter()
            .filter(|entry| {
                !blocked.contains(&entry.derivation_path)
                    && !excluded.contains(&entry.derivation_path)
            })
            .map(|entry| {
                let priority = priorities
                    .get(entry.derivation_path.as_str())
                    .copied()
                    .unwrap_or(0);
                let request_rank = requests_by_path
                    .get(entry.derivation_path.as_str())
                    .and_then(|requests| {
                        requests
                            .iter()
                            .map(|(request, id)| {
                                (
                                    running.get(request).map_or(0, BTreeSet::len),
                                    state
                                        .request_fifo
                                        .get(*request)
                                        .copied()
                                        .unwrap_or(entry.queue_position),
                                    request_order.get(request).copied().unwrap_or(*id),
                                )
                            })
                            .min()
                    })
                    .unwrap_or((0, entry.queue_position, u64::MAX));
                (entry, request_rank, priority)
            })
            .collect::<Vec<_>>();
        let Some(tier_rank) = ranked.iter().map(|(_, rank, _)| *rank).min() else {
            state
                .locality_bypasses
                .retain(|(subject, _), _| subject != &first.quota_subject);
            return Ok(None);
        };
        // Unregistered work is a single FIFO tier; it may look ahead just once.
        let unregistered = tier_rank.2 == u64::MAX;
        if unregistered {
            let next_request = ranked
                .iter()
                .filter(|(_, rank, _)| rank.2 != u64::MAX)
                .map(|(_, rank, _)| *rank)
                .min();
            ranked.retain(|(_, rank, _)| {
                rank.2 == u64::MAX && next_request.is_none_or(|next| *rank < next)
            });
        } else {
            ranked.retain(|(_, rank, _)| *rank == tier_rank);
            ranked.sort_by(|a, b| a.0.derivation_path.cmp(&b.0.derivation_path));
        }
        let request = request_order
            .iter()
            .find(|(_, id)| **id == tier_rank.2)
            .map(|(request, _)| (*request).to_owned());
        let tier = (first.quota_subject.clone(), request);
        let bypasses = state
            .locality_bypasses
            .get(&tier)
            .map_or(0, |bypasses| bypasses.count);
        let candidates = locality_candidates(
            ranked
                .iter()
                .map(|(entry, _, priority)| (entry.derivation_path.as_str(), *priority)),
            &state.affinities,
        )
        .0;
        let (mut index, boosted) = choose_locality_node(&candidates, !unregistered, bypasses);
        if bypasses >= 3 {
            index = (0..ranked.len())
                .min_by_key(|index| ranked[*index].0.queue_position)
                .unwrap();
        }
        let oldest_path = ranked
            .iter()
            .min_by_key(|(entry, _, _)| entry.queue_position)
            .unwrap()
            .0
            .derivation_path
            .clone();
        Ok(Some(SelectedNode {
            oldest_path,
            entry: ranked.swap_remove(index).0,
            tier,
            boosted,
        }))
    }

    fn admit_eligible_builds(&self, state: &mut SchedulerState) -> io::Result<()> {
        // A completed/cancelled baseline cannot leave an unregistered subject tier
        // retained forever. Preserve counters across individual affinity guards so
        // sustained arrivals still owe the oldest waiting build its bounded turn.
        let paths = state
            .locality_bypasses
            .values()
            .map(|bypass| bypass.oldest_path.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut queued = BTreeSet::new();
        for batch in paths.chunks(256) {
            for (path, build_state, _) in
                persistence::read_shared_build_scheduling_states(&self.database, batch)
                    .map_err(shared_build_error)?
            {
                if build_state == SharedBuildState::Claimed {
                    queued.insert(path);
                }
            }
        }
        state
            .locality_bypasses
            .retain(|_, bypass| queued.contains(&bypass.oldest_path));
        let started = Instant::now();
        let mut examined_subjects = 0;
        let mut admitted_builds = 0_usize;
        let mut decisions = [0; 4];
        tracing::trace!(
            event = "shared_build.scheduler.examination.started",
            "shared build scheduler examination started"
        );
        let mut cursor = state.last_examined_subject.clone();
        let mut saturated_subjects = std::collections::BTreeSet::new();
        while examined_subjects < MAXIMUM_SCHEDULING_SUBJECTS {
            self.database.wait_for_ownership()?;
            let Some(entry) = persistence::read_next_queued_shared_build(
                &self.database,
                cursor.as_deref(),
                MAXIMUM_SCHEDULING_SUBJECTS,
            )
            .map_err(shared_build_error)?
            else {
                tracing::trace!(
                    event = "shared_build.scheduler.examination.completed",
                    examined_subject_count = examined_subjects,
                    admitted_build_count = admitted_builds,
                    duration_ms = started.elapsed().as_millis(),
                    "shared build scheduler examination completed"
                );
                debug_decisions(state, decisions);
                return Ok(());
            };
            if examined_subjects > 0
                && state.last_admitted_subject.as_deref() == Some(entry.quota_subject.as_str())
            {
                tracing::trace!(
                    event = "shared_build.scheduler.examination.completed",
                    examined_subject_count = examined_subjects,
                    admitted_build_count = admitted_builds,
                    duration_ms = started.elapsed().as_millis(),
                    "shared build scheduler examination completed"
                );
                debug_decisions(state, decisions);
                return Ok(());
            }
            if saturated_subjects.contains(&entry.quota_subject) {
                break;
            }
            cursor = Some(entry.quota_subject.clone());
            state.last_examined_subject = cursor.clone();
            examined_subjects += 1;
            let limits = (self.limits_for_subject)(&entry.quota_subject);
            let subject = entry.quota_subject.clone();
            let mut excluded = BTreeSet::new();
            let candidate = loop {
                let Some(selection) = self.select_subject_node(state, entry.clone(), &excluded)?
                else {
                    decisions[0] += 1;
                    break None;
                };
                let entry = &selection.entry;
                let admission = if persistence::shared_build_waits_for_placement(
                    &self.database,
                    &entry.derivation_path,
                )
                .map_err(shared_build_error)?
                {
                    if !persistence::resume_shared_build_placement(
                        &self.database,
                        &entry.derivation_path,
                        limits.maximum_active_builds(),
                    )
                    .map_err(shared_build_error)?
                    {
                        // Placement resume has a durable FIFO fence in addition to
                        // subject quota. Try the other eligible work, not this hint
                        // again, without spending a locality bypass on a refusal.
                        decisions[1] += 1;
                        excluded.insert(entry.derivation_path.clone());
                        continue;
                    }
                    Ok(())
                } else {
                    persistence::start_queued_shared_build(
                        &self.database,
                        &entry.derivation_path,
                        limits.maximum_active_builds(),
                    )
                    .map(|_| ())
                };
                break Some((selection, admission));
            };
            let Some((selection, admission)) = candidate else {
                saturated_subjects.insert(subject);
                continue;
            };
            let entry = selection.entry;
            match admission {
                Ok(_) => {
                    if selection.boosted {
                        let bypass = state.locality_bypasses.entry(selection.tier).or_insert(
                            LocalityBypasses {
                                count: 0,
                                oldest_path: selection.oldest_path,
                            },
                        );
                        bypass.count += 1;
                    } else {
                        state.locality_bypasses.remove(&selection.tier);
                    }
                    persistence::record_shared_build_scheduler_subject(
                        &self.database,
                        &entry.quota_subject,
                    )
                    .map_err(shared_build_error)?;
                    state.last_admitted_subject = Some(entry.quota_subject);
                    admitted_builds += 1;
                    self.changed.notify_all();
                }
                Err(error) if error.failure() == SharedBuildFailure::Quota => {
                    decisions[2] += 1;
                    saturated_subjects.insert(entry.quota_subject);
                }
                Err(error) if error.failure() == SharedBuildFailure::InvalidState => {
                    decisions[3] += 1;
                }
                Err(error) => return Err(shared_build_error(error)),
            }
        }
        tracing::trace!(
            event = "shared_build.scheduler.examination.completed",
            examined_subject_count = examined_subjects,
            admitted_build_count = admitted_builds,
            duration_ms = started.elapsed().as_millis(),
            "shared build scheduler examination completed"
        );
        debug_decisions(state, decisions);
        Ok(())
    }
}

fn registration_paths(registrations: &BTreeMap<u64, RequestNode>) -> (Vec<&str>, usize) {
    let mut visits = 0;
    let paths = registrations
        .values()
        .map(|node| {
            visits += 1;
            node.derivation_path.as_str()
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    (paths, visits)
}

fn debug_decisions(state: &mut SchedulerState, decisions: [usize; 4]) {
    if tracing::enabled!(tracing::Level::DEBUG) && state.reported_decisions != Some(decisions) {
        tracing::debug!(
            event = "shared_build.scheduler.decision",
            ready_cohort_pending_count = decisions[0],
            placement_quota_wait_count = decisions[1],
            subject_quota_wait_count = decisions[2],
            state_changed_count = decisions[3],
            reason = "examination-summary"
        );
        state.reported_decisions = Some(decisions);
    }
}

fn shared_build_error(error: persistence::SharedBuildError) -> io::Error {
    let kind = if error.failure() == SharedBuildFailure::Quota {
        io::ErrorKind::WouldBlock
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, "shared build scheduling failed")
}

fn locality_candidates<'a>(
    candidates: impl Iterator<Item = (&'a str, usize)>,
    affinities: &BTreeMap<u64, (String, ProducerAvailability)>,
) -> (Vec<(usize, bool)>, u64) {
    let span = tracing::debug_span!(
        "shared_build.scheduler.locality",
        affinity_count = affinities.len()
    );
    let _entered = span.enter();
    let started = tracing::enabled!(tracing::Level::DEBUG).then(Instant::now);
    let mut by_path = BTreeMap::<&str, Vec<&ProducerAvailability>>::new();
    let mut hint_visits = 0_u64;
    for (path, available) in affinities.values() {
        hint_visits += 1;
        by_path.entry(path).or_default().push(available);
    }
    let candidates = candidates
        .map(|(path, priority)| {
            (
                priority,
                by_path.get(path).is_some_and(|hints| {
                    hints.iter().any(|available| {
                        hint_visits += 1;
                        available()
                    })
                }),
            )
        })
        .collect::<Vec<_>>();
    if let Some(started) = started {
        tracing::debug!(
            event = "shared_build.scheduler.locality.completed",
            candidate_count = candidates.len(),
            affinity_count = affinities.len(),
            hint_visits,
            duration_us = started.elapsed().as_micros() as u64
        );
    }
    (candidates, hint_visits)
}

fn choose_locality_node(
    candidates: &[(usize, bool)],
    registered: bool,
    bypasses: u8,
) -> (usize, bool) {
    if bypasses >= 3 {
        return (0, false);
    }
    if !registered {
        let boost = !candidates[0].1 && candidates.get(1).is_some_and(|candidate| candidate.1);
        return (usize::from(boost), boost);
    }
    let baseline = (0..candidates.len())
        .min_by_key(|index| Reverse(candidates[*index].0))
        .unwrap();
    let selected = (0..candidates.len())
        .min_by_key(|index| {
            Reverse(
                candidates[*index]
                    .0
                    .saturating_add(usize::from(candidates[*index].1)),
            )
        })
        .unwrap();
    (selected, selected != baseline)
}

#[cfg(test)]
mod locality_tests {
    use super::*;

    #[test]
    fn producer_availability_preserves_candidate_order_and_live_hint_order() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let ready = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut affinities = BTreeMap::new();
        for (id, path, result) in [
            (0, "second", false),
            (1, "second", true),
            (2, "second", true),
            (3, "other", true),
        ] {
            let calls = calls.clone();
            let ready = ready.clone();
            let available: ProducerAvailability = Box::new(move || {
                calls.lock().unwrap().push(id);
                result && ready.load(Ordering::Relaxed)
            });
            affinities.insert(id, (path.to_owned(), available));
        }
        let candidates = [("first", 8), ("second", 9)];
        assert_eq!(
            locality_candidates(candidates.into_iter(), &affinities).0,
            [(8, false), (9, false)]
        );
        assert_eq!(*calls.lock().unwrap(), [0, 1, 2]);
        calls.lock().unwrap().clear();
        ready.store(true, Ordering::Relaxed);
        assert_eq!(
            locality_candidates(candidates.into_iter(), &affinities).0,
            [(8, false), (9, true)]
        );
        assert_eq!(*calls.lock().unwrap(), [0, 1]);
        affinities.remove(&1);
        calls.lock().unwrap().clear();
        assert_eq!(
            locality_candidates(candidates.into_iter(), &affinities).0,
            [(8, false), (9, true)]
        );
        assert_eq!(*calls.lock().unwrap(), [0, 2]);
    }

    #[test]
    fn producer_availability_work_is_bounded() {
        let paths = (0..256)
            .map(|index| format!("path-{index}"))
            .collect::<Vec<_>>();
        let affinities = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let available: ProducerAvailability = Box::new(|| false);
                (index as u64, (path.clone(), available))
            })
            .collect();
        let (candidates, visits) =
            locality_candidates(paths.iter().map(|path| (path.as_str(), 1)), &affinities);
        assert!(candidates.iter().all(|candidate| *candidate == (1, false)));
        assert!(visits > 0, "selection must report measured work");
        assert!(visits <= 3 * paths.len() as u64, "hint_visits={visits}");
    }

    #[test]
    #[ignore = "manual producer-affinity selection benchmark"]
    fn producer_availability_scale() {
        use std::hint::black_box;
        for count in [4_096, 8_192, 16_384] {
            let paths = (0..count)
                .map(|index| format!("/nix/store/{index:032x}-input.drv"))
                .collect::<Vec<_>>();
            let affinities = paths
                .iter()
                .enumerate()
                .map(|(index, path)| {
                    let available: ProducerAvailability = Box::new(|| false);
                    (index as u64, (path.clone(), available))
                })
                .collect::<BTreeMap<_, _>>();
            let started = Instant::now();
            let (candidates, _) = locality_candidates(
                paths.iter().map(|path| (path.as_str(), 1)),
                black_box(&affinities),
            );
            let elapsed = started.elapsed();
            assert_eq!(candidates.len(), count);
            assert!(candidates.iter().all(|candidate| *candidate == (1, false)));
            assert_eq!(choose_locality_node(&candidates, true, 0), (0, false));
            eprintln!(
                "producer_availability candidates={count} hints={count} elapsed_us={}",
                elapsed.as_micros()
            );
            black_box(candidates);
        }
    }

    #[test]
    fn cancelled_unregistered_baselines_release_bypass_state_on_next_examination() {
        let fixture = telchar_test_support::postgres::PostgresFixture::start();
        persistence::migrate(fixture.url()).unwrap();
        let scheduler =
            SharedBuildScheduler::new(Database::connect(fixture.url()).unwrap(), |_| {
                SchedulingLimits::new(16, 1).unwrap()
            })
            .unwrap();
        let path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-cancelled.drv";
        persistence::claim_shared_build(
            fixture.url(),
            path,
            &[1; 32],
            "local",
            crate::backend::BackendKind::Local,
            crate::backend::BackendKind::Local.capabilities(),
            None,
            &["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-output"],
        )
        .unwrap();
        persistence::enqueue_shared_build(fixture.url(), path, "retired", 16).unwrap();
        let mut state = scheduler.state.lock().unwrap();
        state.locality_bypasses.insert(
            ("retired".into(), None),
            LocalityBypasses {
                count: 3,
                oldest_path: path.into(),
            },
        );
        persistence::complete_shared_build_failure(
            fixture.url(),
            path,
            "cancelled",
            &serde_json::json!({}),
            Duration::from_secs(60),
        )
        .unwrap();
        scheduler.admit_eligible_builds(&mut state).unwrap();
        assert!(state.locality_bypasses.is_empty());
    }

    #[test]
    fn locality_advances_only_one_fifo_position_and_forces_oldest_after_three_bypasses() {
        let candidates = [(0, false), (0, true), (0, true)];
        assert_eq!(choose_locality_node(&candidates, false, 0), (1, true));
        assert_eq!(
            choose_locality_node(&[(0, false), (0, false), (0, true)], false, 0),
            (0, false)
        );
        for bypasses in 0..3 {
            assert_eq!(
                choose_locality_node(&candidates, false, bypasses),
                (1, true)
            );
        }
        assert_eq!(choose_locality_node(&candidates, false, 3), (0, false));
    }

    #[test]
    fn locality_is_one_saturating_chain_point_not_an_affinity_first_sort() {
        assert_eq!(
            choose_locality_node(&[(1, false), (1, true)], true, 0),
            (1, true)
        );
        assert_eq!(
            choose_locality_node(&[(3, false), (1, true)], true, 0),
            (0, false)
        );
        assert_eq!(
            choose_locality_node(&[(usize::MAX, false), (usize::MAX, true)], true, 0),
            (0, false)
        );
        assert_eq!(
            choose_locality_node(&[(1, false), (8, true)], true, 3),
            (0, false)
        );
    }
}

#[cfg(test)]
mod registration_tests {
    use super::*;

    #[test]
    fn selection_path_preparation_visits_distinct_paths_not_duplicate_registrations() {
        let mut registrations = BTreeMap::new();
        for id in 0..2048 {
            registrations.insert(id, RequestNode {
                request_id: "request".into(),
                derivation_path: format!("path-{}", id % 4),
                priority: id as usize,
            });
        }
        let (paths, visits) = registration_paths(&registrations);
        assert_eq!(paths, ["path-0", "path-1", "path-2", "path-3"]);
        assert!(visits > 0);
        assert!(visits <= paths.len(), "path preparation visits={visits}");
    }

    #[test]
    #[ignore = "manual registration selection-path preparation benchmark"]
    fn registration_selection_scale() {
        use std::hint::black_box;
        for count in [4096, 8192, 16384] {
            for distinct in [4, count] {
                let started = Instant::now();
                let mut registrations = BTreeMap::new();
                for id in 0..count {
                    registrations.insert(id as u64, RequestNode {
                        request_id: format!("request-{}", id % 16),
                        derivation_path: format!("/nix/store/{:032x}-input.drv", id % distinct),
                        priority: id % 8,
                    });
                }
                let register = started.elapsed();
                let started = Instant::now();
                for _ in 0..100 {
                    black_box(registration_paths(black_box(&registrations)));
                }
                let selection = started.elapsed();
                let started = Instant::now();
                for id in 0..count as u64 {
                    if let Some(node) = registrations.remove(&id) {
                        black_box(registrations.values().any(|other| other.request_id == node.request_id));
                    }
                }
                eprintln!("registration_scale count={count} distinct={distinct} iterations=100 register_us={} selection_paths_us={} teardown_us={}", register.as_micros(), selection.as_micros(), started.elapsed().as_micros());
            }
        }
    }
}

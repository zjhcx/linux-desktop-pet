//! Deterministic process-based desktop pet scheduling state machine.
use crate::config::{RuleMode, SchedulerConfig};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum ScheduleAction {
    Start {
        pet: String,
        margin_right: i32,
        margin_bottom: i32,
        reason: String,
    },
    Stop {
        pet: String,
        reason: String,
    },
}

#[derive(Clone, Debug, Default)]
struct TrackState {
    first_seen_at: Option<u64>,
    last_seen_at: Option<u64>,
    assigned_slot: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PetStatus {
    pub pet: String,
    pub mode: RuleMode,
    pub enabled: bool,
    pub priority: i32,
    pub matched_count: usize,
    pub desired: bool,
    pub managed_running: bool,
    pub external_running: bool,
    pub slot: Option<usize>,
    pub margin_right: Option<i32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScheduleReport {
    pub enabled: bool,
    pub max_concurrent: Option<usize>,
    pub active_count: usize,
    pub actions: Vec<ScheduleAction>,
    pub pets: Vec<PetStatus>,
}

pub struct Scheduler {
    tracks: HashMap<String, TrackState>,
}

impl Scheduler {
    pub fn new() -> Self {
        Self {
            tracks: HashMap::new(),
        }
    }

    /// Evaluates one scheduling tick against observed process counts and running pets.
    pub fn tick(
        &mut self,
        cfg: &SchedulerConfig,
        now_ms: u64,
        observed_counts: &HashMap<String, usize>,
        running_managed: &HashSet<String>,
        running_external: &HashSet<String>,
    ) -> ScheduleReport {
        if !cfg.enabled {
            let mut actions = Vec::new();
            let mut pets = Vec::new();
            for rule in &cfg.rules {
                let is_managed = running_managed.contains(&rule.pet);
                let is_external = running_external.contains(&rule.pet);
                if is_managed {
                    actions.push(ScheduleAction::Stop {
                        pet: rule.pet.clone(),
                        reason: "scheduler disabled".into(),
                    });
                }
                pets.push(PetStatus {
                    pet: rule.pet.clone(),
                    mode: rule.mode,
                    enabled: rule.enabled,
                    priority: rule.priority,
                    matched_count: *observed_counts.get(&rule.pet).unwrap_or(&0),
                    desired: false,
                    managed_running: is_managed,
                    external_running: is_external,
                    slot: None,
                    margin_right: None,
                });
            }
            return ScheduleReport {
                enabled: false,
                max_concurrent: cfg.max_concurrent,
                active_count: running_external.len(),
                actions,
                pets,
            };
        }

        // First update match timestamps for every configured rule.
        struct Candidate<'a> {
            rule_idx: usize,
            pet: &'a str,
            is_always: bool,
            priority: i32,
            matched_count: usize,
            last_seen_at: u64,
            reason: String,
        }

        let mut candidates: Vec<Candidate<'_>> = Vec::new();
        let configured_pets: HashSet<&str> = cfg.rules.iter().map(|r| r.pet.as_str()).collect();

        for (idx, rule) in cfg.rules.iter().enumerate() {
            let count = *observed_counts.get(&rule.pet).unwrap_or(&0);
            let is_managed = running_managed.contains(&rule.pet);
            let is_external = running_external.contains(&rule.pet);
            let track = self.tracks.entry(rule.pet.clone()).or_default();

            if count > 0 {
                if track.first_seen_at.is_none() {
                    track.first_seen_at = Some(now_ms);
                }
                track.last_seen_at = Some(now_ms);
            } else {
                track.first_seen_at = None;
            }

            if !rule.enabled || rule.mode == RuleMode::Manual {
                track.assigned_slot = None;
                continue;
            }

            match rule.mode {
                RuleMode::Always => {
                    candidates.push(Candidate {
                        rule_idx: idx,
                        pet: &rule.pet,
                        is_always: true,
                        priority: rule.priority,
                        matched_count: count,
                        last_seen_at: track.last_seen_at.unwrap_or(0),
                        reason: "mode=always".into(),
                    });
                }
                RuleMode::Auto => {
                    let already_running = is_managed || is_external;
                    let debounced = track
                        .first_seen_at
                        .is_some_and(|t| now_ms.saturating_sub(t) >= cfg.start_debounce_ms);
                    let in_grace = is_managed
                        && count == 0
                        && track
                            .last_seen_at
                            .is_some_and(|t| now_ms.saturating_sub(t) < cfg.exit_grace_ms);

                    if count > 0 && (already_running || debounced) {
                        candidates.push(Candidate {
                            rule_idx: idx,
                            pet: &rule.pet,
                            is_always: false,
                            priority: rule.priority,
                            matched_count: count,
                            last_seen_at: track.last_seen_at.unwrap_or(0),
                            reason: format!("matched {count} process(es)"),
                        });
                    } else if in_grace {
                        candidates.push(Candidate {
                            rule_idx: idx,
                            pet: &rule.pet,
                            is_always: false,
                            priority: rule.priority,
                            matched_count: 0,
                            last_seen_at: track.last_seen_at.unwrap_or(0),
                            reason: "exit grace period".into(),
                        });
                    }
                }
                RuleMode::Manual => unreachable!(),
            }
        }

        // Rank desired candidates: Always > higher priority > more matched processes > more recent > rule order.
        candidates.sort_by(|a, b| {
            b.is_always
                .cmp(&a.is_always)
                .then_with(|| b.priority.cmp(&a.priority))
                .then_with(|| b.matched_count.cmp(&a.matched_count))
                .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
                .then_with(|| a.rule_idx.cmp(&b.rule_idx))
        });

        let limit = cfg.max_concurrent.unwrap_or(usize::MAX);
        // Externally running pets occupy concurrent slots so we do not exceed the budget.
        let mut selected: HashSet<String> = running_external.iter().cloned().collect();
        let mut start_reasons: HashMap<String, String> = HashMap::new();
        for c in &candidates {
            if selected.contains(c.pet) {
                continue;
            }
            if selected.len() >= limit {
                break;
            }
            selected.insert(c.pet.to_owned());
            start_reasons.insert(c.pet.to_owned(), c.reason.clone());
        }

        // Preserve existing slots for pets that stay active; free slots for those leaving.
        let mut used_slots: HashSet<usize> = HashSet::new();
        for (pet, track) in &mut self.tracks {
            if selected.contains(pet) {
                if let Some(slot) = track.assigned_slot {
                    if used_slots.insert(slot) {
                        continue;
                    }
                    track.assigned_slot = None;
                }
            } else {
                track.assigned_slot = None;
            }
        }

        let mut actions = Vec::new();

        // Stop any managed pet no longer in `selected` (or removed from config).
        let mut to_stop: Vec<String> = running_managed
            .iter()
            .filter(|pet| !selected.contains(*pet) || !configured_pets.contains(pet.as_str()))
            .cloned()
            .collect();
        to_stop.sort();
        for pet in to_stop {
            let reason = match cfg.rules.iter().find(|r| r.pet == pet) {
                None => "removed from rules".into(),
                Some(r) if !r.enabled => "rule disabled".into(),
                Some(r) if r.mode == RuleMode::Manual => "mode=manual".into(),
                Some(_) if *observed_counts.get(&pet).unwrap_or(&0) > 0 => {
                    format!("preempted by max_concurrent={limit}")
                }
                Some(_) => "target process exited".into(),
            };
            actions.push(ScheduleAction::Stop { pet, reason });
        }

        // Assign lowest available slot to newly selected pets and emit Start actions.
        let alloc_slot = |used: &mut HashSet<usize>| -> usize {
            let mut slot = 0;
            while !used.insert(slot) {
                slot += 1;
            }
            slot
        };

        let mut pets_status = Vec::with_capacity(cfg.rules.len());
        for rule in &cfg.rules {
            let count = *observed_counts.get(&rule.pet).unwrap_or(&0);
            let is_managed = running_managed.contains(&rule.pet);
            let is_external = running_external.contains(&rule.pet);
            let is_selected = selected.contains(&rule.pet);

            let slot = if is_selected {
                let track = self.tracks.entry(rule.pet.clone()).or_default();
                let s = track
                    .assigned_slot
                    .unwrap_or_else(|| alloc_slot(&mut used_slots));
                track.assigned_slot = Some(s);
                Some(s)
            } else {
                None
            };

            let margin_right = slot.map(|s| {
                if cfg.auto_slot {
                    cfg.base_margin_right + (s as i32) * cfg.slot_spacing
                } else {
                    cfg.base_margin_right
                }
            });

            if is_selected && !is_managed && !is_external {
                actions.push(ScheduleAction::Start {
                    pet: rule.pet.clone(),
                    margin_right: margin_right.unwrap_or(cfg.base_margin_right),
                    margin_bottom: cfg.margin_bottom,
                    reason: start_reasons
                        .remove(&rule.pet)
                        .unwrap_or_else(|| "scheduled".into()),
                });
            }

            pets_status.push(PetStatus {
                pet: rule.pet.clone(),
                mode: rule.mode,
                enabled: rule.enabled,
                priority: rule.priority,
                matched_count: count,
                desired: is_selected,
                managed_running: is_managed,
                external_running: is_external,
                slot,
                margin_right,
            });
        }

        ScheduleReport {
            enabled: true,
            max_concurrent: cfg.max_concurrent,
            active_count: selected.len(),
            actions,
            pets: pets_status,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PetRule;

    fn test_cfg(max: Option<usize>) -> SchedulerConfig {
        SchedulerConfig {
            enabled: true,
            poll_interval_ms: 1000,
            max_concurrent: max,
            start_debounce_ms: 1500,
            exit_grace_ms: 5000,
            auto_slot: true,
            slot_spacing: 300,
            base_margin_right: 4,
            margin_bottom: 20,
            rules: vec![
                PetRule {
                    pet: "claude-girl".into(),
                    enabled: true,
                    mode: RuleMode::Auto,
                    priority: 100,
                    match_patterns: vec!["claude".into()],
                },
                PetRule {
                    pet: "codex-girl".into(),
                    enabled: true,
                    mode: RuleMode::Auto,
                    priority: 90,
                    match_patterns: vec!["codex".into()],
                },
                PetRule {
                    pet: "kimi-girl".into(),
                    enabled: true,
                    mode: RuleMode::Auto,
                    priority: 60,
                    match_patterns: vec!["kimi".into()],
                },
            ],
        }
    }

    #[test]
    fn debounce_and_exit_grace_prevent_flicker() {
        let cfg = test_cfg(Some(2));
        let mut sched = Scheduler::new();
        let mut counts = HashMap::new();
        counts.insert("claude-girl".into(), 1);
        let managed = HashSet::new();
        let external = HashSet::new();

        // First sighting: held back by start_debounce_ms (1500ms).
        let r0 = sched.tick(&cfg, 0, &counts, &managed, &external);
        assert!(r0.actions.is_empty());

        // Still within debounce.
        let r1 = sched.tick(&cfg, 1000, &counts, &managed, &external);
        assert!(r1.actions.is_empty());

        // Past debounce: Start emitted.
        let r2 = sched.tick(&cfg, 1600, &counts, &managed, &external);
        assert_eq!(
            r2.actions,
            vec![ScheduleAction::Start {
                pet: "claude-girl".into(),
                margin_right: 4,
                margin_bottom: 20,
                reason: "matched 1 process(es)".into(),
            }]
        );

        // Now mark it running and disappear from /proc.
        let managed: HashSet<String> = ["claude-girl".into()].into_iter().collect();
        let empty = HashMap::new();
        let r3 = sched.tick(&cfg, 3000, &empty, &managed, &external);
        assert!(r3.actions.is_empty()); // within exit_grace_ms (5000ms since last seen at 1600ms)

        let r4 = sched.tick(&cfg, 6700, &empty, &managed, &external);
        assert_eq!(
            r4.actions,
            vec![ScheduleAction::Stop {
                pet: "claude-girl".into(),
                reason: "target process exited".into(),
            }]
        );
    }

    #[test]
    fn preempts_lower_priority_when_max_concurrent_reached() {
        let mut cfg = test_cfg(Some(1));
        cfg.start_debounce_ms = 0;
        let mut sched = Scheduler::new();

        let mut counts = HashMap::new();
        counts.insert("kimi-girl".into(), 1);
        let r0 = sched.tick(&cfg, 0, &counts, &HashSet::new(), &HashSet::new());
        assert!(matches!(
            r0.actions.as_slice(),
            [ScheduleAction::Start { pet, margin_right: 4, .. }] if pet == "kimi-girl"
        ));

        let managed: HashSet<String> = ["kimi-girl".into()].into_iter().collect();
        counts.insert("claude-girl".into(), 1);
        let r1 = sched.tick(&cfg, 1000, &counts, &managed, &HashSet::new());
        assert_eq!(r1.actions.len(), 2);
        assert!(matches!(
            &r1.actions[0],
            ScheduleAction::Stop { pet, .. } if pet == "kimi-girl"
        ));
        assert!(matches!(
            &r1.actions[1],
            ScheduleAction::Start { pet, margin_right: 4, .. } if pet == "claude-girl"
        ));
    }

    #[test]
    fn assigns_non_overlapping_slots_and_respects_external_pets() {
        let mut cfg = test_cfg(Some(3));
        cfg.start_debounce_ms = 0;
        let mut sched = Scheduler::new();

        let mut counts = HashMap::new();
        counts.insert("claude-girl".into(), 1);
        counts.insert("codex-girl".into(), 1);
        let external: HashSet<String> = ["claude-girl".into()].into_iter().collect();

        let r0 = sched.tick(&cfg, 0, &counts, &HashSet::new(), &external);
        // claude-girl is external (slot 0, margin_right 4) — not started again.
        // codex-girl gets slot 1 (margin_right 304).
        assert_eq!(
            r0.actions,
            vec![ScheduleAction::Start {
                pet: "codex-girl".into(),
                margin_right: 304,
                margin_bottom: 20,
                reason: "matched 1 process(es)".into(),
            }]
        );
    }

    #[test]
    fn always_mode_starts_without_process_and_manual_is_ignored() {
        let mut cfg = test_cfg(Some(2));
        cfg.start_debounce_ms = 0;
        cfg.rules[0].mode = RuleMode::Always;
        cfg.rules[1].mode = RuleMode::Manual;
        let mut sched = Scheduler::new();

        let mut counts = HashMap::new();
        counts.insert("codex-girl".into(), 3);
        let r0 = sched.tick(&cfg, 0, &counts, &HashSet::new(), &HashSet::new());
        assert_eq!(
            r0.actions,
            vec![ScheduleAction::Start {
                pet: "claude-girl".into(),
                margin_right: 4,
                margin_bottom: 20,
                reason: "mode=always".into(),
            }]
        );
    }
}

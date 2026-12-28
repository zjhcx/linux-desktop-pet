//! Template-driven pet state machine for the All-in-One binary.
use crate::character;
use crate::sensors::state::DerivedState;

pub const HAPPY_SKIP_MS: u64 = 3_000;

const ACTION_STEPS: &[&str] = &["idle", "idle", "typing", "idle", "music"];

fn nanos() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Idle,
    Random,
    Walk,
}

const STEPS: &[Step] = &[
    Step::Idle,
    Step::Idle,
    Step::Random,
    Step::Idle,
    Step::Idle,
    Step::Random,
    Step::Walk,
];

const LAZY_START: u64 = u64::MAX;

pub struct Pet {
    mode: String,
    spotify_playing: bool,
    hour: u32,
    battery_pct: u32,
    was_charging: bool,
    current_pose: String,
    clip_start: u64,
    clip_end: u64,
    step_idx: usize,
    action_idx: usize,
    walk_count: u32,
    walk_dir: i32,
    walk_x0: i32,
    pos_x: i32,
    pos_y: i32,
    max_x: i32,
    dragging: bool,
    happy_until: u64,
    copy_until: u64,
    charge_pending: bool,
    last_random: Option<String>,
}

impl Pet {
    pub fn new() -> Self {
        Self {
            mode: "awake".into(),
            spotify_playing: false,
            hour: 12,
            battery_pct: 100,
            was_charging: true,
            current_pose: "idle".into(),
            clip_start: LAZY_START,
            clip_end: 0,
            step_idx: 0,
            action_idx: 0,
            walk_count: 0,
            walk_dir: -1,
            walk_x0: 0,
            pos_x: 0,
            pos_y: 0,
            max_x: 0,
            dragging: false,
            happy_until: 0,
            copy_until: 0,
            charge_pending: false,
            last_random: None,
        }
    }

    pub fn apply(&mut self, state: &DerivedState) {
        self.mode = state.mode.clone();
        self.spotify_playing = state.spotify_playing;
        self.hour = state.hour;
        if state.is_charging && !self.was_charging {
            self.charge_pending = true;
        }
        self.was_charging = state.is_charging;
        self.battery_pct = state.battery_pct;
    }

    pub fn on_click(&mut self, now: u64) {
        let happy_ms = character::active().timing.happy_ms;
        self.happy_until = now.saturating_add(happy_ms);
        self.current_pose = "happy".into();
        self.clip_start = now;
        self.clip_end = self.happy_until;
    }

    pub fn on_copy(&mut self, now: u64) {
        let clip_ms = character::active().timing.clip_ms;
        self.copy_until = now.saturating_add(clip_ms);
    }

    pub fn on_drag(&mut self) {
        self.dragging = true;
        self.current_pose = "dragged".into();
        self.clip_start = LAZY_START;
    }

    pub fn on_drag_end(&mut self) {
        self.dragging = false;
        self.clip_start = LAZY_START;
        self.clip_end = 0;
    }

    pub fn sync_pos(&mut self, x: i32, y: i32) {
        self.pos_x = x;
        self.pos_y = y;
    }

    pub fn set_max_x(&mut self, max_x: i32) {
        self.max_x = max_x.max(0);
    }

    pub fn pos(&self) -> (i32, i32) {
        (self.pos_x, self.pos_y)
    }

    pub fn clip_start(&self) -> u64 {
        self.clip_start
    }

    pub fn walking(&self) -> bool {
        self.current_pose == "walk-left" || self.current_pose == "walk-right"
    }

    fn pick_random(&mut self) -> String {
        let tpl = character::active();
        let pool: &[String] = if !tpl.easter_actions.is_empty() {
            &tpl.easter_actions
        } else if !tpl.special.is_empty() {
            &tpl.special
        } else {
            character::discovered_easter_actions()
        };
        if pool.is_empty() {
            return "idle".into();
        }
        let mut idx = (nanos() as usize) % pool.len();
        if pool.len() > 1 && self.last_random.as_deref() == Some(pool[idx].as_str()) {
            idx = (idx + 1) % pool.len();
        }
        let chosen = pool[idx].clone();
        self.last_random = Some(chosen.clone());
        chosen
    }

    fn choose_next_pose(&mut self) -> String {
        let tpl = character::active();
        if self.charge_pending {
            self.charge_pending = false;
            return "charging".into();
        }
        if !self.was_charging && self.battery_pct <= tpl.timing.low_battery_pct {
            return "low-battery".into();
        }
        if self.spotify_playing {
            return "dance".into();
        }
        if self.hour < 6 {
            let p = if self.step_idx % 2 == 0 {
                "late-night"
            } else {
                "asleep"
            };
            self.step_idx += 1;
            return p.into();
        }
        if self.mode == "action" {
            let p = ACTION_STEPS[self.action_idx % ACTION_STEPS.len()];
            self.action_idx += 1;
            return p.into();
        }
        let step = STEPS[self.step_idx % STEPS.len()];
        self.step_idx += 1;
        match step {
            Step::Idle => "idle".into(),
            Step::Random => self.pick_random(),
            Step::Walk => {
                self.walk_dir = if (self.walk_count / 2) % 2 == 0 {
                    -1
                } else {
                    1
                };
                self.walk_count += 1;
                self.walk_x0 = self.pos_x;
                if self.walk_dir < 0 {
                    "walk-left".into()
                } else {
                    "walk-right".into()
                }
            }
        }
    }

    pub fn tick(&mut self, now: u64) -> Option<&str> {
        let timing = &character::active().timing;
        if self.clip_start == LAZY_START {
            self.clip_start = now;
            self.clip_end = now.saturating_add(timing.clip_ms);
        }
        if self.dragging {
            self.current_pose = "dragged".into();
            return Some(&self.current_pose);
        }
        if now < self.happy_until {
            self.current_pose = "happy".into();
            return Some(&self.current_pose);
        }
        if now < self.copy_until {
            self.current_pose = "copy".into();
            return Some(&self.current_pose);
        }
        if now >= self.clip_end {
            self.current_pose = self.choose_next_pose();
            self.clip_start = now;
            self.clip_end = now.saturating_add(timing.clip_ms);
        }
        if self.walking() {
            let elapsed = now.saturating_sub(self.clip_start);
            if elapsed >= timing.walk_start_ms {
                let moving = (elapsed - timing.walk_start_ms).min(timing.walk_move_ms);
                let dist = timing.walk_px_per_sec * timing.walk_move_ms as i32 / 1000;
                let dx = (self.walk_dir * dist) as i64;
                let x = self.walk_x0 + ((dx * moving as i64) / timing.walk_move_ms as i64) as i32;
                self.pos_x = x.clamp(0, self.max_x);
            }
        }
        Some(&self.current_pose)
    }
}

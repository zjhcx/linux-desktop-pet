//! Shared configuration loading and hot-reload watcher for the scheduler.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const ALL_PETS: &[&str] = &[
    "claude-girl",
    "codex-girl",
    "dsh-girl",
    "grok-girl",
    "qwen-girl",
    "gemini-girl",
    "glm-girl",
    "kimi-girl",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleMode {
    #[default]
    Auto,
    Always,
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PetRule {
    pub pet: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub mode: RuleMode,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default, rename = "match")]
    pub match_patterns: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_priority() -> i32 {
    100
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerConfig {
    pub enabled: bool,
    pub poll_interval_ms: u64,
    pub max_concurrent: Option<usize>,
    pub start_debounce_ms: u64,
    pub exit_grace_ms: u64,
    pub auto_slot: bool,
    pub slot_spacing: i32,
    pub base_margin_right: i32,
    pub margin_bottom: i32,
    pub rules: Vec<PetRule>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_interval_ms: 2_000,
            max_concurrent: Some(4),
            start_debounce_ms: 1_500,
            exit_grace_ms: 10_000,
            auto_slot: true,
            slot_spacing: 300,
            base_margin_right: 4,
            margin_bottom: 20,
            rules: default_rules(),
        }
    }
}

pub fn default_rules() -> Vec<PetRule> {
    let entries: &[(&str, i32, &[&str])] = &[
        ("claude-girl", 100, &["claude"]),
        ("codex-girl", 95, &["codex"]),
        ("dsh-girl", 90, &["dsh-tui", "dsh"]),
        ("grok-girl", 85, &["grok"]),
        ("qwen-girl", 80, &["qwen"]),
        ("gemini-girl", 75, &["agy", "gemini"]),
        ("glm-girl", 70, &["zcode", "glm"]),
        ("kimi-girl", 65, &["kimi"]),
    ];
    entries
        .iter()
        .map(|(pet, priority, patterns)| PetRule {
            pet: (*pet).to_owned(),
            enabled: true,
            mode: RuleMode::Auto,
            priority: *priority,
            match_patterns: patterns.iter().map(|s| (*s).to_owned()).collect(),
        })
        .collect()
}

impl SchedulerConfig {
    pub fn parse(raw: &Value) -> Result<Self, String> {
        if !raw.is_object() {
            return Err("configuration root must be an object".into());
        }
        let mut cfg = Self::default();
        let Some(section) = raw.get("scheduler") else {
            return Ok(cfg);
        };
        if !section.is_object() {
            return Err("scheduler must be an object".into());
        }

        if let Some(v) = section.get("enabled") {
            cfg.enabled = v.as_bool().ok_or("scheduler.enabled must be a boolean")?;
        }
        if let Some(v) = section.get("poll_interval_ms") {
            let ms = v
                .as_u64()
                .filter(|&n| n >= 200)
                .ok_or("scheduler.poll_interval_ms must be an integer >= 200")?;
            cfg.poll_interval_ms = ms;
        }
        if let Some(v) = section.get("max_concurrent") {
            if v.is_null() {
                cfg.max_concurrent = None;
            } else {
                let max = v
                    .as_u64()
                    .filter(|&n| n >= 1)
                    .ok_or("scheduler.max_concurrent must be an integer >= 1 or null")?;
                cfg.max_concurrent = Some(max as usize);
            }
        }
        if let Some(v) = section.get("start_debounce_ms") {
            cfg.start_debounce_ms = v
                .as_u64()
                .ok_or("scheduler.start_debounce_ms must be a non-negative integer")?;
        }
        if let Some(v) = section.get("exit_grace_ms") {
            cfg.exit_grace_ms = v
                .as_u64()
                .ok_or("scheduler.exit_grace_ms must be a non-negative integer")?;
        }
        if let Some(v) = section.get("auto_slot") {
            cfg.auto_slot = v.as_bool().ok_or("scheduler.auto_slot must be a boolean")?;
        }
        if let Some(v) = section.get("slot_spacing") {
            let val = v
                .as_i64()
                .filter(|&n| (0..=4096).contains(&n))
                .ok_or("scheduler.slot_spacing must be an integer between 0 and 4096")?;
            cfg.slot_spacing = val as i32;
        }
        if let Some(v) = section.get("base_margin_right") {
            let val = v
                .as_i64()
                .filter(|&n| (0..=8192).contains(&n))
                .ok_or("scheduler.base_margin_right must be an integer between 0 and 8192")?;
            cfg.base_margin_right = val as i32;
        }
        if let Some(v) = section.get("margin_bottom") {
            let val = v
                .as_i64()
                .filter(|&n| (0..=4096).contains(&n))
                .ok_or("scheduler.margin_bottom must be an integer between 0 and 4096")?;
            cfg.margin_bottom = val as i32;
        }
        if let Some(v) = section.get("rules") {
            if v.is_array() {
                let parsed: Vec<PetRule> = serde_json::from_value(v.clone())
                    .map_err(|e| format!("invalid scheduler.rules array: {e}"))?;
                validate_rules(&parsed)?;
                cfg.rules = parsed;
            } else if v.is_object() {
                let map = v.as_object().unwrap();
                for (pet, override_val) in map {
                    if !override_val.is_object() {
                        return Err(format!("scheduler.rules.{pet} must be an object"));
                    }
                    let existing = cfg.rules.iter_mut().find(|r| r.pet == *pet);
                    if let Some(rule) = existing {
                        apply_rule_override(rule, override_val)?;
                    } else {
                        let mut rule = PetRule {
                            pet: pet.clone(),
                            enabled: true,
                            mode: RuleMode::Auto,
                            priority: 50,
                            match_patterns: Vec::new(),
                        };
                        apply_rule_override(&mut rule, override_val)?;
                        cfg.rules.push(rule);
                    }
                }
                validate_rules(&cfg.rules)?;
            } else {
                return Err("scheduler.rules must be an array or object".into());
            }
        }
        Ok(cfg)
    }
}

fn apply_rule_override(rule: &mut PetRule, val: &Value) -> Result<(), String> {
    if let Some(v) = val.get("enabled") {
        rule.enabled = v
            .as_bool()
            .ok_or_else(|| format!("scheduler.rules.{}.enabled must be a boolean", rule.pet))?;
    }
    if let Some(v) = val.get("mode") {
        rule.mode = serde_json::from_value(v.clone())
            .map_err(|_| format!("scheduler.rules.{}.mode must be auto, always, or manual", rule.pet))?;
    }
    if let Some(v) = val.get("priority") {
        rule.priority = v
            .as_i64()
            .ok_or_else(|| format!("scheduler.rules.{}.priority must be an integer", rule.pet))?
            as i32;
    }
    if let Some(v) = val.get("match") {
        let arr = v
            .as_array()
            .ok_or_else(|| format!("scheduler.rules.{}.match must be an array of strings", rule.pet))?;
        let mut patterns = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("scheduler.rules.{}.match entries must be non-empty strings", rule.pet))?;
            patterns.push(s.to_owned());
        }
        rule.match_patterns = patterns;
    }
    Ok(())
}

fn validate_rules(rules: &[PetRule]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for rule in rules {
        if rule.pet.is_empty() || rule.pet.contains('/') || rule.pet.contains("..") {
            return Err(format!("invalid pet name in scheduler rule: {:?}", rule.pet));
        }
        if !seen.insert(rule.pet.as_str()) {
            return Err(format!("duplicate scheduler rule for pet: {}", rule.pet));
        }
        for p in &rule.match_patterns {
            if p.is_empty() {
                return Err(format!("empty match pattern in rule for {}", rule.pet));
            }
        }
    }
    Ok(())
}

fn xdg(key: &str, fallback: &str) -> PathBuf {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback)
        })
}

pub fn default_config_path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("desktop-pet/desktop-pet.json")
}

pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("pet")
}

pub fn status_path() -> PathBuf {
    state_dir().join("scheduler-status.json")
}

pub struct ConfigWatcher {
    path: PathBuf,
    previous: Option<Vec<u8>>,
    pub current: SchedulerConfig,
}

impl ConfigWatcher {
    pub fn new(path: PathBuf) -> Result<Self, String> {
        let previous = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let raw = match &previous {
            Some(bytes) => {
                serde_json::from_slice(bytes).map_err(|e| format!("{}: {e}", path.display()))?
            }
            None => serde_json::json!({}),
        };
        let current = SchedulerConfig::parse(&raw)?;
        Ok(Self {
            path,
            previous,
            current,
        })
    }

    pub fn poll(&mut self) -> bool {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                eprintln!("config read {}: {e}", self.path.display());
                return false;
            }
        };
        if self.previous == bytes {
            return false;
        }
        self.previous = bytes;
        let result = self
            .previous
            .as_ref()
            .map_or(Ok(serde_json::json!({})), |b| {
                serde_json::from_slice(b).map_err(|e| e.to_string())
            })
            .and_then(|v| SchedulerConfig::parse(&v));
        match result {
            Ok(next) => {
                let changed = self.current != next;
                self.current = next;
                changed
            }
            Err(e) => {
                eprintln!("scheduler config rejected (keeping last valid): {e}");
                false
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_cover_all_eight_pets() {
        let cfg = SchedulerConfig::parse(&serde_json::json!({})).unwrap();
        assert_eq!(cfg.rules.len(), 8);
        assert_eq!(cfg.max_concurrent, Some(4));
        assert!(cfg.enabled);
        let names: Vec<&str> = cfg.rules.iter().map(|r| r.pet.as_str()).collect();
        assert_eq!(names, ALL_PETS);
    }

    #[test]
    fn object_rules_override_individual_pets() {
        let raw = serde_json::json!({
            "scheduler": {
                "max_concurrent": 2,
                "rules": {
                    "claude-girl": { "mode": "always", "priority": 200 },
                    "kimi-girl": { "enabled": false, "match": ["kimi", "kimi-cli"] }
                }
            }
        });
        let cfg = SchedulerConfig::parse(&raw).unwrap();
        assert_eq!(cfg.max_concurrent, Some(2));
        let claude = cfg.rules.iter().find(|r| r.pet == "claude-girl").unwrap();
        assert_eq!(claude.mode, RuleMode::Always);
        assert_eq!(claude.priority, 200);
        let kimi = cfg.rules.iter().find(|r| r.pet == "kimi-girl").unwrap();
        assert!(!kimi.enabled);
        assert_eq!(kimi.match_patterns, vec!["kimi", "kimi-cli"]);
        let codex = cfg.rules.iter().find(|r| r.pet == "codex-girl").unwrap();
        assert_eq!(codex.mode, RuleMode::Auto);
        assert!(codex.enabled);
    }

    #[test]
    fn array_rules_replace_defaults_and_reject_duplicates() {
        let ok = serde_json::json!({
            "scheduler": {
                "rules": [
                    { "pet": "claude-girl", "match": ["claude"] }
                ]
            }
        });
        let cfg = SchedulerConfig::parse(&ok).unwrap();
        assert_eq!(cfg.rules.len(), 1);

        let dup = serde_json::json!({
            "scheduler": {
                "rules": [
                    { "pet": "claude-girl", "match": ["claude"] },
                    { "pet": "claude-girl", "match": ["other"] }
                ]
            }
        });
        assert!(SchedulerConfig::parse(&dup).is_err());
    }

    #[test]
    fn rejects_invalid_values() {
        let bad_poll = serde_json::json!({ "scheduler": { "poll_interval_ms": 50 } });
        assert!(SchedulerConfig::parse(&bad_poll).is_err());

        let bad_max = serde_json::json!({ "scheduler": { "max_concurrent": 0 } });
        assert!(SchedulerConfig::parse(&bad_max).is_err());

        let null_max = serde_json::json!({ "scheduler": { "max_concurrent": null } });
        assert_eq!(
            SchedulerConfig::parse(&null_max).unwrap().max_concurrent,
            None
        );
    }

    #[test]
    fn watcher_retains_last_valid_on_corrupt_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop-pet.json");
        let mut w = ConfigWatcher::new(path.clone()).unwrap();
        assert_eq!(w.current.max_concurrent, Some(4));

        std::fs::write(&path, b"{broken").unwrap();
        assert!(!w.poll());
        assert_eq!(w.current.max_concurrent, Some(4));

        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "scheduler": { "max_concurrent": 6 }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(w.poll());
        assert_eq!(w.current.max_concurrent, Some(6));
    }
}

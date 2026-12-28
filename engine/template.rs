//! Dynamic pet template manifest, `extends` inheritance resolver, and discovery.
//! Allows running multiple desktop pets based on the same template without recompiling.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub const REQUIRED_POSES: &[&str] = &[
    "idle",
    "happy",
    "dance",
    "typing",
    "music",
    "walk-left",
    "walk-right",
    "copy",
    "charging",
    "low-battery",
    "late-night",
    "drowsy",
    "asleep",
    "dragged",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateTiming {
    pub clip_ms: u64,
    pub happy_ms: u64,
    pub happy_skip_ms: u64,
    pub walk_start_ms: u64,
    pub walk_move_ms: u64,
    pub walk_px_per_sec: i32,
    pub low_battery_pct: u32,
}

impl Default for TemplateTiming {
    fn default() -> Self {
        Self {
            clip_ms: 10_000,
            happy_ms: 7_000,
            happy_skip_ms: 3_000,
            walk_start_ms: 3_000,
            walk_move_ms: 2_000,
            walk_px_per_sec: 60,
            low_battery_pct: 20,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimingOverride {
    pub clip_ms: Option<u64>,
    pub happy_ms: Option<u64>,
    pub happy_skip_ms: Option<u64>,
    pub walk_start_ms: Option<u64>,
    pub walk_move_ms: Option<u64>,
    pub walk_px_per_sec: Option<i32>,
    pub low_battery_pct: Option<u32>,
}

impl TimingOverride {
    fn apply_to(&self, target: &mut TemplateTiming) {
        if let Some(v) = self.clip_ms {
            target.clip_ms = v;
        }
        if let Some(v) = self.happy_ms {
            target.happy_ms = v;
        }
        if let Some(v) = self.happy_skip_ms {
            target.happy_skip_ms = v;
        }
        if let Some(v) = self.walk_start_ms {
            target.walk_start_ms = v;
        }
        if let Some(v) = self.walk_move_ms {
            target.walk_move_ms = v;
        }
        if let Some(v) = self.walk_px_per_sec {
            target.walk_px_per_sec = v;
        }
        if let Some(v) = self.low_battery_pct {
            target.low_battery_pct = v;
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClickOverride {
    pub left: Option<String>,
    pub middle: Option<String>,
    pub right: Option<String>,
}

/// Raw on-disk JSON manifest. Fields omitted in a child manifest are inherited
/// from its `extends` parent template.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateManifest {
    pub name: Option<String>,
    pub extends: Option<String>,
    pub description: Option<String>,
    pub premultiply: Option<bool>,
    pub codex_repairs: Option<bool>,
    pub media_dir: Option<String>,
    pub timing: Option<TimingOverride>,
    pub poses: Option<BTreeMap<String, String>>,
    pub easter_actions: Option<Vec<String>>,
    pub special: Option<Vec<String>>,
    pub click: Option<ClickOverride>,
}

/// Fully resolved runtime template ready to drive a desktop pet instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Template {
    pub name: String,
    pub extends: Option<String>,
    pub description: Option<String>,
    pub source_path: PathBuf,
    pub premultiply: bool,
    pub codex_repairs: bool,
    pub media_dir: Option<PathBuf>,
    pub timing: TemplateTiming,
    pub poses: BTreeMap<String, String>,
    pub easter_actions: Vec<String>,
    pub special: Vec<String>,
    pub click: [String; 3],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateInfo {
    pub name: String,
    pub extends: Option<String>,
    pub description: Option<String>,
    pub path: PathBuf,
    pub media_dir: Option<PathBuf>,
}

impl Template {
    #[allow(dead_code)]
    pub fn pose_anim(&self, pose: &str) -> Option<&str> {
        self.poses.get(pose).map(String::as_str)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() || self.name.contains('/') || self.name.contains("..") {
            return Err(format!("invalid template name: {:?}", self.name));
        }
        if self.timing.clip_ms == 0 || self.timing.walk_move_ms == 0 {
            return Err(format!(
                "template {}: clip_ms and walk_move_ms must be > 0",
                self.name
            ));
        }
        if self.timing.low_battery_pct > 100 {
            return Err(format!(
                "template {}: low_battery_pct must be 0..=100",
                self.name
            ));
        }
        for &pose in REQUIRED_POSES {
            if !self.poses.get(pose).is_some_and(|s| !s.is_empty()) {
                return Err(format!(
                    "template {}: missing required pose mapping {:?}",
                    self.name, pose
                ));
            }
        }
        Ok(())
    }
}

fn xdg(key: &str, fallback: &str) -> PathBuf {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback)
        })
}

/// Default template search order:
/// 1. `$XDG_CONFIG_HOME/desktop-pet/templates`
/// 2. `<root>/templates`
pub fn default_search_dirs(root: &Path) -> Vec<PathBuf> {
    vec![
        xdg("XDG_CONFIG_HOME", ".config").join("desktop-pet/templates"),
        root.join("templates"),
    ]
}

pub fn find_template_file(name_or_path: &str, search_dirs: &[PathBuf]) -> Result<PathBuf, String> {
    let direct = Path::new(name_or_path);
    if (name_or_path.contains('/') || name_or_path.ends_with(".json")) && direct.is_file() {
        return Ok(direct.to_path_buf());
    }
    let with_ext = if name_or_path.ends_with(".json") {
        name_or_path.to_owned()
    } else {
        format!("{name_or_path}.json")
    };
    for dir in search_dirs {
        let candidate = dir.join(&with_ext);
        if candidate.is_file() {
            return Ok(candidate);
        }
        let nested = dir.join(name_or_path).join("template.json");
        if nested.is_file() {
            return Ok(nested);
        }
    }
    Err(format!(
        "template {:?} not found (searched {})",
        name_or_path,
        search_dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

fn read_manifest(path: &Path) -> Result<TemplateManifest, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid JSON in {}: {e}", path.display()))
}

#[derive(Clone)]
enum TemplateSource {
    File(PathBuf),
    Builtin { name: String, json: String },
}

impl TemplateSource {
    fn key(&self) -> String {
        match self {
            Self::File(p) => {
                let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
                format!("file:{}", c.display())
            }
            Self::Builtin { name, .. } => format!("builtin:{name}"),
        }
    }

    fn display_path(&self) -> PathBuf {
        match self {
            Self::File(p) => p.clone(),
            Self::Builtin { name, .. } => PathBuf::from(format!("<embedded>/{name}.json")),
        }
    }

    fn parent_dir(&self) -> Option<&Path> {
        match self {
            Self::File(p) => Some(p.parent().unwrap_or_else(|| Path::new("."))),
            Self::Builtin { .. } => None,
        }
    }

    fn default_name(&self) -> String {
        match self {
            Self::File(p) => p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unnamed")
                .to_owned(),
            Self::Builtin { name, .. } => name.clone(),
        }
    }

    fn read_manifest(&self) -> Result<TemplateManifest, String> {
        match self {
            Self::File(p) => read_manifest(p),
            Self::Builtin { name, json } => serde_json::from_str(json)
                .map_err(|e| format!("invalid JSON in embedded template {name}: {e}")),
        }
    }
}

fn find_builtin(name_or_path: &str, builtins: &[(&str, &str)]) -> Option<TemplateSource> {
    let clean = name_or_path.strip_suffix(".json").unwrap_or(name_or_path);
    builtins
        .iter()
        .find(|(name, _)| *name == clean)
        .map(|(name, json)| TemplateSource::Builtin {
            name: (*name).to_owned(),
            json: (*json).to_owned(),
        })
}

fn find_template_source(
    name_or_path: &str,
    search_dirs: &[PathBuf],
    builtins: &[(&str, &str)],
) -> Result<TemplateSource, String> {
    if let Ok(path) = find_template_file(name_or_path, search_dirs) {
        return Ok(TemplateSource::File(path));
    }
    if let Some(builtin) = find_builtin(name_or_path, builtins) {
        return Ok(builtin);
    }
    Err(format!(
        "template {:?} not found (searched {}{})",
        name_or_path,
        search_dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
        if builtins.is_empty() {
            ""
        } else {
            " and embedded templates"
        }
    ))
}

fn resolve_chain_source(
    source: &TemplateSource,
    search_dirs: &[PathBuf],
    builtins: &[(&str, &str)],
    visiting: &mut HashSet<String>,
) -> Result<Template, String> {
    let key = source.key();
    if !visiting.insert(key.clone()) {
        return Err(format!(
            "circular template inheritance detected at {}",
            source.display_path().display()
        ));
    }

    let manifest = source.read_manifest()?;
    let parent_dir = source.parent_dir();

    let mut resolved = if let Some(parent_ref) = &manifest.extends {
        let parent_source = if let Some(dir) = parent_dir {
            let rel = dir.join(parent_ref);
            let rel_json = dir.join(format!("{parent_ref}.json"));
            if rel.is_file() {
                TemplateSource::File(rel)
            } else if rel_json.is_file() {
                TemplateSource::File(rel_json)
            } else {
                find_template_source(parent_ref, search_dirs, builtins)?
            }
        } else {
            find_template_source(parent_ref, search_dirs, builtins)?
        };
        let mut base = resolve_chain_source(&parent_source, search_dirs, builtins, visiting)?;
        base.extends = Some(parent_ref.clone());
        base.source_path = source.display_path();
        base.media_dir = None;
        base
    } else {
        Template {
            name: String::new(),
            extends: None,
            description: None,
            source_path: source.display_path(),
            premultiply: true,
            codex_repairs: false,
            media_dir: None,
            timing: TemplateTiming::default(),
            poses: BTreeMap::new(),
            easter_actions: Vec::new(),
            special: Vec::new(),
            click: [String::new(), "kitty".to_owned(), String::new()],
        }
    };

    visiting.remove(&key);

    resolved.name = manifest.name.unwrap_or_else(|| source.default_name());
    if manifest.description.is_some() {
        resolved.description = manifest.description;
    }
    if let Some(v) = manifest.premultiply {
        resolved.premultiply = v;
    }
    if let Some(v) = manifest.codex_repairs {
        resolved.codex_repairs = v;
    }
    if let Some(media) = manifest.media_dir {
        let media_path = Path::new(&media);
        resolved.media_dir = if media_path.is_absolute() {
            Some(media_path.to_path_buf())
        } else if let Some(dir) = parent_dir {
            Some(dir.join(media_path))
        } else {
            None
        };
    }
    if let Some(timing) = manifest.timing {
        timing.apply_to(&mut resolved.timing);
    }
    if let Some(poses) = manifest.poses {
        for (k, v) in poses {
            resolved.poses.insert(k, v);
        }
    }
    if let Some(actions) = manifest.easter_actions {
        resolved.easter_actions = actions;
    }
    if let Some(special) = manifest.special {
        resolved.special = special;
    }
    if let Some(click) = manifest.click {
        if let Some(v) = click.left {
            resolved.click[0] = v;
        }
        if let Some(v) = click.middle {
            resolved.click[1] = v;
        }
        if let Some(v) = click.right {
            resolved.click[2] = v;
        }
    }

    Ok(resolved)
}

#[allow(dead_code)]
pub fn load_template(name_or_path: &str, search_dirs: &[PathBuf]) -> Result<Template, String> {
    load_template_with_builtins(name_or_path, search_dirs, &[])
}

#[allow(dead_code)]
pub fn load_template_with_builtins(
    name_or_path: &str,
    search_dirs: &[PathBuf],
    builtins: &[(&str, &str)],
) -> Result<Template, String> {
    let source = find_template_source(name_or_path, search_dirs, builtins)?;
    let mut visiting = HashSet::new();
    let tpl = resolve_chain_source(&source, search_dirs, builtins, &mut visiting)?;
    tpl.validate()?;
    Ok(tpl)
}

#[allow(dead_code)]
pub fn discover_templates(search_dirs: &[PathBuf]) -> Vec<TemplateInfo> {
    discover_templates_with_builtins(search_dirs, &[])
}

#[allow(dead_code)]
pub fn discover_templates_with_builtins(
    search_dirs: &[PathBuf],
    builtins: &[(&str, &str)],
) -> Vec<TemplateInfo> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for dir in search_dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json") && p.is_file())
            .collect();
        paths.sort();
        for path in paths {
            let Ok(manifest) = read_manifest(&path) else {
                continue;
            };
            let name = manifest.name.unwrap_or_else(|| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unnamed")
                    .to_owned()
            });
            if !seen.insert(name.clone()) {
                continue;
            }
            let media_dir = manifest.media_dir.map(|m| {
                let mp = Path::new(&m);
                if mp.is_absolute() {
                    mp.to_path_buf()
                } else {
                    path.parent().unwrap_or_else(|| Path::new(".")).join(mp)
                }
            });
            found.push(TemplateInfo {
                name,
                extends: manifest.extends,
                description: manifest.description,
                path,
                media_dir,
            });
        }
    }
    for &(builtin_name, json) in builtins {
        let Ok(manifest) = serde_json::from_str::<TemplateManifest>(json) else {
            continue;
        };
        let name = manifest.name.unwrap_or_else(|| builtin_name.to_owned());
        if !seen.insert(name.clone()) {
            continue;
        }
        found.push(TemplateInfo {
            name: name.clone(),
            extends: manifest.extends,
            description: manifest.description,
            path: PathBuf::from(format!("<embedded>/{builtin_name}.json")),
            media_dir: None,
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_json(path: &Path, val: serde_json::Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec_pretty(&val).unwrap()).unwrap();
    }

    fn base_poses() -> serde_json::Value {
        serde_json::json!({
            "idle": "待机呼吸休闲",
            "happy": "点击回应-开心跃动",
            "dance": "可爱宅舞",
            "typing": "写代码",
            "music": "悠闲哼歌",
            "walk-left": "原地左转奔跑",
            "walk-right": "原地左转奔跑",
            "copy": "轻快记录",
            "charging": "工作状态-雀跃庆祝",
            "low-battery": "工作状态-垂头叹气冒汗",
            "late-night": "哈欠连天",
            "drowsy": "哈欠连天",
            "asleep": "原地小憩沉眠",
            "dragged": "被鼠标拖拽悬空反馈"
        })
    }

    #[test]
    fn inherits_and_overrides_poses_and_timing() {
        let dir = tempfile::tempdir().unwrap();
        write_json(
            &dir.path().join("standard.json"),
            serde_json::json!({
                "name": "standard",
                "premultiply": true,
                "timing": { "happy_ms": 6000, "happy_skip_ms": 4000 },
                "poses": base_poses()
            }),
        );
        write_json(
            &dir.path().join("my-pet.json"),
            serde_json::json!({
                "name": "my-pet",
                "extends": "standard",
                "media_dir": "custom-media",
                "timing": { "happy_ms": 7500 },
                "poses": { "low-battery": "工作状态-思考冒泡" },
                "click": { "right": "kitty my-cli" }
            }),
        );

        let tpl = load_template("my-pet", &[dir.path().to_path_buf()]).unwrap();
        assert_eq!(tpl.name, "my-pet");
        assert_eq!(tpl.extends.as_deref(), Some("standard"));
        assert_eq!(tpl.timing.happy_ms, 7500);
        assert_eq!(tpl.timing.happy_skip_ms, 4000);
        assert_eq!(tpl.pose_anim("idle"), Some("待机呼吸休闲"));
        assert_eq!(tpl.pose_anim("low-battery"), Some("工作状态-思考冒泡"));
        assert_eq!(tpl.click, ["", "kitty", "kitty my-cli"]);
        assert_eq!(tpl.media_dir, Some(dir.path().join("custom-media")));
    }

    #[test]
    fn detects_circular_inheritance() {
        let dir = tempfile::tempdir().unwrap();
        write_json(
            &dir.path().join("a.json"),
            serde_json::json!({ "name": "a", "extends": "b" }),
        );
        write_json(
            &dir.path().join("b.json"),
            serde_json::json!({ "name": "b", "extends": "a" }),
        );
        let err = load_template("a", &[dir.path().to_path_buf()]).unwrap_err();
        assert!(err.contains("circular template inheritance"));
    }

    #[test]
    fn rejects_missing_required_pose() {
        let dir = tempfile::tempdir().unwrap();
        write_json(
            &dir.path().join("incomplete.json"),
            serde_json::json!({
                "name": "incomplete",
                "poses": { "idle": "待机" }
            }),
        );
        let err = load_template("incomplete", &[dir.path().to_path_buf()]).unwrap_err();
        assert!(err.contains("missing required pose"));
    }

    #[test]
    fn discovers_templates_with_user_override_precedence() {
        let user_dir = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        write_json(
            &repo_dir.path().join("standard.json"),
            serde_json::json!({ "name": "standard", "description": "repo", "poses": base_poses() }),
        );
        write_json(
            &user_dir.path().join("standard.json"),
            serde_json::json!({ "name": "standard", "description": "user", "poses": base_poses() }),
        );
        write_json(
            &repo_dir.path().join("extra.json"),
            serde_json::json!({ "name": "extra", "extends": "standard" }),
        );

        let list = discover_templates(&[
            user_dir.path().to_path_buf(),
            repo_dir.path().to_path_buf(),
        ]);
        assert_eq!(list.len(), 2);
        let std_info = list.iter().find(|t| t.name == "standard").unwrap();
        assert_eq!(std_info.description.as_deref(), Some("user"));
    }
}

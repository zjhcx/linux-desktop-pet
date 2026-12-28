//! Runtime-initialized character pose mapping backed by a Template,
//! with optional auto-discovered animation list for rich random easter actions.
use crate::template::Template;
use std::collections::HashSet;
use std::sync::OnceLock;

pub const DEFAULT_PREMULTIPLY: bool = true;

static ACTIVE_TEMPLATE: OnceLock<Template> = OnceLock::new();
static DISCOVERED_EASTER: OnceLock<Vec<String>> = OnceLock::new();

pub fn init(template: Template) -> Result<(), String> {
    ACTIVE_TEMPLATE
        .set(template)
        .map_err(|_| "template already initialized".to_owned())
}

pub fn active() -> &'static Template {
    ACTIVE_TEMPLATE.get_or_init(|| {
        crate::template::load_template_with_builtins(
            "standard",
            &[],
            crate::builtin_templates::BUILTIN_TEMPLATES,
        )
        .expect("embedded standard template must be valid")
    })
}

pub fn set_discovered_anims(all_anims: Vec<String>) {
    let tpl = active();
    let core: HashSet<&str> = tpl.poses.values().map(String::as_str).collect();
    let mut extras: Vec<String> = all_anims
        .into_iter()
        .filter(|name| !core.contains(name.as_str()))
        .collect();
    extras.sort();
    extras.dedup();
    let _ = DISCOVERED_EASTER.set(extras);
}

pub fn discovered_easter_actions() -> &'static [String] {
    DISCOVERED_EASTER.get().map(Vec::as_slice).unwrap_or(&[])
}

pub fn pose_anim(pose: &str) -> Option<&'static str> {
    active().pose_anim(pose)
}

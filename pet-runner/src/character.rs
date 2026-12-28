//! Runtime-initialized character pose mapping backed by a dynamically loaded Template.
use crate::template::Template;
use std::sync::OnceLock;

pub const DEFAULT_PREMULTIPLY: bool = true;

static ACTIVE_TEMPLATE: OnceLock<Template> = OnceLock::new();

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
            &[("standard", include_str!("../../templates/standard.json"))],
        )
        .expect("standard template must be valid")
    })
}

pub fn pose_anim(pose: &str) -> Option<&'static str> {
    active().pose_anim(pose)
}

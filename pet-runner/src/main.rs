//! pet-runner — universal dynamic Wayland desktop pet runner driven by JSON templates.
//! Load any pet derived from a shared template without recompiling:
//!   pet-runner --template my-pet [--media-dir DIR] [--root DIR]
#![allow(unexpected_cfgs)]
mod character;
#[path = "../../engine/gfx.rs"]
mod gfx;
#[path = "../../engine/host/mod.rs"]
pub mod host;
pub mod pet;
#[path = "../../engine/runtime.rs"]
mod runtime;
#[path = "../../engine/sensors/mod.rs"]
mod sensors;
#[path = "../../engine/settings.rs"]
mod settings;
#[path = "../../engine/template.rs"]
mod template;

use std::path::PathBuf;

fn default_root() -> PathBuf {
    if let Some(root) = std::env::var_os("PET_ROOT").filter(|v| !v.is_empty()) {
        return PathBuf::from(root);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(root) = exe.ancestors().nth(3)
        && root.join("Cargo.toml").is_file()
        && root.join("engine").is_dir()
    {
        return root.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn main() {
    let mut template_arg: Option<String> = None;
    let mut root_dir = default_root();
    let mut media_override: Option<String> = None;
    let mut pass_args: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--template" => {
                template_arg = args.next();
            }
            "--root" => {
                if let Some(v) = args.next() {
                    root_dir = PathBuf::from(v);
                }
            }
            "--list-templates" => {
                let dirs = template::default_search_dirs(&root_dir);
                for info in template::discover_templates(&dirs) {
                    let ext = info
                        .extends
                        .as_deref()
                        .map(|e| format!(" (extends {e})"))
                        .unwrap_or_default();
                    println!("{}{ext} -> {}", info.name, info.path.display());
                }
                return;
            }
            "--media-dir" => {
                if let Some(v) = args.next() {
                    media_override = Some(v);
                }
            }
            "-h" | "--help" => {
                println!(
                    "pet-runner --template <NAME|PATH> [--media-dir DIR] [--root DIR]\n\
                     pet-runner --list-templates [--root DIR]"
                );
                return;
            }
            other => pass_args.push(other.to_owned()),
        }
    }

    let Some(tpl_ref) = template_arg else {
        eprintln!("pet-runner: missing --template <NAME|PATH> (see --help)");
        std::process::exit(2);
    };

    let search_dirs = template::default_search_dirs(&root_dir);
    let tpl = match template::load_template(&tpl_ref, &search_dirs) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("pet-runner: {e}");
            std::process::exit(1);
        }
    };

    let resolved_media = media_override
        .or_else(|| tpl.media_dir.as_ref().map(|p| p.display().to_string()));
    settings::set_active_pet(
        tpl.name.clone(),
        tpl.premultiply,
        tpl.codex_repairs,
        tpl.timing.happy_skip_ms,
        tpl.click.clone(),
    );
    if let Err(e) = character::init(tpl) {
        eprintln!("pet-runner: {e}");
        std::process::exit(1);
    }

    let mut runtime_args = pass_args;
    if let Some(dir) = resolved_media {
        eprintln!(
            "pet-runner: loaded template '{}' (media: {dir})",
            character::active().name
        );
        runtime_args.push("--media-dir".to_owned());
        runtime_args.push(dir);
    } else {
        eprintln!(
            "pet-runner: loaded template '{}'",
            character::active().name
        );
    }
    runtime::main_with_args(runtime_args);
}

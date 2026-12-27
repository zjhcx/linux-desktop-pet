//! pet-manager — dynamic desktop pet scheduler based on Linux /proc monitoring.
mod config;
mod proc_scan;
mod runtime;
mod scheduler;
#[path = "../../engine/template.rs"]
mod template;

use std::path::PathBuf;

fn default_root() -> PathBuf {
    if let Some(root) = std::env::var_os("PET_ROOT").filter(|v| !v.is_empty()) {
        return PathBuf::from(root);
    }
    if let Ok(exe) = std::env::current_exe() {
        // target/release/pet-manager -> repo root is 2 levels up from target/release
        if let Some(root) = exe.ancestors().nth(3)
            && root.join("Cargo.toml").is_file()
            && root.join("engine").is_dir()
        {
            return root.to_path_buf();
        }
    }
    let fallback = PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
        .join(".local/opt/linux-desktop-pet");
    if fallback.is_dir() {
        fallback
    } else {
        std::env::current_dir().unwrap_or(fallback)
    }
}

fn print_help() {
    println!(
        "pet-manager — dynamic Linux desktop pet scheduler\n\
         \n\
         Usage:\n\
           pet-manager [OPTIONS]\n\
         \n\
         Options:\n\
           --config PATH                 Config JSON path (default: $XDG_CONFIG_HOME/desktop-pet/desktop-pet.json)\n\
           --root PATH                   Repository root containing <pet>/media and templates/\n\
           --target-dir PATH             Directory containing pet binaries (default: <root>/target/release)\n\
           --once                        Scan /proc once, print schedule plan, and exit\n\
           --dry-run                     Log scheduling actions without starting/stopping pets\n\
           --status                      Show current status of running pet-manager\n\
           --list-templates              List discovered dynamic pet templates\n\
           --inspect-template NAME|PATH  Resolve and validate a template (with `extends` inheritance)\n\
           --json                        Output JSON for --once, --status, or template commands\n\
           -h, --help                    Show this help message"
    );
}

fn entry() -> Result<(), String> {
    let mut config_path = config::default_config_path();
    let mut root_dir = default_root();
    let mut target_dir: Option<PathBuf> = None;
    let mut once = false;
    let mut dry_run = false;
    let mut status = false;
    let mut list_templates = false;
    let mut inspect_template: Option<String> = None;
    let mut json = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                config_path = PathBuf::from(args.next().ok_or("--config needs a path")?);
            }
            "--root" => {
                root_dir = PathBuf::from(args.next().ok_or("--root needs a path")?);
            }
            "--target-dir" => {
                target_dir = Some(PathBuf::from(
                    args.next().ok_or("--target-dir needs a path")?,
                ));
            }
            "--once" => once = true,
            "--dry-run" => dry_run = true,
            "--status" => status = true,
            "--list-templates" => list_templates = true,
            "--inspect-template" => {
                inspect_template = Some(
                    args.next()
                        .ok_or("--inspect-template needs a template name or path")?,
                );
            }
            "--json" => json = true,
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            _ => return Err(format!("unknown argument: {arg}; see --help")),
        }
    }

    if list_templates {
        let dirs = template::default_search_dirs(&root_dir);
        let items = template::discover_templates(&dirs);
        if json {
            let out = serde_json::to_string_pretty(&items)
                .map_err(|e| format!("serialize templates: {e}"))?;
            println!("{out}");
        } else if items.is_empty() {
            println!("no templates found");
        } else {
            for item in items {
                let ext = item
                    .extends
                    .as_deref()
                    .map(|e| format!(" (extends {e})"))
                    .unwrap_or_default();
                let desc = item
                    .description
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                println!("{:<14}{ext}{desc}", item.name);
            }
        }
        return Ok(());
    }

    if let Some(tpl_ref) = inspect_template {
        let dirs = template::default_search_dirs(&root_dir);
        let tpl = template::load_template(&tpl_ref, &dirs)?;
        if json {
            let out = serde_json::to_string_pretty(&tpl)
                .map_err(|e| format!("serialize template: {e}"))?;
            println!("{out}");
        } else {
            println!(
                "template={} extends={} premultiply={} poses={} path={}",
                tpl.name,
                tpl.extends.as_deref().unwrap_or("-"),
                tpl.premultiply,
                tpl.poses.len(),
                tpl.source_path.display()
            );
            println!(
                "timing: clip={}ms happy={}ms (skip {}ms) walk_start={}ms walk_move={}ms speed={}px/s",
                tpl.timing.clip_ms,
                tpl.timing.happy_ms,
                tpl.timing.happy_skip_ms,
                tpl.timing.walk_start_ms,
                tpl.timing.walk_move_ms,
                tpl.timing.walk_px_per_sec
            );
            if let Some(m) = &tpl.media_dir {
                println!("media_dir: {}", m.display());
            }
        }
        return Ok(());
    }

    if status {
        return runtime::print_status(json);
    }

    let target_dir = target_dir.unwrap_or_else(|| {
        std::env::var_os("CARGO_TARGET_DIR")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("release"))
            .unwrap_or_else(|| root_dir.join("target/release"))
    });

    runtime::run(runtime::RunOptions {
        config_path,
        root_dir,
        target_dir,
        once,
        dry_run,
        json,
    })
}

fn main() {
    if let Err(e) = entry() {
        eprintln!("pet-manager: {e}");
        std::process::exit(1);
    }
}

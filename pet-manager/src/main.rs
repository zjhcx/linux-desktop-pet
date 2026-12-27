//! pet-manager — dynamic desktop pet scheduler based on Linux /proc monitoring.
mod config;
mod proc_scan;
mod runtime;
mod scheduler;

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
           --config PATH      Config JSON path (default: $XDG_CONFIG_HOME/desktop-pet/desktop-pet.json)\n\
           --root PATH        Repository root containing <pet>/media\n\
           --target-dir PATH  Directory containing pet binaries (default: <root>/target/release)\n\
           --once             Scan /proc once, print schedule plan, and exit\n\
           --dry-run          Log scheduling actions without starting/stopping pets\n\
           --status           Show current status of running pet-manager\n\
           --json             Output JSON for --once or --status\n\
           -h, --help         Show this help message"
    );
}

fn entry() -> Result<(), String> {
    let mut config_path = config::default_config_path();
    let mut root_dir = default_root();
    let mut target_dir: Option<PathBuf> = None;
    let mut once = false;
    let mut dry_run = false;
    let mut status = false;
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
            "--json" => json = true,
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            _ => return Err(format!("unknown argument: {arg}; see --help")),
        }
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

//! desktop-pet — All-in-One Linux desktop pet binary.
//!
//! Combines:
//! - All 10 built-in desktop pets (8 AI companions + webshot-niko + webst-longer)
//! - Universal JSON template runner (`pet-runner` compatible)
//! - Dynamic Linux `/proc` process scheduler (`pet-manager` compatible)
//! - Built-in CLI daemon toggle, scaling, asset preparation, and self-contained bundle packer
//! - `argv[0]` multicall dispatch when invoked via symlinks (`claude-girl`, `pet-manager`, `pet-runner`, ...)
#![allow(unexpected_cfgs)]

mod bundle;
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

mod builtin_templates {
    include!(concat!(env!("OUT_DIR"), "/builtin_templates.rs"));
}

use bundle::{AssetBundle, BundleInfo, pack_bundle};
use pet_manager::{config as mgr_config, proc_scan, runtime as mgr_runtime};
use serde::Serialize;
use std::ffi::CString;
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct BuiltinPet {
    name: &'static str,
    aliases: &'static [&'static str],
    slot_right: i32,
}

const BUILTIN_PETS: &[BuiltinPet] = &[
    BuiltinPet { name: "claude-girl", aliases: &["claude"], slot_right: 4 },
    BuiltinPet { name: "dsh-girl", aliases: &["dsh"], slot_right: 304 },
    BuiltinPet { name: "codex-girl", aliases: &["codex"], slot_right: 604 },
    BuiltinPet { name: "grok-girl", aliases: &["grok"], slot_right: 904 },
    BuiltinPet { name: "qwen-girl", aliases: &["qwen"], slot_right: 1204 },
    BuiltinPet { name: "gemini-girl", aliases: &["gemini"], slot_right: 1504 },
    BuiltinPet { name: "glm-girl", aliases: &["glm"], slot_right: 1804 },
    BuiltinPet { name: "kimi-girl", aliases: &["kimi"], slot_right: 2104 },
    BuiltinPet { name: "webshot-niko", aliases: &["niko", "webshot"], slot_right: 2404 },
    BuiltinPet { name: "webst-longer", aliases: &["longer", "webst"], slot_right: 2704 },
];

fn all_builtin_pet_names() -> Vec<String> {
    BUILTIN_PETS.iter().map(|p| p.name.to_owned()).collect()
}

fn resolve_pet_alias(token: &str) -> Option<&'static BuiltinPet> {
    BUILTIN_PETS
        .iter()
        .find(|p| p.name == token || p.aliases.contains(&token))
}

fn set_process_name(name: &str) {
    // Linux TASK_COMM_LEN is 16 bytes including NUL terminator.
    let mut truncated = String::new();
    for ch in name.chars() {
        if truncated.len() + ch.len_utf8() > 15 {
            break;
        }
        truncated.push(ch);
    }
    if let Ok(cstr) = CString::new(truncated) {
        unsafe {
            libc::prctl(libc::PR_SET_NAME, cstr.as_ptr(), 0, 0, 0);
        }
    }
}

fn default_root() -> PathBuf {
    if let Some(root) = std::env::var_os("PET_ROOT").filter(|v| !v.is_empty()) {
        return PathBuf::from(root);
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(4) {
            if ancestor.join("Cargo.toml").is_file() && ancestor.join("engine").is_dir() {
                return ancestor.to_path_buf();
            }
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

fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn find_pids_by_comm(comm: &str) -> Vec<u32> {
    let self_pid = std::process::id();
    let found = proc_scan::find_running_pets(Path::new("/proc"), &[comm]);
    found
        .get(comm)
        .map(|pids| pids.iter().copied().filter(|&p| p != self_pid).collect())
        .unwrap_or_default()
}

fn stop_by_comm(comm: &str) -> Result<bool, String> {
    let pids = find_pids_by_comm(comm);
    if pids.is_empty() {
        return Ok(false);
    }
    for &pid in &pids {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if find_pids_by_comm(comm).is_empty() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for pid in find_pids_by_comm(comm) {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    std::thread::sleep(Duration::from_millis(100));
    if !find_pids_by_comm(comm).is_empty() {
        return Err(format!("{comm} failed to stop"));
    }
    Ok(true)
}

fn read_log_tail(log_path: &Path, lines: usize) -> String {
    std::fs::read_to_string(log_path)
        .map(|s| {
            s.lines()
                .rev()
                .take(lines)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn spawn_detached(
    args: &[String],
    envs: &[(&str, String)],
    log_name: &str,
) -> Result<(std::process::Child, PathBuf), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let state_dir = mgr_config::state_dir();
    std::fs::create_dir_all(&state_dir).map_err(|e| format!("create state dir: {e}"))?;
    let log_path = state_dir.join(format!("{log_name}.log"));
    let log = File::create(&log_path).map_err(|e| format!("open {}: {e}", log_path.display()))?;
    let err = log.try_clone().map_err(|e| format!("clone log fd: {e}"))?;

    let mut cmd = Command::new(&exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err));
    for (k, v) in envs {
        cmd.env(k, v);
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", exe.display()))?;
    Ok((child, log_path))
}

fn verify_daemon_started(
    child: &mut std::process::Child,
    comm: &str,
    log_path: &Path,
) -> Result<(), String> {
    let started = Instant::now();
    let min_alive = Duration::from_millis(300);
    let timeout = Duration::from_millis(1200);
    let mut seen_comm = false;

    while started.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(50));
        match child.try_wait() {
            Ok(Some(status)) => {
                let tail = read_log_tail(log_path, 10);
                return Err(format!(
                    "{comm} 启动失败 ({status})，日志: {}\n{tail}",
                    log_path.display()
                ));
            }
            Ok(None) => {
                if !find_pids_by_comm(comm).is_empty() {
                    seen_comm = true;
                }
                if seen_comm && started.elapsed() >= min_alive {
                    return Ok(());
                }
            }
            Err(e) => {
                return Err(format!("{comm} 状态检查失败: {e}"));
            }
        }
    }
    if matches!(child.try_wait(), Ok(None)) && !find_pids_by_comm(comm).is_empty() {
        return Ok(());
    }
    let tail = read_log_tail(log_path, 10);
    Err(format!(
        "{comm} 启动失败，日志: {}\n{tail}",
        log_path.display()
    ))
}

fn load_template_resolved(name_or_path: &str, root_dir: &Path) -> Result<template::Template, String> {
    let dirs = template::default_search_dirs(root_dir);
    template::load_template_with_builtins(
        name_or_path,
        &dirs,
        builtin_templates::BUILTIN_TEMPLATES,
    )
}

fn discover_all_templates(root_dir: &Path) -> Vec<template::TemplateInfo> {
    let dirs = template::default_search_dirs(root_dir);
    template::discover_templates_with_builtins(&dirs, builtin_templates::BUILTIN_TEMPLATES)
}

fn resolve_disk_media_dir(tpl: &template::Template, root_dir: &Path) -> Option<PathBuf> {
    if let Some(m) = &tpl.media_dir
        && (m.join("anim").is_dir() || m.join("optimized").is_dir())
    {
        return Some(m.clone());
    }
    let root_media = root_dir.join(&tpl.name).join("media");
    if root_media.join("anim").is_dir() || root_media.join("optimized").is_dir() {
        return Some(root_media);
    }
    None
}

fn run_pet_foreground(
    tpl_ref: &str,
    root_dir: &Path,
    media_override: Option<PathBuf>,
    pass_args: Vec<String>,
) -> Result<(), String> {
    let tpl = load_template_resolved(tpl_ref, root_dir)?;
    let pet_name = tpl.name.clone();
    set_process_name(&pet_name);
    settings::set_active_pet(
        tpl.name.clone(),
        tpl.premultiply,
        tpl.codex_repairs,
        tpl.timing.happy_skip_ms,
        tpl.click.clone(),
    );
    let disk_media = media_override
        .clone()
        .or_else(|| resolve_disk_media_dir(&tpl, root_dir));
    character::init(tpl)?;

    let is_utility_mode = pass_args
        .iter()
        .any(|a| matches!(a.as_str(), "--scale" | "--prepare-assets" | "-h" | "--help"));

    if is_utility_mode {
        let mut rt_args = pass_args;
        if let Some(dir) = disk_media {
            rt_args.push("--media-dir".to_owned());
            rt_args.push(dir.display().to_string());
        }
        runtime::main_with_args_and_loader(rt_args, None);
        return Ok(());
    }

    // Normal interactive pet launch:
    // Priority: explicit --media-dir > embedded asset bundle > resolved disk media dir > engine fallback.
    if let Some(explicit_dir) = media_override {
        let loader: runtime::SheetLoader = Box::new(move |budget_mib| {
            eprintln!("{pet_name}: loading media from {}", explicit_dir.display());
            let sheet = gfx::Sheet::load(&explicit_dir, budget_mib)?;
            character::set_discovered_anims(sheet.anim_names());
            Ok(sheet)
        });
        runtime::main_with_args_and_loader(pass_args, Some(loader));
        return Ok(());
    }

    if let Some(bundle) = AssetBundle::open_current_exe()?
        && bundle.has_pet(&pet_name)
    {
        let pet_for_loader = pet_name.clone();
        let loader: runtime::SheetLoader = Box::new(move |budget_mib| {
            eprintln!(
                "{pet_for_loader}: loading embedded bundle assets from {}",
                bundle.path.display()
            );
            let sheet = bundle
                .load_sheet(&pet_for_loader, budget_mib)?
                .ok_or_else(|| format!("{pet_for_loader}: missing from embedded bundle"))?;
            character::set_discovered_anims(sheet.anim_names());
            Ok(sheet)
        });
        runtime::main_with_args_and_loader(pass_args, Some(loader));
        return Ok(());
    }

    if let Some(dir) = disk_media {
        let pet_for_loader = pet_name.clone();
        let loader: runtime::SheetLoader = Box::new(move |budget_mib| {
            eprintln!("{pet_for_loader}: loading media from {}", dir.display());
            let sheet = gfx::Sheet::load(&dir, budget_mib)?;
            character::set_discovered_anims(sheet.anim_names());
            Ok(sheet)
        });
        runtime::main_with_args_and_loader(pass_args, Some(loader));
        return Ok(());
    }

    runtime::main_with_args_and_loader(pass_args, None);
    Ok(())
}

fn toggle_pet_daemon(pet: &BuiltinPet, root_dir: &Path) -> Result<(), String> {
    if stop_by_comm(pet.name)? {
        println!("{} 已关闭", pet.name);
        return Ok(());
    }

    let others_online = BUILTIN_PETS
        .iter()
        .filter(|other| other.name != pet.name)
        .any(|other| !find_pids_by_comm(other.name).is_empty());
    let slot_right = if others_online { pet.slot_right } else { 4 };
    let margin_right = std::env::var("PET_MARGIN_RIGHT").unwrap_or_else(|_| slot_right.to_string());
    let margin_bottom = std::env::var("PET_MARGIN_BOTTOM").unwrap_or_else(|_| "20".to_owned());

    let args = vec![
        "run".to_owned(),
        pet.name.to_owned(),
        "--root".to_owned(),
        root_dir.display().to_string(),
    ];
    let envs = vec![
        ("PET_MARGIN_RIGHT", margin_right),
        ("PET_MARGIN_BOTTOM", margin_bottom),
    ];
    let (mut child, log_path) = spawn_detached(&args, &envs, pet.name)?;
    verify_daemon_started(&mut child, pet.name, &log_path)?;
    println!("{} 已启动", pet.name);
    Ok(())
}

fn parse_pet_selection(spec: &str) -> Result<Vec<String>, String> {
    if spec == "all" {
        return Ok(all_builtin_pet_names());
    }
    let mut pets = Vec::new();
    for raw in spec.split(',') {
        let item = raw.trim();
        if item.is_empty() {
            continue;
        }
        let resolved = resolve_pet_alias(item)
            .map(|p| p.name.to_owned())
            .unwrap_or_else(|| item.to_owned());
        if !pets.contains(&resolved) {
            pets.push(resolved);
        }
    }
    if pets.is_empty() {
        return Err("empty pet list".into());
    }
    Ok(pets)
}

fn prepare_pets(root_dir: &Path, pets: &[String], force: bool, jobs: usize) -> Result<(), String> {
    let workers = jobs.max(1).min(pets.len().max(1));
    let queue = Arc::new(Mutex::new(pets.iter().cloned().collect::<std::collections::VecDeque<_>>()));
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));

    eprintln!(
        "desktop-pet: preparing {} pet(s) with {} worker thread(s) (force={force})",
        pets.len(),
        workers
    );

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let errors = Arc::clone(&errors);
            scope.spawn(move || loop {
                let next_pet = {
                    let mut q = queue.lock().unwrap();
                    q.pop_front()
                };
                let Some(pet) = next_pet else {
                    break;
                };
                let media_dir = root_dir.join(&pet).join("media");
                if !media_dir.join("anim").is_dir() {
                    let msg = format!("{pet}: missing {}", media_dir.join("anim").display());
                    eprintln!("=== {pet}: ERROR ({msg}) ===");
                    errors.lock().unwrap().push(msg);
                    continue;
                }
                eprintln!("=== {pet}: preparing {} ===", media_dir.display());
                let t0 = Instant::now();
                match gfx::prepare_assets(&media_dir, force) {
                    Ok(()) => {
                        eprintln!("=== {pet}: done in {:.1}s ===", t0.elapsed().as_secs_f64());
                    }
                    Err(e) => {
                        let msg = format!("{pet}: {e}");
                        eprintln!("=== {pet}: FAILED: {e} ===");
                        errors.lock().unwrap().push(msg);
                    }
                }
            });
        }
    });

    let errs = errors.lock().unwrap();
    if !errs.is_empty() {
        return Err(format!("prepare failed:\n  {}", errs.join("\n  ")));
    }
    Ok(())
}

fn cmd_prepare(args: &[String]) -> Result<(), String> {
    let mut root_dir = default_root();
    let mut pets_spec = "all".to_owned();
    let mut force = false;
    let mut jobs = std::thread::available_parallelism()
        .map(|n| n.get().min(4))
        .unwrap_or(2);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                i += 1;
                root_dir = PathBuf::from(args.get(i).ok_or("--root needs a path")?);
            }
            "--pets" => {
                i += 1;
                pets_spec = args.get(i).ok_or("--pets needs 'all' or comma list")?.clone();
            }
            "--force" => force = true,
            "--jobs" | "-j" => {
                i += 1;
                jobs = args
                    .get(i)
                    .ok_or("--jobs needs a positive integer")?
                    .parse::<usize>()
                    .map_err(|_| "--jobs must be a positive integer")?;
            }
            "-h" | "--help" => {
                println!(
                    "desktop-pet prepare [--root DIR] [--pets all|p1,p2,...] [--force] [--jobs N]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown prepare argument: {other}")),
        }
        i += 1;
    }

    let pets = parse_pet_selection(&pets_spec)?;
    prepare_pets(&root_dir, &pets, force, jobs)
}

fn cmd_pack(args: &[String]) -> Result<(), String> {
    let mut root_dir = default_root();
    let mut base_exe: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut pets_spec = "all".to_owned();
    let mut use_optimized = false;
    let mut do_prepare = false;
    let mut force = false;
    let mut json = false;
    let mut jobs = std::thread::available_parallelism()
        .map(|n| n.get().min(4))
        .unwrap_or(2);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                i += 1;
                root_dir = PathBuf::from(args.get(i).ok_or("--root needs a path")?);
            }
            "--base" => {
                i += 1;
                base_exe = Some(PathBuf::from(args.get(i).ok_or("--base needs a path")?));
            }
            "--output" | "-o" => {
                i += 1;
                output = Some(PathBuf::from(args.get(i).ok_or("--output needs a path")?));
            }
            "--pets" => {
                i += 1;
                pets_spec = args.get(i).ok_or("--pets needs 'all' or comma list")?.clone();
            }
            "--use-optimized" => use_optimized = true,
            "--prepare" => {
                do_prepare = true;
                use_optimized = true;
            }
            "--force" => force = true,
            "--jobs" | "-j" => {
                i += 1;
                jobs = args
                    .get(i)
                    .ok_or("--jobs needs a positive integer")?
                    .parse::<usize>()
                    .map_err(|_| "--jobs must be a positive integer")?;
            }
            "--json" => json = true,
            "-h" | "--help" => {
                println!(
                    "desktop-pet pack [--root DIR] [--base EXE] [--output PATH] [--pets all|p1,p2,...] [--use-optimized] [--prepare [--force]] [--jobs N] [--json]\n\
                     Default: directly packs <pet>/media/anim/*.webp without decoding or re-encoding."
                );
                return Ok(());
            }
            other => return Err(format!("unknown pack argument: {other}")),
        }
        i += 1;
    }

    let pets = parse_pet_selection(&pets_spec)?;
    if do_prepare {
        prepare_pets(&root_dir, &pets, force, jobs)?;
    }

    let base = match base_exe {
        Some(p) => p,
        None => std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?,
    };
    let out = output.unwrap_or_else(|| {
        base.parent()
            .unwrap_or_else(|| Path::new("."))
            .join("desktop-pet-aio")
    });

    let t0 = Instant::now();
    let summary = pack_bundle(&base, &out, &root_dir, &pets, use_optimized)?;

    if json {
        let text = serde_json::to_string_pretty(&summary)
            .map_err(|e| format!("serialize pack summary: {e}"))?;
        println!("{text}");
    } else {
        println!(
            "Packed All-in-One binary: {} ({}, {:.2}s)",
            summary.output_path.display(),
            human_bytes(summary.total_bytes),
            t0.elapsed().as_secs_f64()
        );
        println!(
            "  base executable: {}  |  assets payload: {}  |  index: {}",
            human_bytes(summary.base_exe_bytes),
            human_bytes(summary.payload_bytes),
            human_bytes(summary.index_bytes)
        );
        for p in &summary.pets {
            println!(
                "  - {:<14} [{:<9}] {:>3} anims  {:>10}{}",
                p.pet,
                p.mode,
                p.anim_count,
                human_bytes(p.payload_bytes),
                if p.has_assets_json { "  [ASSETS.json]" } else { "" }
            );
        }
    }
    Ok(())
}

fn cmd_bundle_info(args: &[String]) -> Result<(), String> {
    let mut json = false;
    let mut target: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--path" => {
                i += 1;
                target = Some(PathBuf::from(args.get(i).ok_or("--path needs a path")?));
            }
            "-h" | "--help" => {
                println!("desktop-pet bundle-info [--path EXE] [--json]");
                return Ok(());
            }
            other => return Err(format!("unknown bundle-info argument: {other}")),
        }
        i += 1;
    }

    let exe = match target {
        Some(p) => p,
        None => std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?,
    };
    let info = match AssetBundle::open(&exe)? {
        Some(bundle) => bundle.summary(),
        None => {
            let len = std::fs::metadata(&exe)
                .map_err(|e| format!("stat {}: {e}", exe.display()))?
                .len();
            BundleInfo {
                executable: exe,
                bundled: false,
                base_exe_bytes: len,
                payload_bytes: 0,
                total_bytes: len,
                pets: Vec::new(),
            }
        }
    };

    if json {
        let out = serde_json::to_string_pretty(&info)
            .map_err(|e| format!("serialize bundle info: {e}"))?;
        println!("{out}");
    } else {
        println!(
            "executable: {} ({})",
            info.executable.display(),
            human_bytes(info.total_bytes)
        );
        println!(
            "embedded templates: {} ({})",
            builtin_templates::BUILTIN_TEMPLATES.len(),
            builtin_templates::BUILTIN_TEMPLATES
                .iter()
                .map(|(n, _)| *n)
                .collect::<Vec<_>>()
                .join(", ")
        );
        if info.bundled {
            println!(
                "asset bundle: YES (base={}, payload={}, pets={})",
                human_bytes(info.base_exe_bytes),
                human_bytes(info.payload_bytes),
                info.pets.len()
            );
            for p in &info.pets {
                println!(
                    "  - {:<14} [{:<9}] {:>3} anims  {:>10}{}",
                    p.pet,
                    p.mode,
                    p.anim_count,
                    human_bytes(p.payload_bytes),
                    if p.has_assets_json { "  [ASSETS.json]" } else { "" }
                );
            }
        } else {
            println!("asset bundle: NO (lightweight binary; run `desktop-pet pack` to bundle assets)");
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct PetListRow {
    pet: String,
    aliases: Vec<String>,
    running: bool,
    bundled: bool,
    disk_media: bool,
}

fn cmd_list(args: &[String]) -> Result<(), String> {
    let mut root_dir = default_root();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                i += 1;
                root_dir = PathBuf::from(args.get(i).ok_or("--root needs a path")?);
            }
            "--json" => json = true,
            "-h" | "--help" => {
                println!("desktop-pet list [--root DIR] [--json]");
                return Ok(());
            }
            other => return Err(format!("unknown list argument: {other}")),
        }
        i += 1;
    }

    let bundle = AssetBundle::open_current_exe()?;
    let rows: Vec<PetListRow> = BUILTIN_PETS
        .iter()
        .map(|p| {
            let running = !find_pids_by_comm(p.name).is_empty();
            let bundled = bundle.as_ref().is_some_and(|b| b.has_pet(p.name));
            let disk_media = root_dir.join(p.name).join("media/anim").is_dir()
                || root_dir.join(p.name).join("media/optimized").is_dir();
            PetListRow {
                pet: p.name.to_owned(),
                aliases: p.aliases.iter().map(|s| (*s).to_owned()).collect(),
                running,
                bundled,
                disk_media,
            }
        })
        .collect();

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?
        );
    } else {
        for r in &rows {
            let state = if r.running { "running" } else { "stopped" };
            let src = match (r.bundled, r.disk_media) {
                (true, true) => "bundled+disk",
                (true, false) => "bundled",
                (false, true) => "disk",
                (false, false) => "missing",
            };
            println!(
                "{:<14} aliases={:<14} state={:<8} assets={}",
                r.pet,
                r.aliases.join(","),
                state,
                src
            );
        }
    }
    Ok(())
}

fn cmd_stop(args: &[String]) -> Result<(), String> {
    if args.is_empty() || args[0] == "all" {
        let mut stopped = Vec::new();
        for pet in BUILTIN_PETS {
            if stop_by_comm(pet.name)? {
                stopped.push(pet.name);
            }
        }
        if stop_by_comm("pet-manager")? {
            stopped.push("pet-manager");
        }
        if stopped.is_empty() {
            println!("没有运行中的桌宠或调度器");
        } else {
            println!("已关闭: {}", stopped.join(", "));
        }
        return Ok(());
    }
    for token in args {
        let name = if token == "auto" || token == "manager" || token == "pet-manager" {
            "pet-manager"
        } else if let Some(pet) = resolve_pet_alias(token) {
            pet.name
        } else {
            token.as_str()
        };
        if stop_by_comm(name)? {
            println!("{name} 已关闭");
        } else {
            println!("{name} 未在运行");
        }
    }
    Ok(())
}

fn cmd_templates(args: &[String]) -> Result<(), String> {
    let mut root_dir = default_root();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                i += 1;
                root_dir = PathBuf::from(args.get(i).ok_or("--root needs a path")?);
            }
            "--json" => json = true,
            "-h" | "--help" => {
                println!("desktop-pet templates [--root DIR] [--json]");
                return Ok(());
            }
            other => return Err(format!("unknown templates argument: {other}")),
        }
        i += 1;
    }
    let items = discover_all_templates(&root_dir);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&items).map_err(|e| e.to_string())?
        );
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
    Ok(())
}

fn cmd_inspect(args: &[String]) -> Result<(), String> {
    let mut root_dir = default_root();
    let mut json = false;
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                i += 1;
                root_dir = PathBuf::from(args.get(i).ok_or("--root needs a path")?);
            }
            "--json" => json = true,
            "-h" | "--help" => {
                println!("desktop-pet inspect <TEMPLATE|PATH> [--root DIR] [--json]");
                return Ok(());
            }
            other if target.is_none() => target = Some(other.to_owned()),
            other => return Err(format!("unknown inspect argument: {other}")),
        }
        i += 1;
    }
    let tpl_ref = target.ok_or("inspect requires a template name or path")?;
    let resolved_name = resolve_pet_alias(&tpl_ref)
        .map(|p| p.name)
        .unwrap_or(tpl_ref.as_str());
    let tpl = load_template_resolved(resolved_name, &root_dir)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&tpl).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "template={} extends={} premultiply={} codex_repairs={} poses={} path={}",
            tpl.name,
            tpl.extends.as_deref().unwrap_or("-"),
            tpl.premultiply,
            tpl.codex_repairs,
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
    Ok(())
}

fn cmd_run(args: &[String]) -> Result<(), String> {
    let mut root_dir = default_root();
    let mut media_override: Option<PathBuf> = None;
    let mut template_ref: Option<String> = None;
    let mut pass_args = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--template" => {
                i += 1;
                template_ref = Some(args.get(i).ok_or("--template needs a name or path")?.clone());
            }
            "--root" => {
                i += 1;
                root_dir = PathBuf::from(args.get(i).ok_or("--root needs a path")?);
            }
            "--media-dir" => {
                i += 1;
                media_override = Some(PathBuf::from(
                    args.get(i).ok_or("--media-dir needs a path")?,
                ));
            }
            "--list-templates" => {
                return cmd_templates(&["--root".into(), root_dir.display().to_string()]);
            }
            "-h" | "--help" => {
                println!(
                    "desktop-pet run <TEMPLATE|PATH> [MEDIA_DIR] [--media-dir DIR] [--root DIR] [--scale 50..150]"
                );
                return Ok(());
            }
            other => {
                if !other.starts_with('-') && template_ref.is_none() {
                    template_ref = Some(other.to_owned());
                } else if !other.starts_with('-') && media_override.is_none() {
                    media_override = Some(PathBuf::from(other));
                } else {
                    pass_args.push(other.to_owned());
                }
            }
        }
        i += 1;
    }
    let raw_tpl = template_ref.ok_or("run requires a template name or path")?;
    let resolved_ref = resolve_pet_alias(&raw_tpl)
        .map(|p| p.name.to_owned())
        .unwrap_or(raw_tpl);
    run_pet_foreground(&resolved_ref, &root_dir, media_override, pass_args)
}

fn cmd_manager_foreground(args: &[String]) -> Result<(), String> {
    let mut config_path = mgr_config::default_config_path();
    let mut root_dir = default_root();
    let mut target_dir: Option<PathBuf> = None;
    let mut once = false;
    let mut dry_run = false;
    let mut status = false;
    let mut list_templates = false;
    let mut inspect_template: Option<String> = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config_path = PathBuf::from(args.get(i).ok_or("--config needs a path")?);
            }
            "--root" => {
                i += 1;
                root_dir = PathBuf::from(args.get(i).ok_or("--root needs a path")?);
            }
            "--target-dir" => {
                i += 1;
                target_dir = Some(PathBuf::from(args.get(i).ok_or("--target-dir needs a path")?));
            }
            "--once" | "once" => once = true,
            "--dry-run" | "dry-run" => dry_run = true,
            "--status" | "status" => status = true,
            "--list-templates" => list_templates = true,
            "--inspect-template" => {
                i += 1;
                inspect_template = Some(
                    args.get(i)
                        .ok_or("--inspect-template needs a template name or path")?
                        .clone(),
                );
            }
            "--json" => json = true,
            "-h" | "--help" => {
                println!(
                    "desktop-pet manager [OPTIONS]\n\
                     desktop-pet auto [status|once|dry-run]\n\n\
                     Options:\n\
                       --config PATH                 Config JSON path\n\
                       --root PATH                   Root directory\n\
                       --once                        Scan /proc once and print schedule plan\n\
                       --dry-run                     Log scheduling actions without spawning\n\
                       --status                      Show running scheduler status\n\
                       --json                        JSON output"
                );
                return Ok(());
            }
            other => return Err(format!("unknown manager argument: {other}")),
        }
        i += 1;
    }

    if list_templates {
        let mut t_args = vec!["--root".into(), root_dir.display().to_string()];
        if json {
            t_args.push("--json".into());
        }
        return cmd_templates(&t_args);
    }
    if let Some(tpl_ref) = inspect_template {
        let mut i_args = vec![tpl_ref, "--root".into(), root_dir.display().to_string()];
        if json {
            i_args.push("--json".into());
        }
        return cmd_inspect(&i_args);
    }
    if status {
        return mgr_runtime::print_status(json);
    }

    set_process_name("pet-manager");
    let target_dir = target_dir.unwrap_or_else(|| {
        std::env::var_os("CARGO_TARGET_DIR")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("release"))
            .unwrap_or_else(|| root_dir.join("target/release"))
    });

    mgr_runtime::run(mgr_runtime::RunOptions {
        config_path,
        root_dir,
        target_dir,
        once,
        dry_run,
        json,
        self_exec_subcommand: Some("run".to_owned()),
    })
}

fn cmd_auto(args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        return cmd_manager_foreground(args);
    }
    if stop_by_comm("pet-manager")? {
        println!("pet-manager 已关闭");
        return Ok(());
    }
    let root_dir = default_root();
    let spawn_args = vec![
        "manager".to_owned(),
        "--root".to_owned(),
        root_dir.display().to_string(),
    ];
    let (mut child, log_path) = spawn_detached(&spawn_args, &[], "pet-manager")?;
    verify_daemon_started(&mut child, "pet-manager", &log_path)?;
    println!("pet-manager 已启动 (日志: {})", log_path.display());
    Ok(())
}

fn print_help() {
    println!(
        "desktop-pet — Linux Desktop Pet All-in-One 二进制\n\
         \n\
         用法:\n\
           desktop-pet <名字|别名>                     后台启停桌宠（claude/codex/dsh/grok/qwen/gemini/glm/kimi/niko/longer）\n\
           desktop-pet <名字|别名> size <50..150>      设置大小百分比（运行中热生效）\n\
           desktop-pet <名字|别名> prepare [--force]   为该桌宠生成优化图集缓存\n\
           desktop-pet run <模板|路径> [素材目录]      前台运行任意内置或自定义模板桌宠\n\
           desktop-pet auto [status|once|dry-run]      启停或查看内置进程调度器\n\
           desktop-pet manager [OPTIONS]               前台运行进程调度器（兼容 pet-manager 参数）\n\
           desktop-pet list [--json]                   查看全部 10 只内置桌宠状态与素材来源\n\
           desktop-pet stop [all|<名字>]               停止运行中的桌宠或调度器\n\
           desktop-pet templates [--json]              列出内置与自定义模板\n\
           desktop-pet inspect <模板|路径> [--json]    解析并校验模板继承关系\n\
           desktop-pet prepare [--pets all|...]        批量生成优化图集缓存\n\
           desktop-pet pack [--output PATH] [--prepare]将优化图集打包进单文件 All-in-One 二进制\n\
           desktop-pet bundle-info [--json]            查看当前二进制内嵌的模板与资源包信息\n\
         \n\
         多调用（argv[0] symlink）兼容:\n\
           将本二进制软链接为 claude-girl / codex-girl / ... / webshot-niko / webst-longer /\n\
           pet-manager / pet-runner 即可直接以对应独立程序方式运行。"
    );
}

fn entry() -> Result<(), String> {
    let raw_argv0 = std::env::args_os()
        .next()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let invoked_as = Path::new(&raw_argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("desktop-pet");

    let args: Vec<String> = std::env::args().skip(1).collect();

    // argv[0] multicall dispatch for drop-in replacement of standalone binaries.
    if invoked_as == "pet-manager" {
        return cmd_manager_foreground(&args);
    }
    if invoked_as == "pet-runner" {
        return cmd_run(&args);
    }
    if let Some(pet) = BUILTIN_PETS.iter().find(|p| p.name == invoked_as) {
        let root_dir = default_root();
        let mut media_override = None;
        let mut pass_args = Vec::new();
        let mut i = 0;
        while i < args.len() {
            if args[i] == "--media-dir" {
                i += 1;
                media_override = Some(PathBuf::from(
                    args.get(i).ok_or("--media-dir needs a path")?,
                ));
            } else {
                pass_args.push(args[i].clone());
            }
            i += 1;
        }
        return run_pet_foreground(pet.name, &root_dir, media_override, pass_args);
    }

    let Some(first) = args.first().map(String::as_str) else {
        print_help();
        return Ok(());
    };
    let rest = &args[1..];

    match first {
        "-h" | "--help" | "help" => {
            print_help();
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("desktop-pet {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "run" => cmd_run(rest),
        "auto" => cmd_auto(rest),
        "manager" => cmd_manager_foreground(rest),
        "templates" => cmd_templates(rest),
        "inspect" => cmd_inspect(rest),
        "prepare" => cmd_prepare(rest),
        "pack" => cmd_pack(rest),
        "bundle-info" | "info" => cmd_bundle_info(rest),
        "list" => cmd_list(rest),
        "stop" => cmd_stop(rest),
        other => {
            let Some(pet) = resolve_pet_alias(other) else {
                return Err(format!("unknown command or pet: {other}; see --help"));
            };
            let root_dir = default_root();
            match rest.first().map(String::as_str) {
                None => toggle_pet_daemon(pet, &root_dir),
                Some("size") => {
                    let pct = rest
                        .get(1)
                        .ok_or("size requires a percentage (50..150)")?;
                    run_pet_foreground(
                        pet.name,
                        &root_dir,
                        None,
                        vec!["--scale".to_owned(), pct.clone()],
                    )
                }
                Some("prepare") => {
                    let force = rest[1..].iter().any(|a| a == "--force");
                    prepare_pets(&root_dir, &[pet.name.to_owned()], force, 1)
                }
                Some("run") | Some("--foreground") => {
                    let mut run_args = vec![pet.name.to_owned()];
                    run_args.extend_from_slice(&rest[1..]);
                    cmd_run(&run_args)
                }
                Some(sub) => Err(format!("unknown subcommand for {}: {sub}", pet.name)),
            }
        }
    }
}

fn main() {
    if let Err(e) = entry() {
        eprintln!("desktop-pet: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_ten_pets_and_aliases() {
        assert_eq!(BUILTIN_PETS.len(), 10);
        for (alias, expected) in [
            ("claude", "claude-girl"),
            ("codex", "codex-girl"),
            ("dsh", "dsh-girl"),
            ("grok", "grok-girl"),
            ("qwen", "qwen-girl"),
            ("gemini", "gemini-girl"),
            ("glm", "glm-girl"),
            ("kimi", "kimi-girl"),
            ("niko", "webshot-niko"),
            ("webshot", "webshot-niko"),
            ("longer", "webst-longer"),
            ("webst", "webst-longer"),
            ("webshot-niko", "webshot-niko"),
            ("webst-longer", "webst-longer"),
        ] {
            assert_eq!(resolve_pet_alias(alias).map(|p| p.name), Some(expected));
        }
        assert!(resolve_pet_alias("unknown-pet").is_none());
    }

    #[test]
    fn all_embedded_builtin_templates_load_and_validate_without_disk() {
        let empty_dirs: Vec<PathBuf> = Vec::new();
        for pet in BUILTIN_PETS {
            let tpl = template::load_template_with_builtins(
                pet.name,
                &empty_dirs,
                builtin_templates::BUILTIN_TEMPLATES,
            )
            .unwrap_or_else(|e| panic!("failed to load embedded template {}: {e}", pet.name));
            assert_eq!(tpl.name, pet.name);
            assert!(tpl.pose_anim("idle").is_some());
            assert!(tpl.pose_anim("happy").is_some());
        }
        let discovered = template::discover_templates_with_builtins(
            &empty_dirs,
            builtin_templates::BUILTIN_TEMPLATES,
        );
        assert!(discovered.len() >= 11);
    }

    #[test]
    fn pet_selection_parses_all_and_aliases() {
        let all = parse_pet_selection("all").unwrap();
        assert_eq!(all.len(), 10);
        let sub = parse_pet_selection("claude,niko,longer,claude-girl").unwrap();
        assert_eq!(sub, vec!["claude-girl", "webshot-niko", "webst-longer"]);
    }
}

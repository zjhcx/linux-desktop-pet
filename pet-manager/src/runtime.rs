//! Process lifecycle management, signal handling, and status reporting.
use crate::config::{self, ALL_PETS, ConfigWatcher, SchedulerConfig};
use crate::proc_scan::{count_matches, find_running_pets, scan_processes};
use crate::scheduler::{ScheduleAction, ScheduleReport, Scheduler};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

pub fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
    }
}

pub struct RunOptions {
    pub config_path: PathBuf,
    pub root_dir: PathBuf,
    pub target_dir: PathBuf,
    pub once: bool,
    pub dry_run: bool,
    pub json: bool,
    /// When set (e.g. `Some("run")`), spawn `std::env::current_exe()` with
    /// `[subcommand, pet, "--root", root_dir]` instead of looking for external binaries.
    pub self_exec_subcommand: Option<String>,
}

#[derive(Serialize)]
struct StatusFile {
    pid: u32,
    updated_epoch_secs: u64,
    dry_run: bool,
    report: ScheduleReport,
}

fn write_status(dry_run: bool, report: &ScheduleReport) {
    let path = config::status_path();
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let updated_epoch_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let payload = StatusFile {
        pid: std::process::id(),
        updated_epoch_secs,
        dry_run,
        report: report.clone(),
    };
    let tmp = parent.join(format!("scheduler-status.json.tmp.{}", std::process::id()));
    let Ok(bytes) = serde_json::to_vec_pretty(&payload) else {
        return;
    };
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn print_report_human(report: &ScheduleReport, dry_run: bool) {
    let prefix = if dry_run { "[dry-run] " } else { "" };
    println!(
        "{prefix}scheduler enabled={} active={}/{}",
        report.enabled,
        report.active_count,
        report
            .max_concurrent
            .map(|n| n.to_string())
            .unwrap_or_else(|| "unlimited".into())
    );
    for pet in &report.pets {
        let state = if pet.managed_running {
            "managed"
        } else if pet.external_running {
            "external"
        } else {
            "stopped"
        };
        let slot = pet
            .slot
            .map(|s| format!("slot={s} right={}px", pet.margin_right.unwrap_or(0)))
            .unwrap_or_else(|| "-".into());
        println!(
            "  {:<12} mode={:?} prio={:<3} match={:<2} state={:<8} desired={:<5} {}",
            pet.pet, pet.mode, pet.priority, pet.matched_count, state, pet.desired, slot
        );
    }
    for action in &report.actions {
        match action {
            ScheduleAction::Start {
                pet,
                margin_right,
                margin_bottom,
                reason,
            } => println!(
                "{prefix}ACTION START {pet} right={margin_right} bottom={margin_bottom} ({reason})"
            ),
            ScheduleAction::Stop { pet, reason } => {
                println!("{prefix}ACTION STOP  {pet} ({reason})")
            }
        }
    }
}

pub fn print_status(json: bool) -> Result<(), String> {
    let path = config::status_path();
    let content = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e} (is pet-manager running?)", path.display()))?;
    if json {
        println!("{content}");
        return Ok(());
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| format!("invalid status JSON: {e}"))?;
    let pid = parsed["pid"].as_u64().unwrap_or(0);
    let updated = parsed["updated_epoch_secs"].as_u64().unwrap_or(0);
    let dry_run = parsed["dry_run"].as_bool().unwrap_or(false);
    println!("pet-manager pid={pid} updated={updated} dry_run={dry_run}");
    let enabled = parsed["report"]["enabled"].as_bool().unwrap_or(false);
    let active = parsed["report"]["active_count"].as_u64().unwrap_or(0);
    let max_c = parsed["report"]["max_concurrent"]
        .as_u64()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "unlimited".into());
    println!("scheduler enabled={enabled} active={active}/{max_c}");
    if let Some(pets) = parsed["report"]["pets"].as_array() {
        for p in pets {
            let name = p["pet"].as_str().unwrap_or("?");
            let mode = p["mode"].as_str().unwrap_or("?");
            let matched = p["matched_count"].as_u64().unwrap_or(0);
            let managed = p["managed_running"].as_bool().unwrap_or(false);
            let external = p["external_running"].as_bool().unwrap_or(false);
            let state = if managed {
                "managed"
            } else if external {
                "external"
            } else {
                "stopped"
            };
            let slot = p["slot"]
                .as_u64()
                .map(|s| format!("slot={s} right={}px", p["margin_right"].as_i64().unwrap_or(0)))
                .unwrap_or_else(|| "-".into());
            println!("  {name:<12} mode={mode:<6} match={matched:<2} state={state:<8} {slot}");
        }
    }
    Ok(())
}

fn spawn_pet(
    root_dir: &Path,
    target_dir: &Path,
    self_exec_subcommand: Option<&str>,
    pet: &str,
    margin_right: i32,
    margin_bottom: i32,
) -> Result<Child, String> {
    let bin = target_dir.join(pet);
    let state = config::state_dir();
    std::fs::create_dir_all(&state).map_err(|e| format!("create state dir: {e}"))?;
    let log_path = state.join(format!("{pet}.log"));
    let log = File::create(&log_path).map_err(|e| format!("open {}: {e}", log_path.display()))?;
    let err = log
        .try_clone()
        .map_err(|e| format!("clone log fd: {e}"))?;

    let mut cmd = if let Some(subcmd) = self_exec_subcommand {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let mut c = Command::new(exe);
        c.arg(subcmd).arg(pet).arg("--root").arg(root_dir);
        c
    } else if bin.is_file() {
        let mut c = Command::new(&bin);
        c.arg("--media-dir").arg(root_dir.join(pet).join("media"));
        c
    } else {
        let runner = target_dir.join("pet-runner");
        if !runner.is_file() {
            return Err(format!(
                "binary not found: {} (and no pet-runner fallback at {})",
                bin.display(),
                runner.display()
            ));
        }
        let dirs = crate::template::default_search_dirs(root_dir);
        let tpl = crate::template::load_template(pet, &dirs)?;
        let mut c = Command::new(&runner);
        c.arg("--template")
            .arg(&tpl.source_path)
            .arg("--root")
            .arg(root_dir);
        if let Some(media) = tpl.media_dir {
            c.arg("--media-dir").arg(media);
        }
        c
    };

    cmd.env("PET_MARGIN_RIGHT", margin_right.to_string())
        .env("PET_MARGIN_BOTTOM", margin_bottom.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err))
        .spawn()
        .map_err(|e| format!("spawn {pet}: {e}"))
}

fn stop_child(pet: &str, mut child: Child) {
    let pid = child.id() as libc::pid_t;
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            _ => break,
        }
    }
    eprintln!("pet-manager: {pet} (pid {pid}) did not exit on SIGTERM; sending SIGKILL");
    let _ = child.kill();
    let _ = child.wait();
}

fn build_ignore_set(cfg: &SchedulerConfig) -> Vec<String> {
    let mut names: HashSet<String> = ALL_PETS.iter().map(|s| (*s).to_owned()).collect();
    for extra in [
        "pet-manager",
        "pet-runner",
        "desktop-pet",
        "desktop-pet-aio",
        "webshot-niko",
        "webst-longer",
    ] {
        names.insert(extra.into());
    }
    for r in &cfg.rules {
        names.insert(r.pet.clone());
    }
    names.into_iter().collect()
}

fn collect_observed_counts(cfg: &SchedulerConfig) -> HashMap<String, usize> {
    let ignore_owned = build_ignore_set(cfg);
    let ignore_refs: HashSet<&str> = ignore_owned.iter().map(String::as_str).collect();
    let entries = scan_processes(Path::new("/proc"), std::process::id(), &ignore_refs);
    let mut counts = HashMap::with_capacity(cfg.rules.len());
    for rule in &cfg.rules {
        counts.insert(rule.pet.clone(), count_matches(&entries, &rule.match_patterns));
    }
    counts
}

fn collect_external_running(cfg: &SchedulerConfig, managed: &HashMap<String, Child>) -> HashSet<String> {
    let mut pet_names: HashSet<&str> = ALL_PETS.iter().copied().collect();
    for r in &cfg.rules {
        pet_names.insert(&r.pet);
    }
    let pet_list: Vec<&str> = pet_names.into_iter().collect();
    let found = find_running_pets(Path::new("/proc"), &pet_list);
    let mut external = HashSet::new();
    for (pet, pids) in found {
        let managed_pid = managed.get(&pet).map(Child::id);
        if pids.iter().any(|&pid| Some(pid) != managed_pid) {
            external.insert(pet);
        }
    }
    external
}

pub fn run(opts: RunOptions) -> Result<(), String> {
    install_signal_handlers();
    let mut watcher = ConfigWatcher::new(opts.config_path)?;
    let mut scheduler = Scheduler::new();
    let mut managed: HashMap<String, Child> = HashMap::new();
    let start = Instant::now();

    if opts.once {
        let cfg = &watcher.current;
        let counts = collect_observed_counts(cfg);
        let external = collect_external_running(cfg, &managed);
        // For --once, evaluate immediately without waiting for start_debounce_ms.
        let mut instant_cfg = cfg.clone();
        instant_cfg.start_debounce_ms = 0;
        let report = scheduler.tick(&instant_cfg, 0, &counts, &HashSet::new(), &external);
        if opts.json {
            let out = serde_json::to_string_pretty(&report)
                .map_err(|e| format!("serialize report: {e}"))?;
            println!("{out}");
        } else {
            print_report_human(&report, true);
        }
        return Ok(());
    }

    eprintln!(
        "pet-manager: started (config={}, root={}, dry_run={})",
        watcher.path().display(),
        opts.root_dir.display(),
        opts.dry_run
    );

    while !SHUTDOWN.load(Ordering::SeqCst) {
        if watcher.poll() {
            eprintln!("pet-manager: reloaded config from {}", watcher.path().display());
        }
        // Reap any exited managed children.
        managed.retain(|pet, child| match child.try_wait() {
            Ok(Some(status)) => {
                eprintln!("pet-manager: managed {pet} exited ({status})");
                false
            }
            Ok(None) => true,
            Err(e) => {
                eprintln!("pet-manager: wait {pet}: {e}");
                false
            }
        });

        let cfg = watcher.current.clone();
        let now_ms = start.elapsed().as_millis() as u64;
        let counts = collect_observed_counts(&cfg);
        let running_managed: HashSet<String> = managed.keys().cloned().collect();
        let running_external = collect_external_running(&cfg, &managed);

        let report = scheduler.tick(&cfg, now_ms, &counts, &running_managed, &running_external);
        write_status(opts.dry_run, &report);

        for action in &report.actions {
            match action {
                ScheduleAction::Start {
                    pet,
                    margin_right,
                    margin_bottom,
                    reason,
                } => {
                    if opts.dry_run {
                        eprintln!(
                            "pet-manager [dry-run]: would start {pet} right={margin_right} bottom={margin_bottom} ({reason})"
                        );
                    } else {
                        match spawn_pet(
                            &opts.root_dir,
                            &opts.target_dir,
                            opts.self_exec_subcommand.as_deref(),
                            pet,
                            *margin_right,
                            *margin_bottom,
                        ) {
                            Ok(child) => {
                                eprintln!(
                                    "pet-manager: started {pet} (pid {}, right={margin_right}, bottom={margin_bottom}, {reason})",
                                    child.id()
                                );
                                managed.insert(pet.clone(), child);
                            }
                            Err(e) => eprintln!("pet-manager: failed to start {pet}: {e}"),
                        }
                    }
                }
                ScheduleAction::Stop { pet, reason } => {
                    if opts.dry_run {
                        eprintln!("pet-manager [dry-run]: would stop {pet} ({reason})");
                    } else if let Some(child) = managed.remove(pet) {
                        eprintln!("pet-manager: stopping {pet} ({reason})");
                        stop_child(pet, child);
                    }
                }
            }
        }

        let sleep_ms = cfg.poll_interval_ms.max(200);
        let wake_at = Instant::now() + Duration::from_millis(sleep_ms);
        while Instant::now() < wake_at && !SHUTDOWN.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    eprintln!("pet-manager: shutting down, stopping {} managed pet(s)", managed.len());
    for (pet, child) in managed {
        stop_child(&pet, child);
    }
    let _ = std::fs::remove_file(config::status_path());
    Ok(())
}

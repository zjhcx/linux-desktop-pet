//! Linux /proc process scanner matching comm and argv basenames.
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub comm: String,
    pub argv: Vec<String>,
}

/// Scans `proc_dir` (usually `/proc`) for running processes, skipping the
/// current process (`self_pid`) and any names in `ignore_comms`.
pub fn scan_processes(
    proc_dir: &Path,
    self_pid: u32,
    ignore_comms: &HashSet<&str>,
) -> Vec<ProcessEntry> {
    let mut entries = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(proc_dir) else {
        return entries;
    };
    for dir_entry in read_dir.flatten() {
        let name = dir_entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let path = dir_entry.path();
        let Ok(comm_raw) = std::fs::read_to_string(path.join("comm")) else {
            continue;
        };
        let comm = comm_raw.trim().to_owned();
        if ignore_comms.contains(comm.as_str()) {
            continue;
        }
        let argv = std::fs::read(path.join("cmdline"))
            .map(|bytes| parse_cmdline(&bytes))
            .unwrap_or_default();
        entries.push(ProcessEntry { pid, comm, argv });
    }
    entries
}

fn parse_cmdline(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

fn basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

/// Returns true if a process matches a configured pattern.
/// Matches either exact `comm` or the basename of any non-flag argv token.
pub fn matches_pattern(entry: &ProcessEntry, pattern: &str) -> bool {
    if entry.comm == pattern {
        return true;
    }
    // Check argv[0] and script/subcommand paths (skip flags like -c / --resume).
    // For interpreters like `node /path/to/codex` or `python3 /bin/qwen`,
    // matching non-flag token basenames catches wrapped CLI tools cleanly.
    for (idx, token) in entry.argv.iter().enumerate() {
        if token.starts_with('-') {
            continue;
        }
        if idx > 0 && basename(token) == "sh" {
            continue;
        }
        if basename(token) == pattern {
            return true;
        }
    }
    false
}

/// Counts unique processes matching any pattern in `patterns`.
pub fn count_matches(entries: &[ProcessEntry], patterns: &[String]) -> usize {
    if patterns.is_empty() {
        return 0;
    }
    entries
        .iter()
        .filter(|entry| patterns.iter().any(|p| matches_pattern(entry, p)))
        .count()
}

fn is_zombie(proc_entry: &Path) -> bool {
    let Ok(status) = std::fs::read_to_string(proc_entry.join("status")) else {
        return false;
    };
    status.lines().any(|line| {
        line.strip_prefix("State:")
            .map(str::trim_start)
            .is_some_and(|s| s.starts_with('Z') || s.starts_with('X'))
    })
}

/// Finds running pet processes in `proc_dir` keyed by their `comm` name.
pub fn find_running_pets(proc_dir: &Path, pet_names: &[&str]) -> HashMap<String, Vec<u32>> {
    let wanted: HashSet<&str> = pet_names.iter().copied().collect();
    let mut found: HashMap<String, Vec<u32>> = HashMap::new();
    let Ok(read_dir) = std::fs::read_dir(proc_dir) else {
        return found;
    };
    for dir_entry in read_dir.flatten() {
        let name = dir_entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let entry_path = dir_entry.path();
        if is_zombie(&entry_path) {
            continue;
        }
        let Ok(comm_raw) = std::fs::read_to_string(entry_path.join("comm")) else {
            continue;
        };
        let comm = comm_raw.trim();
        if wanted.contains(comm) {
            found.entry(comm.to_owned()).or_default().push(pid);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_proc(dir: &Path, pid: &str, comm: &str, argv: &[&str]) {
        let p = dir.join(pid);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
        let mut cmdline = Vec::new();
        for arg in argv {
            cmdline.extend_from_slice(arg.as_bytes());
            cmdline.push(0);
        }
        std::fs::write(p.join("cmdline"), cmdline).unwrap();
    }

    #[test]
    fn matches_direct_and_wrapped_cli_processes() {
        let tmp = tempfile::tempdir().unwrap();
        make_proc(tmp.path(), "100", "claude", &["claude"]);
        make_proc(
            tmp.path(),
            "101",
            "node",
            &["node", "/usr/local/bin/codex", "--model", "o3"],
        );
        make_proc(tmp.path(), "102", "kitty", &["kitty"]);
        make_proc(tmp.path(), "103", "claude-girl", &["claude-girl"]);
        make_proc(tmp.path(), "104", "pet-manager", &["pet-manager"]);

        let ignore: HashSet<&str> = ["claude-girl", "pet-manager"].into_iter().collect();
        let procs = scan_processes(tmp.path(), 999, &ignore);
        assert_eq!(procs.len(), 3);
        assert_eq!(count_matches(&procs, &["claude".into()]), 1);
        assert_eq!(count_matches(&procs, &["codex".into()]), 1);
        assert_eq!(count_matches(&procs, &["qwen".into()]), 0);
    }

    #[test]
    fn skips_self_pid_and_finds_running_pets() {
        let tmp = tempfile::tempdir().unwrap();
        make_proc(tmp.path(), "50", "claude", &["claude"]);
        make_proc(tmp.path(), "51", "claude-girl", &["claude-girl"]);

        let procs = scan_processes(tmp.path(), 50, &HashSet::new());
        assert_eq!(count_matches(&procs, &["claude".into()]), 0);

        let pets = find_running_pets(tmp.path(), &["claude-girl", "codex-girl"]);
        assert_eq!(pets.get("claude-girl"), Some(&vec![51]));
        assert!(!pets.contains_key("codex-girl"));
    }

    #[test]
    fn missing_proc_dir_returns_empty() {
        let procs = scan_processes(Path::new("/nonexistent-proc-dir-test"), 1, &HashSet::new());
        assert!(procs.is_empty());
    }

    #[test]
    fn ignores_zombie_processes() {
        let tmp = tempfile::tempdir().unwrap();
        make_proc(tmp.path(), "60", "webshot-niko", &["webshot-niko"]);
        std::fs::write(tmp.path().join("60/status"), "Name:\twebshot-niko\nState:\tZ (zombie)\n")
            .unwrap();
        make_proc(tmp.path(), "61", "claude-girl", &["claude-girl"]);
        std::fs::write(tmp.path().join("61/status"), "Name:\tclaude-girl\nState:\tS (sleeping)\n")
            .unwrap();

        let pets = find_running_pets(tmp.path(), &["webshot-niko", "claude-girl"]);
        assert!(!pets.contains_key("webshot-niko"));
        assert_eq!(pets.get("claude-girl"), Some(&vec![61]));
    }
}

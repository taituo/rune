//! Automatic checks: build and test a recorded world, not the live directory.
//!
//! A check runs in a long-lived per-worktree workspace that is moved to the checked tree by rewriting
//! only changed files; ignored build output stays, so incremental builds stay warm. It runs without
//! network when the machine allows. Results are keyed by (tree, command, timeout): compatible checks reuse results.

use crate::engine::Engine;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use sha2::{Digest, Sha256};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Score {
    pub passed: u64,
    pub failed: u64,
    pub green: bool,
    /// Higher is better. Passed tests when the output says, else 1 for green and 0 for red.
    pub value: f64,
}

impl Score {
    /// Acceptance first, then partial progress within the same acceptance status.
    /// Test counts are a heuristic, not a comparable metric across different suites.
    pub fn compare(&self, other: &Self) -> std::cmp::Ordering {
        self.green.cmp(&other.green).then_with(|| self.value.partial_cmp(&other.value).unwrap_or(std::cmp::Ordering::Equal))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub cmd: String,
    pub tree: String,
    pub exit: i64,
    pub score: Score,
    pub tail: String,
    pub duration_ms: u64,
    pub cached: bool,
}

/// Guess the project's check command from its files.
pub fn detect(dir: &Path) -> Option<String> {
    let has = |f: &str| dir.join(f).exists();
    if has("Cargo.toml") {
        return Some("cargo test --quiet 2>&1".into());
    }
    if has("go.mod") {
        return Some("go test ./... 2>&1".into());
    }
    if has("package.json") {
        let pj = std::fs::read_to_string(dir.join("package.json")).unwrap_or_default();
        if pj.contains("\"test\"") {
            return Some("npm test --silent 2>&1".into());
        }
    }
    if has("pyproject.toml") || has("pytest.ini") || has("setup.py") || dir.join("tests").is_dir() {
        return Some("python3 -m pytest -q 2>&1".into());
    }
    if let Ok(mk) = std::fs::read_to_string(dir.join("Makefile")) {
        if mk.lines().any(|l| l.starts_with("test:")) {
            return Some("make test 2>&1".into());
        }
    }
    None
}

/// Parse test summaries. Finite `rune-score: N` overrides progress, never acceptance.
pub fn parse(output: &str, exit: i64) -> Score {
    let green = exit == 0;
    let mut passed = 0u64;
    let mut failed = 0u64;
    let mut found = false;
    let mut explicit: Option<f64> = None;
    let num_before = |line: &str, word: &str| -> Option<u64> {
        let i = line.find(word)?;
        line[..i].trim_end().rsplit(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    };
    for line in output.lines() {
        let l = line.trim();
        if let Some(v) = l.strip_prefix("rune-score:") {
            explicit = v.trim().parse::<f64>().ok().filter(|v| v.is_finite());
        }
        // cargo: "test result: ok. 8 passed; 0 failed; ..."
        // pytest: "3 passed, 1 failed in 0.1s"; jest: "Tests: 1 failed, 3 passed, 4 total"
        if l.starts_with("test result:") || l.contains(" passed") || l.contains(" failed") {
            let p = num_before(l, " passed");
            let f = num_before(l, " failed");
            if p.is_some() || f.is_some() {
                found = true;
                passed += p.unwrap_or(0);
                failed += f.unwrap_or(0);
            }
        }
        // go: "ok  	pkg	0.1s" / "FAIL	pkg	0.1s"
        if l.starts_with("ok  \t") || (l.starts_with("ok ") && l.contains('\t')) {
            passed += 1;
            found = true;
        } else if l.starts_with("FAIL\t") {
            failed += 1;
            found = true;
        }
    }
    let value = match explicit {
        Some(v) => v,
        None if found => passed as f64,
        None => {
            if green {
                1.0
            } else {
                0.0
            }
        }
    };
    Score { passed, failed, green, value }
}

pub fn run(eng: &Engine, tree: &str, cmd: &str, timeout: Duration) -> Result<CheckResult> {
    // Results produced with the old shared Cargo target may have run another tree's binary.
    let cache_cmd = format!("workspace-target-v1:timeout-ns={}:{cmd}", timeout.as_nanos());
    if let Some((exit, out)) = eng.store.result(tree, &cache_cmd)? {
        return Ok(CheckResult {
            cmd: cmd.into(),
            tree: tree.into(),
            exit,
            score: parse(&out, exit),
            tail: tail(&out, 40),
            duration_ms: 0,
            cached: true,
        });
    }
    let dir = eng.home.join("checks").join(&eng.world.key);
    eng.world.checkout_into(&dir, tree)?;
    let (exit, out, duration_ms) = exec(&dir, cmd, timeout)?;
    let kept = tail(&out, 200);
    eng.store.put_result(tree, &cache_cmd, exit, &kept)?;
    Ok(CheckResult {
        cmd: cmd.into(),
        tree: tree.into(),
        exit,
        // Scored from the same kept tail as a cache hit would be, so fresh and cached results agree.
        score: parse(&kept, exit),
        tail: tail(&out, 40),
        duration_ms,
        cached: false,
    })
}

/// Run `cmd` in `dir` (offline when possible), in its own process group, killed on timeout.
/// Returns (exit, combined output, milliseconds). Exit -2 = timed out.
pub fn exec(dir: &Path, cmd: &str, timeout: Duration) -> Result<(i64, String, u64)> {
    let root = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    exec_with_target(dir, cmd, timeout, root.as_deref())
}

/// Cargo can reuse a package from another checkout if its source timestamps look old enough.
/// Scope the configured cache root by canonical workspace, including forks and scored trees.
pub(crate) fn cargo_target(dir: &Path, root: &Path) -> PathBuf {
    let workspace = std::fs::canonicalize(dir).unwrap_or_else(|_| std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()));
    let root = if root.is_absolute() { root.to_path_buf() } else { workspace.join(root) };
    let key = hex::encode(Sha256::digest(workspace.to_string_lossy().as_bytes()));
    root.join("rune-workspaces").join(&key[..16])
}

pub(crate) fn cargo_target_from_env(dir: &Path) -> Option<PathBuf> {
    std::env::var_os("CARGO_TARGET_DIR").map(|root| cargo_target(dir, Path::new(&root)))
}

pub(crate) fn clean_cargo_target(dir: &Path) {
    if let Some(target) = cargo_target_from_env(dir) {
        let _ = std::fs::remove_dir_all(target);
    }
}

fn exec_with_target(dir: &Path, cmd: &str, timeout: Duration, target_root: Option<&Path>) -> Result<(i64, String, u64)> {
    let start = Instant::now();
    let mut c = Command::new("bash");
    c.arg("-c").arg(cmd);
    if crate::agent::tools::offline_available() {
        crate::sandbox::offline(&mut c, true); // no network, loopback up
    }
    if let Some(root) = target_root {
        c.env("CARGO_TARGET_DIR", cargo_target(dir, root));
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let out_path = std::env::temp_dir().join(format!("rune-check-{}-{seq}.out", std::process::id()));
    let f = std::fs::File::create(&out_path)?;
    let mut child = std::os::unix::process::CommandExt::process_group(
        c.current_dir(dir).stdin(Stdio::null()).stdout(f.try_clone()?).stderr(f).env("CI", "1").env("RUNE_CHECK", "1"),
        0,
    )
    .spawn()?;
    let exit = loop {
        if let Some(s) = child.try_wait()? {
            break s.code().unwrap_or(-1) as i64;
        }
        if start.elapsed() > timeout {
            let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", child.id())]).status();
            let _ = child.wait();
            break -2;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let out = String::from_utf8_lossy(&std::fs::read(&out_path).unwrap_or_default()).into_owned();
    let _ = std::fs::remove_file(&out_path);
    let out = if exit == -2 { format!("{out}\n[check timed out after {}s]", timeout.as_secs()) } else { out };
    Ok((exit, out, start.elapsed().as_millis() as u64))
}

fn tail(s: &str, lines: usize) -> String {
    let v: Vec<&str> = s.lines().collect();
    v[v.len().saturating_sub(lines)..].join("\n")
}


#[cfg(test)]
mod target_tests {
    use super::*;

    #[test]
    fn different_workspaces_cannot_reuse_each_others_cargo_binaries() {
        let d = tempfile::tempdir().unwrap();
        // Both versions exist before either build, as happens with parallel eval cells. A fresh
        // materialization timestamp alone is insufficient once the other checkout builds later.
        for (name, value) in [("a", 0), ("b", 1)] {
            let p = d.path().join(name);
            std::fs::create_dir_all(p.join("src")).unwrap();
            std::fs::create_dir_all(p.join("tests")).unwrap();
            std::fs::write(p.join("Cargo.toml"), "[package]\nname=\"target-fixture\"\nversion=\"0.1.0\"\nedition=\"2021\"\n").unwrap();
            std::fs::write(p.join("src/lib.rs"), format!("pub fn value()->u8{{{value}}}\n")).unwrap();
            std::fs::write(p.join("tests/probe.rs"), "#[test] fn probe(){println!(\"VALUE={}\",target_fixture::value());}\n").unwrap();
        }
        let root = d.path().join("cache");
        for (name, expected) in [("a", 0), ("b", 1), ("a", 0)] {
            let (exit, output, _) = exec_with_target(&d.path().join(name), "cargo test -q --offline --test probe -- --nocapture", Duration::from_secs(30), Some(&root)).unwrap();
            assert_eq!(exit, 0, "{output}");
            assert!(output.contains(&format!("VALUE={expected}")), "{name}: {output}");
        }
    }
}

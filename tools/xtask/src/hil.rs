//! H3: Tier-B hardware-coupled changes may not land on `main` without real
//! board evidence.
//!
//! This gate does not run the hardware. It enforces the declaration and the
//! evidence field, and refuses `NOT_RUN` except on draft PRs or `hil-pending/*`
//! branches (the workflow passes `--allow-not-run` for those).

use std::collections::BTreeSet;
use std::process::Command;

use crate::repo::Repo;

/// Paths whose changes need board evidence. Keep this list in
/// `docs/design/gates.md` in sync; the selftest checks both directions.
const TIER_B: &[&str] = &[
    "runtime/action-core/src/capture/",
    "runtime/action-core/src/encode/",
    "runtime/action-core/src/imu/",
    "runtime/action-core/src/clock.rs",
    "runtime/action-core/src/session.rs",
    "runtime/action-core/src/record/",
    "runtime/action-core/src/preview.rs",
    "runtime/action-core/examples/",
    "runtime/action-contract/src/encoder.rs",
    "runtime/action-contract/src/imu.rs",
    "runtime/action-contract/src/nv12.rs",
    "runtime/action-contract/src/sensor.rs",
    "runtime/action-contract/src/v4l2.rs",
    "runtime/actiond/",
    "runtime/ui/",
    "calibration/actioncal/",
    "deploy/",
    "config/",
    "tools/hil/",
];

pub fn is_tier_b(path: &str) -> bool {
    TIER_B
        .iter()
        .any(|prefix| path == *prefix || path.starts_with(prefix))
}

pub fn run(repo: &Repo, args: &[String]) -> Result<(), String> {
    let mut base = "main".to_string();
    let mut status = std::env::var("HIL_STATUS").unwrap_or_else(|_| "NOT_RUN".to_string());
    let mut evidence = std::env::var("HIL_EVIDENCE").unwrap_or_default();
    let mut allow_not_run = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--base" => {
                index += 1;
                base = args
                    .get(index)
                    .ok_or_else(|| "hil: --base needs a ref".to_string())?
                    .clone();
            }
            "--status" => {
                index += 1;
                status = args
                    .get(index)
                    .ok_or_else(|| "hil: --status needs a value".to_string())?
                    .clone();
            }
            "--evidence" => {
                index += 1;
                evidence = args
                    .get(index)
                    .ok_or_else(|| "hil: --evidence needs text".to_string())?
                    .clone();
            }
            "--allow-not-run" => allow_not_run = true,
            other => return Err(format!("hil: unknown option `{other}`")),
        }
        index += 1;
    }

    let changed = changed_files(repo, &base)?;
    let tier_b: Vec<String> = changed
        .iter()
        .filter(|path| is_tier_b(path))
        .cloned()
        .collect();
    if tier_b.is_empty() {
        println!(
            "xtask hil: Tier A ({} changed files), no board evidence required",
            changed.len()
        );
        return Ok(());
    }

    let mut effective = Vec::new();
    let mut downgraded = Vec::new();
    for path in tier_b {
        if code_changes(repo, &base, &path)? {
            effective.push(path);
        } else {
            downgraded.push(path);
        }
    }
    if effective.is_empty() {
        println!(
            "xtask hil: Tier A ({} files in Tier-B paths, but only comments or skeleton exit codes changed): {}",
            downgraded.len(),
            downgraded.join(", ")
        );
        return Ok(());
    }

    let status = status.to_ascii_uppercase();
    let evidence = evidence.trim();
    let evidence_ok = evidence.len() >= 4
        && !evidence.contains("TBD")
        && !evidence.contains('<')
        && !evidence.to_ascii_lowercase().contains("todo");

    if status == "PASS" && evidence_ok {
        println!(
            "xtask hil: Tier B with HIL: PASS ({} files); evidence: {evidence}",
            effective.len()
        );
        return Ok(());
    }
    if status == "NOT_RUN" && allow_not_run {
        println!(
            "xtask hil: Tier B with HIL: NOT_RUN allowed only because this is a draft/`hil-pending` branch"
        );
        return Ok(());
    }

    Err(format!(
        "Tier B change needs real board evidence before main.\n\
         Changed hardware-coupled files:\n  - {}\n\
         Declared status: HIL: {status}\n\
         Set `HIL: PASS` and `HIL Evidence: <RTT log / scope capture / current sample>` \
         in the PR body, or keep the PR draft or on a `hil-pending/*` branch.",
        effective.join("\n  - ")
    ))
}

fn code_changes(repo: &Repo, base: &str, path: &str) -> Result<bool, String> {
    let output = Command::new("git")
        .current_dir(repo.root())
        .args(["diff", "--no-color", "-U0", base, "--", path])
        .output()
        .map_err(|error| format!("hil: cannot run git diff for {path}: {error}"))?;
    if !output.status.success() {
        return Err(format!("hil: `git diff {base} -- {path}` failed"));
    }
    let skeleton = repo
        .read(path)
        .map(|text| text.contains("not implemented in this skeleton"))
        .unwrap_or(false);
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
            continue;
        }
        let Some(content) = line.strip_prefix('+').or_else(|| line.strip_prefix('-')) else {
            continue;
        };
        let trimmed = content.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
            || (skeleton
                && (trimmed.starts_with("std::process::exit(")
                    || trimmed.starts_with("process::exit(")))
        {
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

fn changed_files(repo: &Repo, base: &str) -> Result<BTreeSet<String>, String> {
    let mut files = BTreeSet::new();
    let output = Command::new("git")
        .current_dir(repo.root())
        .args(["diff", "--name-only", base, "--"])
        .output()
        .map_err(|error| format!("hil: cannot run git diff: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "hil: `git diff --name-only {base}` failed; fetch the base ref first"
        ));
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let line = line.trim();
        if !line.is_empty() {
            files.insert(line.to_string());
        }
    }

    let status = Command::new("git")
        .current_dir(repo.root())
        .args(["status", "--porcelain"])
        .output()
        .map_err(|error| format!("hil: cannot run git status: {error}"))?;
    for line in String::from_utf8_lossy(&status.stdout).lines() {
        if line.len() < 4 {
            continue;
        }
        let path = line[3..].trim();
        let path = path.rsplit(" -> ").next().unwrap_or(path);
        files.insert(path.trim_matches('"').to_string());
    }
    Ok(files)
}

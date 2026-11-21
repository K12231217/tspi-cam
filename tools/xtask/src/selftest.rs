//! Part 3 of the protocol: deterministic negative cases for the gates.
//!
//! Each case mutates a throwaway copy of this repo and requires the matching
//! gate to fail. A gate that cannot be made red is not a gate.

use std::fs;
use std::path::Path;

use crate::repo::Repo;
use crate::{arch, docs, hil, lint};

pub fn run(repo: &Repo) -> Result<(), String> {
    let temp = std::env::temp_dir().join(format!("tspi-cam-selftest-{}", std::process::id()));
    if temp.exists() {
        fs::remove_dir_all(&temp).map_err(|error| format!("clean {}: {error}", temp.display()))?;
    }
    fs::create_dir_all(&temp).map_err(|error| format!("create {}: {error}", temp.display()))?;

    let result = cases(repo, &temp);
    let _ = fs::remove_dir_all(&temp);
    result
}

fn cases(original: &Repo, temp: &Path) -> Result<(), String> {
    copy_tree(original.root(), temp)?;
    let repo = Repo::open(Some(temp.to_path_buf()))?;

    // REF: docs/design/gates.md §1, negative case 1 (arch).
    let manifest = repo.read("runtime/action-config/Cargo.toml")?;
    let mutated = insert_after(
        &manifest,
        "[dependencies]",
        "actiond = { path = \"../actiond\" }",
    );
    repo.write("runtime/action-config/Cargo.toml", &mutated)?;
    if arch::run(&repo).is_ok() {
        return Err("selftest: `arch` stayed green after adding action-config -> actiond".into());
    }
    repo.write("runtime/action-config/Cargo.toml", &manifest)?;
    println!("xtask selftest: arch red on a forbidden dependency");

    // REF: docs/design/gates.md §4, negative case 1b (internal module edge).
    let clock = repo.read("runtime/action-core/src/clock.rs")?;
    let mutated = format!("{clock}\nuse crate::capture::SourceInfo;\n");
    repo.write("runtime/action-core/src/clock.rs", &mutated)?;
    if arch::run(&repo).is_ok() {
        return Err("selftest: `arch` stayed green after clock -> capture".into());
    }
    repo.write("runtime/action-core/src/clock.rs", &clock)?;
    println!("xtask selftest: arch red on a forbidden internal module edge");

    // REF: docs/design/gates.md §1, negative case 2 (lint).
    let mut source = repo.read("runtime/action-core/src/types.rs")?;
    source.push_str("\n// TODO: missing owner and trigger\n");
    repo.write("runtime/action-core/src/types.rs", &source)?;
    if lint::run(&repo, &[]).is_ok() {
        return Err("selftest: `lint` stayed green after adding `// TODO: ...`".into());
    }
    println!("xtask selftest: lint red on an unowned TODO");

    // REF: docs/design/gates.md §1, negative case 3 (docs).
    repo.write(
        "runtime/action-core/src/selftest_extra.rs",
        "//! Selftest fixture. `cargo xtask docs --check` must reject this.\n",
    )?;
    if docs::run(&repo, &["--check".to_string()]).is_ok() {
        return Err("selftest: `docs --check` stayed green after an unlisted source file".into());
    }
    println!("xtask selftest: docs red on an unlisted source file");

    // REF: docs/design/gates.md §3, Tier-B path classification.
    if !hil::is_tier_b("runtime/action-core/src/capture/v4l2.rs")
        || !hil::is_tier_b("deploy/container/build.sh")
        || hil::is_tier_b("docs/design/gates.md")
        || hil::is_tier_b("tools/xtask/src/arch.rs")
    {
        return Err("selftest: Tier-B path classification is wrong".into());
    }
    println!("xtask selftest: Tier-B path classification holds");

    Ok(())
}

fn insert_after(text: &str, marker: &str, line: &str) -> String {
    let mut out = String::new();
    let mut inserted = false;
    for current in text.lines() {
        out.push_str(current);
        out.push('\n');
        if !inserted && current.trim() == marker {
            out.push_str(line);
            out.push('\n');
            inserted = true;
        }
    }
    if !inserted {
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination)
        .map_err(|error| format!("create {}: {error}", destination.display()))?;
    let entries =
        fs::read_dir(source).map_err(|error| format!("read {}: {error}", source.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read {}: {error}", source.display()))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            ".git" | "target" | "build" | ".idea" | "node_modules"
        ) {
            continue;
        }
        let from = entry.path();
        let to = destination.join(&name);
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|error| format!("copy {}: {error}", from.display()))?;
        }
    }
    Ok(())
}

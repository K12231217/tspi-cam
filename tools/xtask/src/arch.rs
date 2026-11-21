//! H1: cross-crate and intra-crate dependency directions.
//!
//! Two sources of truth are parsed, never duplicated here:
//! - the crate table in `docs/design/interfaces.md` §1;
//! - the machine-readable module table added next to the §1 diagram.
//!
//! The gate only compares declared dependencies. It deliberately does not run
//! `cargo tree`: a scaffold dependency may land before its first use
//! (`Cargo.toml` comment), and a gate that needs the workspace to compile
//! cannot run when the workspace is broken.

use std::collections::{BTreeMap, BTreeSet};

use crate::repo::{files_with_extension, push_error, table_cells, trim_backticks, Repo};

pub fn run(repo: &Repo) -> Result<(), String> {
    let members = repo.members()?;
    let allowed = allowed_crates(repo)?;
    let modules = module_table(repo)?;

    let mut errors = Vec::new();
    let mut known = BTreeSet::new();
    for member in &members {
        known.insert(member.name.clone());
    }

    for member in &members {
        let Some(rules) = allowed.get(&member.name) else {
            push_error(
                &mut errors,
                format!(
                    "workspace member `{}` is missing from the interfaces §1 crate table",
                    member.name
                ),
            );
            continue;
        };
        for (key, package) in &member.deps {
            if !rules.contains(package) {
                push_error(
                    &mut errors,
                    format!(
                        "{} declares `{key}` -> `{package}`, but interfaces §1 does not allow it",
                        member.name
                    ),
                );
            }
        }
    }

    if let Some(contract) = members.iter().find(|m| m.name == "action-contract") {
        if !contract.deps.is_empty() {
            push_error(
                &mut errors,
                "action-contract must stay zero-dependency (interfaces §1)".to_string(),
            );
        }
    }
    if let Some(ipc) = members.iter().find(|m| m.name == "action-ipc") {
        const IPC_ALLOWED: &[&str] = &["serde", "serde_json", "semver"];
        for package in ipc.deps.values() {
            if !IPC_ALLOWED.contains(&package.as_str()) {
                push_error(
                    &mut errors,
                    format!("action-ipc may not depend on `{package}` (interfaces §1)"),
                );
            }
        }
    }
    if let Some(xtask) = members.iter().find(|m| m.name == "xtask") {
        if !xtask.deps.is_empty() {
            push_error(
                &mut errors,
                "xtask must stay dependency-free so it runs on a broken workspace".to_string(),
            );
        }
    }
    for name in allowed.keys() {
        if !known.contains(name) {
            push_error(
                &mut errors,
                format!("interfaces §1 lists `{name}`, but it is not a workspace member"),
            );
        }
    }

    check_modules(repo, &modules, &mut errors)?;

    if errors.is_empty() {
        println!(
            "xtask arch: {} crates and {} internal modules satisfy the declared directions",
            members.len(),
            modules.len()
        );
        Ok(())
    } else {
        let mut message = String::new();
        for error in errors {
            message.push_str(&format!("  - {error}\n"));
        }
        Err(message)
    }
}

fn allowed_crates(repo: &Repo) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    let text = repo.read("docs/design/interfaces.md")?;
    let mut allowed = BTreeMap::new();
    let mut in_crate_table = false;
    for line in text.lines() {
        if line.contains("| crate | 类型 | 拥有 | 允许依赖 |") {
            in_crate_table = true;
            continue;
        }
        if line.contains("内部模块") && line.contains("cargo xtask arch") {
            in_crate_table = false;
        }
        if !in_crate_table {
            continue;
        }
        let Some(cells) = table_cells(line) else {
            continue;
        };
        if cells.len() < 4 {
            continue;
        }
        let raw_name = trim_backticks(&cells[0]);
        if raw_name.is_empty()
            || raw_name == "crate"
            || cells
                .iter()
                .all(|cell| cell.chars().all(|ch| ch == '-' || ch == ':'))
        {
            continue;
        }
        let name = canonical_crate(&raw_name);
        let mut rules = BTreeSet::new();
        let deps = cells[3].trim();
        if !deps.starts_with('无') && !deps.is_empty() {
            for token in deps.split(',') {
                let token = token.split(['（', '(']).next().unwrap_or(token).trim();
                if token.is_empty() {
                    continue;
                }
                rules.insert(canonical_dep(token));
            }
        }
        if allowed.insert(name.clone(), rules).is_some() {
            return Err(format!("interfaces §1 lists `{name}` twice"));
        }
    }
    if allowed.is_empty() {
        return Err("interfaces §1 crate table not found".to_string());
    }
    Ok(allowed)
}

fn canonical_crate(name: &str) -> String {
    let name = name
        .split(['（', '('])
        .next()
        .unwrap_or(name)
        .trim()
        .trim_matches('`');
    match name {
        "uid" => "tspi-cam-ui".to_string(),
        other => other.to_string(),
    }
}

fn canonical_dep(token: &str) -> String {
    match token {
        "ipc" => "action-ipc".to_string(),
        "contract" => "action-contract".to_string(),
        "core" => "action-core".to_string(),
        "config" => "action-config".to_string(),
        "vqf" => "action-vqf".to_string(),
        "uid" => "tspi-cam-ui".to_string(),
        other => other.to_string(),
    }
}

/// `None` means "every module" (`全部` in the table).
type ModuleRules = BTreeMap<String, Option<BTreeSet<String>>>;

fn module_table(repo: &Repo) -> Result<ModuleRules, String> {
    let text = repo.read("docs/design/interfaces.md")?;
    let mut lines = text.lines();
    let mut found = false;
    let mut rules = BTreeMap::new();
    for line in lines.by_ref() {
        if line.contains("内部模块") && line.contains("cargo xtask arch") {
            found = true;
            break;
        }
    }
    if !found {
        return Err("interfaces.md §1 has no `内部模块 ... cargo xtask arch` table".to_string());
    }
    let mut in_table = false;
    let mut header_seen = false;
    for line in lines {
        let Some(cells) = table_cells(line) else {
            if in_table {
                break;
            }
            continue;
        };
        in_table = true;
        if !header_seen {
            header_seen = true;
            continue;
        }
        if cells
            .iter()
            .all(|cell| cell.chars().all(|c| c == '-' || c == ':'))
        {
            continue;
        }
        let module = trim_backticks(&cells[0]);
        if module.is_empty() {
            continue;
        }
        let value = cells.get(1).map(String::as_str).unwrap_or("").trim();
        if value.starts_with("全部") {
            rules.insert(module, None);
        } else if value.starts_with('无') || value.is_empty() {
            rules.insert(module, Some(BTreeSet::new()));
        } else {
            let mut allowed = BTreeSet::new();
            for token in value.split(',') {
                let token = trim_backticks(token);
                if !token.is_empty() {
                    allowed.insert(token);
                }
            }
            rules.insert(module, Some(allowed));
        }
    }
    if rules.is_empty() {
        return Err("interfaces.md §1 module table is empty".to_string());
    }
    Ok(rules)
}

fn check_modules(repo: &Repo, rules: &ModuleRules, errors: &mut Vec<String>) -> Result<(), String> {
    let files = files_with_extension(&repo.path("runtime/action-core/src"), "rs")?;
    let prefix = format!(
        "{}/",
        crate::repo::slash_path(&repo.path("runtime/action-core/src"))
    );
    for file in files {
        let relative = file
            .strip_prefix(&prefix)
            .or_else(|| file.strip_prefix(&prefix.replace("//", "/")))
            .unwrap_or(&file);
        let first = relative.split('/').next().unwrap_or(relative);
        if first == "lib.rs" || first == "mod.rs" {
            continue;
        }
        let module = first.strip_suffix(".rs").unwrap_or(first).to_string();
        let Some(rule) = rules.get(&module) else {
            push_error(
                errors,
                format!("module `{module}` is missing from the interfaces §1 module table"),
            );
            continue;
        };
        let source = repo.read(&file)?;
        for (line_number, line) in source.lines().enumerate() {
            let code = line.split("//").next().unwrap_or(line);
            let mut rest = code;
            while let Some(index) = rest.find("crate::") {
                rest = &rest[index + "crate::".len()..];
                let target: String = rest
                    .chars()
                    .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                    .collect();
                if target.is_empty() || target == module || target == "self" || target == "super" {
                    continue;
                }
                if !rules.contains_key(&target) {
                    push_error(
                        errors,
                        format!(
                            "{file}:{}: `crate::{target}` is not a module in the §1 table",
                            line_number + 1
                        ),
                    );
                    continue;
                }
                if let Some(allowed) = rule {
                    if !allowed.contains(&target) {
                        push_error(
                            errors,
                            format!(
                                "{file}:{}: `{module}` may not use `crate::{target}` (interfaces §1)",
                                line_number + 1
                            ),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

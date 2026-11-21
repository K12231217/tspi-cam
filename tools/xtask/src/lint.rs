//! H2/H5: TODO ownership and comment discipline.
//!
//! Two modes:
//! - default: whole-repo structural checks (`TODO(owner, trigger):`, no history
//!   comments). These must be green before a branch is proposed.
//! - `--base REF`: additionally checks **added** Rust comments. Doc comments and
//!   the evidence prefixes (`SAFETY`, `ERRATA`, `REF`, `TODO`, `FIXME`) are the
//!   only allowed forms; a new explanatory `//` needs a contract or errata
//!   reference instead of prose.

use std::collections::BTreeMap;
use std::process::Command;

use crate::repo::{files_with_extension, slash_path, Repo};

const MARKERS: &[&str] = &["TODO", "FIXME"];
const HISTORY: &[&str] = &[
    "previously",
    "used to ",
    "formerly",
    "old code",
    "原来的",
    "以前",
    "之前是",
    "不要这样",
    "workaround",
    "临时",
];

pub fn run(repo: &Repo, args: &[String]) -> Result<(), String> {
    let mut base = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--base" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err("lint: --base needs a ref".to_string());
                };
                base = Some(value.clone());
            }
            other => return Err(format!("lint: unknown option `{other}`")),
        }
        index += 1;
    }

    let mut errors = Vec::new();
    let files = rust_files(repo)?;
    for (relative, absolute) in &files {
        let text = repo.read(absolute)?;
        check_text(relative, &text, &mut errors);
    }
    if let Some(base) = base {
        check_added_comments(repo, &base, &mut errors)?;
    }

    if errors.is_empty() {
        println!(
            "xtask lint: {} Rust files respect TODO ownership and comment rules",
            files.len()
        );
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

fn rust_files(repo: &Repo) -> Result<BTreeMap<String, String>, String> {
    let root_prefix = format!("{}/", slash_path(repo.root()));
    let mut files = BTreeMap::new();
    for member in repo.members()? {
        // REF: docs/design/interfaces.md §1 vendors VQF verbatim.
        if member.name == "action-vqf" {
            continue;
        }
        let dir = repo.path(&member.dir);
        for absolute in files_with_extension(&dir, "rs")? {
            let relative = absolute
                .strip_prefix(&root_prefix)
                .map(str::to_string)
                .unwrap_or_else(|| absolute.clone());
            files.insert(relative, absolute);
        }
    }
    Ok(files)
}

fn check_text(relative: &str, text: &str, errors: &mut Vec<String>) {
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        if let Some(comment) = comment_part(line) {
            check_todo(relative, number, comment, errors);
            check_history(relative, number, comment, errors);
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("/*") {
            let comment = trimmed;
            if !(comment.starts_with("/* REF:")
                || comment.starts_with("/* ERRATA:")
                || comment.starts_with("/* SAFETY:"))
            {
                errors.push(format!(
                    "{relative}:{number}: block comments must start with `/* REF:`, \
                     `/* ERRATA:` or `/* SAFETY:`"
                ));
            }
        }
    }
}

fn comment_part(line: &str) -> Option<&str> {
    let mut in_string = false;
    let mut escaped = false;
    let mut chars = line.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
        } else if ch == '/' && matches!(chars.peek(), Some((_, '/'))) {
            return Some(&line[index..]);
        }
    }
    None
}

fn check_todo(relative: &str, number: usize, comment: &str, errors: &mut Vec<String>) {
    let trimmed = comment.trim_start();
    if trimmed.starts_with("///") || trimmed.starts_with("//!") {
        return;
    }
    for marker in MARKERS {
        let Some(position) = comment.find(marker) else {
            continue;
        };
        let rest = &comment[position + marker.len()..];
        let rest = rest.trim_start();
        if !(rest.starts_with('(') || rest.starts_with(':')) {
            continue;
        }
        if !rest.starts_with('(') {
            errors.push(format!(
                "{relative}:{number}: `{marker}` must be `{marker}(owner, trigger): ...`"
            ));
            continue;
        }
        let Some(close) = rest.find(')') else {
            errors.push(format!(
                "{relative}:{number}: `{marker}(` has no closing `)`"
            ));
            continue;
        };
        let inner = &rest[1..close];
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() < 2 || parts.iter().any(|part| part.trim().is_empty()) {
            errors.push(format!(
                "{relative}:{number}: `{marker}({inner})` needs a non-empty owner and trigger"
            ));
            continue;
        }
        if !rest[close + 1..].trim_start().starts_with(':') {
            errors.push(format!(
                "{relative}:{number}: `{marker}(owner, trigger)` must be followed by `:`"
            ));
        }
    }
}

fn check_history(relative: &str, number: usize, comment: &str, errors: &mut Vec<String>) {
    let trimmed = comment.trim_start();
    if trimmed.starts_with("///") || trimmed.starts_with("//!") {
        return;
    }
    if trimmed.contains("SAFETY:") || trimmed.contains("ERRATA:") || trimmed.contains("REF:") {
        return;
    }
    let lower = comment.to_lowercase();
    for pattern in HISTORY {
        if lower.contains(pattern) {
            errors.push(format!(
                "{relative}:{number}: history/justification comment (`{pattern}`); \
                 use `// ERRATA:` or `// REF:` if it encodes a constraint"
            ));
            return;
        }
    }
}

fn check_added_comments(repo: &Repo, base: &str, errors: &mut Vec<String>) -> Result<(), String> {
    let output = Command::new("git")
        .current_dir(repo.root())
        .args(["diff", "--no-color", "-U0", base, "--"])
        .output()
        .map_err(|error| format!("lint: cannot run git diff: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "lint: `git diff {base}` failed; fetch the base ref first"
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut file = String::new();
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            file = path.to_string();
            continue;
        }
        if line.starts_with("+++ ") || line.starts_with("--- ") || line.starts_with("@@") {
            continue;
        }
        if !line.starts_with('+') || line.starts_with("+++") {
            continue;
        }
        if !file.ends_with(".rs") || file.contains("/action-vqf/") {
            continue;
        }
        let content = &line[1..];
        let trimmed = content.trim_start();
        if !trimmed.starts_with("//") {
            continue;
        }
        if allowed_comment(trimmed) {
            continue;
        }
        errors.push(format!(
            "{file}: new comment is not one of `///`, `//!`, `// SAFETY:`, \
             `// ERRATA:`, `// REF:`, `// TODO(owner, trigger):`: {trimmed}"
        ));
    }

    let untracked = Command::new("git")
        .current_dir(repo.root())
        .args(["ls-files", "--others", "--exclude-standard"])
        .output()
        .map_err(|error| format!("lint: cannot list untracked files: {error}"))?;
    for path in String::from_utf8_lossy(&untracked.stdout).lines() {
        if !path.ends_with(".rs") || path.contains("/action-vqf/") {
            continue;
        }
        let text = repo.read(path)?;
        for (index, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") && !allowed_comment(trimmed) {
                errors.push(format!(
                    "{path}:{}: new comment is not one of the allowed forms: {trimmed}",
                    index + 1
                ));
            }
        }
    }
    Ok(())
}

fn allowed_comment(comment: &str) -> bool {
    comment.starts_with("///")
        || comment.starts_with("//!")
        || comment.starts_with("// SAFETY:")
        || comment.starts_with("// ERRATA:")
        || comment.starts_with("// REF:")
        || comment.starts_with("// TODO(")
        || comment.starts_with("// FIXME(")
        || comment.trim() == "//"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_owned_todo() {
        let mut errors = Vec::new();
        check_todo(
            "x.rs",
            1,
            "// TODO(qiyuan, M1 step 2): implement",
            &mut errors,
        );
        assert!(errors.is_empty());
    }

    #[test]
    fn rejects_unowned_todo() {
        let mut errors = Vec::new();
        check_todo("x.rs", 1, "// TODO: later", &mut errors);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn rejects_history_comment() {
        let mut errors = Vec::new();
        check_history("x.rs", 1, "// previously this was a hack", &mut errors);
        assert_eq!(errors.len(), 1);
    }
}

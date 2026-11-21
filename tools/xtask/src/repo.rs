//! Repository discovery and the minimal manifest reader shared by the gates.
//!
//! The workspace deliberately keeps `xtask` dependency-free: the gates must run
//! while the crates under test do not compile. That is why this file parses the
//! few TOML constructs the manifests actually use instead of pulling `toml` in.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Repo {
    root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Member {
    pub name: String,
    pub dir: String,
    pub deps: BTreeMap<String, String>,
}

impl Repo {
    pub fn open(root: Option<PathBuf>) -> Result<Self, String> {
        let start = match root {
            Some(path) => path,
            None => std::env::current_dir().map_err(|error| format!("cwd: {error}"))?,
        };
        let start = start.canonicalize().unwrap_or(start);
        for ancestor in start.ancestors() {
            let manifest = ancestor.join("Cargo.toml");
            if manifest.is_file() {
                let text = fs::read_to_string(&manifest)
                    .map_err(|error| format!("read {}: {error}", manifest.display()))?;
                if text.contains("[workspace]") {
                    return Ok(Self {
                        root: ancestor.to_path_buf(),
                    });
                }
            }
        }
        Err(format!("no workspace Cargo.toml above {}", start.display()))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    pub fn read(&self, relative: &str) -> Result<String, String> {
        let path = Path::new(relative);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        fs::read_to_string(&path).map_err(|error| format!("read {}: {error}", path.display()))
    }

    pub fn write(&self, relative: &str, content: &str) -> Result<(), String> {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("mkdir {}: {error}", parent.display()))?;
        }
        fs::write(&path, content).map_err(|error| format!("write {}: {error}", path.display()))
    }

    /// Workspace members in a stable order: `[workspace].members` order, but
    /// sorted by package name so generated output does not depend on line order.
    pub fn members(&self) -> Result<Vec<Member>, String> {
        let manifest = self.read("Cargo.toml")?;
        let member_dirs = parse_workspace_members(&manifest)?;
        let mut members = Vec::new();
        for dir in member_dirs {
            let relative = format!("{dir}/Cargo.toml").replace("//", "/");
            let text = self.read(&relative)?;
            let parsed = parse_manifest(&text).map_err(|error| format!("{relative}: {error}"))?;
            let name = parsed
                .name
                .ok_or_else(|| format!("{relative}: missing [package] name"))?;
            members.push(Member {
                name,
                dir,
                deps: parsed.deps,
            });
        }
        members.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(members)
    }
}

#[derive(Debug, Default)]
struct ParsedManifest {
    name: Option<String>,
    deps: BTreeMap<String, String>,
}

fn parse_workspace_members(text: &str) -> Result<Vec<String>, String> {
    let start = text
        .find("members")
        .ok_or_else(|| "Cargo.toml has no [workspace].members".to_string())?;
    let rest = &text[start..];
    let open = rest
        .find('[')
        .ok_or_else(|| "members: missing `[`".to_string())?;
    let close = rest[open..]
        .find(']')
        .ok_or_else(|| "members: missing `]`".to_string())?;
    let list = &rest[open + 1..open + close];
    let mut members = Vec::new();
    for item in list.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        members.push(unquote(item));
    }
    if members.is_empty() {
        return Err("workspace has no members".to_string());
    }
    Ok(members)
}

fn parse_manifest(text: &str) -> Result<ParsedManifest, String> {
    let mut parsed = ParsedManifest::default();
    let mut section = String::new();
    for raw in text.lines() {
        let line = strip_comment(raw);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            if let Some(rest) = section.strip_prefix("dependencies.") {
                let key = unquote(rest.trim());
                parsed.deps.insert(key.clone(), key);
                section = "dependencies-table".to_string();
            }
            continue;
        }
        let Some((key, value)) = split_assignment(line) else {
            continue;
        };
        match section.as_str() {
            "package" if key == "name" => parsed.name = Some(unquote(value)),
            "dependencies" | "dev-dependencies" | "build-dependencies" => {
                let key = key.split('.').next().unwrap_or(key).trim();
                let key = unquote(key);
                let package = inline_package(value).unwrap_or_else(|| key.clone());
                parsed.deps.insert(key, package);
            }
            _ => {}
        }
    }
    Ok(parsed)
}

fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..index],
            _ => {}
        }
    }
    line
}

fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            '=' if !quoted => {
                let key = line[..index].trim();
                let value = line[index + 1..].trim();
                if key.is_empty() || value.is_empty() {
                    return None;
                }
                return Some((key, value));
            }
            _ => {}
        }
    }
    None
}

fn inline_package(value: &str) -> Option<String> {
    let index = value.find("package")?;
    let rest = value[index + "package".len()..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    Some(unquote(rest.split(',').next().unwrap_or(rest).trim()))
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    let value = value.strip_prefix('"').unwrap_or(value);
    let value = value.strip_suffix('"').unwrap_or(value);
    value.to_string()
}

/// Render a path with `/`, independent of the host separator.
pub fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Sorted relative paths of files below `dir` whose extension matches.
pub fn files_with_extension(dir: &Path, extension: &str) -> Result<Vec<String>, String> {
    let mut files = Vec::new();
    walk(dir, &mut files)?;
    let mut result: Vec<String> = files
        .into_iter()
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some(extension))
        .map(|path| slash_path(&path))
        .collect();
    result.sort();
    Ok(result)
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(dir).map_err(|error| format!("read {}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read {}: {error}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            walk(&path, files)?;
        } else if path.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

/// A small Markdown table row splitter shared by the docs and architecture gates.
pub fn table_cells(line: &str) -> Option<Vec<String>> {
    let line = line.trim();
    if !line.starts_with('|') {
        return None;
    }
    let inner = line.trim_start_matches('|').trim_end_matches('|');
    Some(
        inner
            .split('|')
            .map(|cell| cell.trim().to_string())
            .collect(),
    )
}

pub fn trim_backticks(value: &str) -> String {
    value.trim().trim_matches('`').trim().to_string()
}

/// Append an error, preserving the first failure order.
pub fn push_error(errors: &mut Vec<String>, message: impl Into<String>) {
    errors.push(message.into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_workspace_members() {
        let text = "[workspace]\nmembers = [\n  \"runtime/actiond\",\n  \"tools/xtask\",\n]\n";
        assert_eq!(
            parse_workspace_members(text).unwrap(),
            vec!["runtime/actiond", "tools/xtask"]
        );
    }

    #[test]
    fn parses_aliased_dependency() {
        let text = "[package]\nname = \"x\"\n\n[dependencies]\nvqf_rs = { package = \"action-vqf\", path = \"../action-vqf\" }\nserde.workspace = true\n";
        let parsed = parse_manifest(text).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("x"));
        assert_eq!(
            parsed.deps.get("vqf_rs").map(String::as_str),
            Some("action-vqf")
        );
        assert_eq!(parsed.deps.get("serde").map(String::as_str), Some("serde"));
    }

    #[test]
    fn parses_dependency_table() {
        let text = "[dependencies.libm]\nversion = \"0.2\"\noptional = true\n";
        let parsed = parse_manifest(text).unwrap();
        assert_eq!(parsed.deps.get("libm").map(String::as_str), Some("libm"));
    }
}

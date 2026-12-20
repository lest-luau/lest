//! `--changed <git-ref>` selection: run only the specs affected by files that
//! changed since a git ref.
//!
//! `git diff --name-only <ref>` plus `git ls-files --others` gives the changed
//! paths (relative to the repo top-level); those are canonicalized and fed
//! through the require [`DependencyGraph`] so every spec transitively depending
//! on a changed file re-runs. The graph work is shared with watch mode.
//!
//! Nothing guarantees the project lest is pointed at is a git repository — or
//! that git is installed at all — so every invocation is guarded into a clear
//! tool error naming the flag; the selection logic itself is pure and
//! unit-tested.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use crate::resolve::{DependencyGraph, VirtualDataModel, cache_key_path};

use crate::error::ToolError;

/// The set of changed files since `git_ref`, as canonical cache-key paths.
pub fn changed_paths(root: &Path, git_ref: &str) -> Result<HashSet<PathBuf>, ToolError> {
    if git_ref.is_empty() || git_ref.starts_with('-') {
        return Err(ToolError::new(format!(
            "invalid `--changed` git ref \"{git_ref}\" — must not be empty or start with '-'"
        )));
    }
    let toplevel = git_toplevel(root)?;
    let _ = run_git(
        root,
        &["rev-parse", "--verify", "--end-of-options", git_ref],
    )?;
    let tracked = run_git_bytes(
        root,
        &["diff", "--name-only", "--no-renames", "-z", git_ref, "--"],
    )?;
    let untracked = run_git_bytes(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--full-name",
            "-z",
        ],
    )?;
    let mut changed = parse_changed_nul(&toplevel, &tracked);
    changed.extend(parse_changed_nul(&toplevel, &untracked));
    Ok(changed)
}

/// Every spec (from `specs`) transitively affected by `changed`, as canonical
/// cache-key paths — the same paths [`DependencyGraph`] produces, so a caller
/// filtering discovered specs must match via [`cache_key_path`].
#[cfg(test)]
pub fn affected_specs<I, P>(root: &Path, specs: I, changed: &HashSet<PathBuf>) -> HashSet<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    affected_specs_with_place(root, specs, changed, None)
}

/// Like [`affected_specs`], with an optional Rojo project mapping so
/// `@game/...` requires (and aliases targeting `@game/...`) are traced.
pub fn affected_specs_with_place<I, P>(
    root: &Path,
    specs: I,
    changed: &HashSet<PathBuf>,
    place: Option<Arc<VirtualDataModel>>,
) -> HashSet<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let graph = DependencyGraph::build_with_place(root, specs, place);
    graph.affected_specs(changed)
}

#[cfg(test)]
fn parse_changed(toplevel: &Path, output: &str) -> HashSet<PathBuf> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| cache_key_path(&toplevel.join(line)))
        .collect()
}

fn parse_changed_nul(toplevel: &Path, output: &[u8]) -> HashSet<PathBuf> {
    output
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                let rel = std::ffi::OsStr::from_bytes(entry);
                cache_key_path(&toplevel.join(rel))
            }
            #[cfg(not(unix))]
            {
                let rel = String::from_utf8_lossy(entry);
                cache_key_path(&toplevel.join(rel.as_ref()))
            }
        })
        .collect()
}

fn git_toplevel(root: &Path) -> Result<PathBuf, ToolError> {
    let out = run_git(root, &["rev-parse", "--show-toplevel"])?;
    let line = out.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return Err(ToolError::new(
            "`--changed` needs a git repository, but git reported no top-level directory",
        ));
    }
    Ok(PathBuf::from(line))
}

fn run_git(root: &Path, args: &[&str]) -> Result<String, ToolError> {
    let bytes = run_git_bytes(root, args)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_git_bytes(root: &Path, args: &[&str]) -> Result<Vec<u8>, ToolError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("-c")
        .arg("core.quotePath=false")
        .args(args)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ToolError::new(
                    "`--changed` needs git on PATH, but git was not found — install git or drop \
                     the flag",
                )
            } else {
                ToolError::new(format!("cannot run git: {e}"))
            }
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(ToolError::new(format!(
            "`git {}` failed{} — `--changed` needs a git repository with a valid ref",
            args.join(" "),
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        )));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn parse_changed_joins_and_canonicalizes() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path();
        fs::create_dir_all(top.join("src")).unwrap();
        let file = top.join("src/math.luau");
        fs::write(&file, "return 1").unwrap();

        let changed = parse_changed(top, "src/math.luau\n\n  \n");
        assert_eq!(changed.len(), 1);
        // Matches the identity a DependencyGraph node would carry.
        assert!(changed.contains(&cache_key_path(&file)));
    }

    /// With `core.quotePath=false` git emits raw UTF-8, so a non-ASCII path
    /// arrives as itself. The bug this pins is the other spelling: the C-quoted
    /// `"src/caf\303\251.luau"` was joined literally, quotes included, and
    /// matched nothing.
    #[test]
    fn parse_changed_keeps_non_ascii_paths_intact() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path();
        fs::create_dir_all(top.join("src")).unwrap();
        let file = top.join("src/café.luau");
        fs::write(&file, "return 1").unwrap();

        let changed = parse_changed(top, "src/café.luau\n");
        assert_eq!(changed.len(), 1);
        assert!(changed.contains(&cache_key_path(&file)));
    }

    #[test]
    fn affected_specs_follows_require_edges() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let module = root.join("src/math.luau");
        let spec = root.join("src/math.spec.luau");
        fs::write(&module, "return { add = function(a, b) return a + b end }").unwrap();
        fs::write(&spec, "local m = require('./math')\nreturn nil").unwrap();

        let mut changed = HashSet::new();
        changed.insert(cache_key_path(&module));
        let affected = affected_specs(root, [spec.clone()], &changed);
        assert!(affected.contains(&cache_key_path(&spec)));

        // A change to an unrelated file affects nothing.
        let unrelated = root.join("src/other.luau");
        fs::write(&unrelated, "return 0").unwrap();
        let mut changed = HashSet::new();
        changed.insert(cache_key_path(&unrelated));
        assert!(affected_specs(root, [spec], &changed).is_empty());
    }
}

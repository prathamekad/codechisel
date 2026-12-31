use crate::config::IgnoreMatcher;
use crate::error::{ChiselError, Result};
use crate::model::{Language, ScanScope, TargetFile};
use ignore::WalkBuilder;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    "venv",
    "vendor",
    ".next",
    ".nuxt",
    "coverage",
];

pub fn discover_targets(root: &Path, scope: &ScanScope) -> Result<(String, Vec<TargetFile>)> {
    discover_targets_with_ignore(root, scope, &IgnoreMatcher::default())
}

/// Same as [`discover_targets`], minus every path `ignore` matches, in every scope.
pub fn discover_targets_with_ignore(
    root: &Path,
    scope: &ScanScope,
    ignore: &IgnoreMatcher,
) -> Result<(String, Vec<TargetFile>)> {
    let canonical_root =
        fs::canonicalize(root).map_err(|_| ChiselError::PathNotFound(root.to_path_buf()))?;

    match scope {
        ScanScope::GitDiff { base } => {
            let label = match base {
                Some(b) => format!("git-diff:{b}"),
                None => "git-diff:working-tree".to_string(),
            };
            let targets = discover_git_diff_targets(&canonical_root, base.as_deref(), ignore)?;
            Ok((label, targets))
        }
        ScanScope::Paths(paths) => {
            let targets = discover_explicit_paths(&canonical_root, paths, ignore)?;
            Ok(("paths".to_string(), targets))
        }
        ScanScope::All => {
            let targets = walk_directory_with_ignore(&canonical_root, &canonical_root, ignore)?;
            Ok(("all".to_string(), targets))
        }
    }
}

fn read_only_git(root: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(root)
        // `git diff` can still refresh stat-only changes with optional locks disabled.
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.autoRefreshIndex=false",
        ]);
    git
}

pub fn git_worktree_root(dir: &Path) -> Option<PathBuf> {
    let out = read_only_git(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8(out.stdout).ok()?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    fs::canonicalize(&path).ok().or(Some(path))
}

fn discover_git_diff_targets(
    root: &Path,
    base: Option<&str>,
    ignore: &IgnoreMatcher,
) -> Result<Vec<TargetFile>> {
    let check = read_only_git(root)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map_err(|e| ChiselError::GitFailed(e.to_string()))?;

    if !check.status.success() || check.stdout.trim_ascii() != b"true" {
        return Err(ChiselError::NotAGitRepo(root.to_path_buf()));
    }

    let mut line_map: BTreeMap<String, Option<BTreeSet<usize>>> = BTreeMap::new();

    if let Some(base_ref) = base {
        let base_sha = resolve_safe_git_commit(root, base_ref)?;
        // Diff the working tree directly against the merge-base (falling back to base_sha
        // if HEAD is unborn or disjoint) so line numbers match the exact working-tree files
        // and include committed, staged, and unstaged edits without drift.
        let compare_ref = resolve_merge_base(root, &base_sha).unwrap_or(base_sha);
        let diff_out = run_git_diff_against(root, &compare_ref)?;
        parse_unified_diff_lines(&diff_out, &mut line_map);
    } else if has_head_commit(root) {
        // Diff working tree directly against HEAD: captures both staged and unstaged
        // changes with exact working-tree line numbers.
        let diff_out = run_git_diff_against(root, "HEAD")?;
        parse_unified_diff_lines(&diff_out, &mut line_map);
    } else {
        // Unborn HEAD (brand-new git repo before first commit): every staged file is new.
        for rel in list_git_files_nul(root, &["ls-files", "-z", "--cached", "--", "."])? {
            line_map.insert(rel, None);
        }
    }

    // Always include untracked non-ignored files inside `root` (both with and without --base).
    for rel in list_git_files_nul(
        root,
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ],
    )? {
        line_map.insert(rel, None);
    }

    let mut targets = Vec::new();
    for (rel, changed_lines) in line_map {
        if ignore.is_ignored(&rel) {
            continue;
        }
        let candidate = root.join(&rel);
        if !candidate.is_file() {
            continue;
        }
        let Ok(abs_path) = fs::canonicalize(&candidate) else {
            continue;
        };
        if !abs_path.starts_with(root) {
            continue;
        }
        if let Some(language) = Language::from_path(&abs_path) {
            targets.push(TargetFile {
                abs_path,
                rel_path: rel,
                language,
                changed_lines,
            });
        }
    }
    Ok(targets)
}

/// Validates a user-supplied git ref safely using `--end-of-options`, preventing
/// flag/option injection such as `--base=--output=victim`.
fn resolve_safe_git_commit(root: &Path, base_ref: &str) -> Result<String> {
    let trimmed = base_ref.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains('\0')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return Err(ChiselError::InvalidArgument(format!(
            "invalid git base ref: `{base_ref}`"
        )));
    }

    let spec = format!("{trimmed}^{{commit}}");
    let out = read_only_git(root)
        .args(["rev-parse", "--verify", "--end-of-options", &spec])
        .output()
        .map_err(|e| ChiselError::GitFailed(e.to_string()))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(ChiselError::InvalidArgument(format!(
            "could not resolve git base ref `{base_ref}`: {stderr}"
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn has_head_commit(root: &Path) -> bool {
    read_only_git(root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn resolve_merge_base(root: &Path, base_sha: &str) -> Option<String> {
    let out = read_only_git(root)
        .args(["merge-base", base_sha, "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() { None } else { Some(sha) }
}

fn run_git_diff_against(root: &Path, commit_ref: &str) -> Result<String> {
    let out = read_only_git(root)
        .args([
            "-c",
            "core.quotepath=false",
            "diff",
            "--unified=0",
            "--inter-hunk-context=0",
            "--diff-filter=ACMR",
            "--no-ext-diff",
            "--no-textconv",
            "--text",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--relative",
            commit_ref,
            "--",
            ".",
        ])
        .output()
        .map_err(|e| ChiselError::GitFailed(e.to_string()))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(ChiselError::GitFailed(format!("git diff failed: {stderr}")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn list_git_files_nul(root: &Path, args: &[&str]) -> Result<Vec<String>> {
    let mut full_args = vec!["-c", "core.quotepath=false"];
    full_args.extend_from_slice(args);
    let out = read_only_git(root)
        .args(&full_args)
        .output()
        .map_err(|e| ChiselError::GitFailed(e.to_string()))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(ChiselError::GitFailed(format!(
            "git {} failed: {stderr}",
            args.join(" ")
        )));
    }

    let mut files = Vec::new();
    for entry in out.stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(entry);
        let rel = normalize_rel_path(s.trim_start_matches("./"));
        if !rel.is_empty() {
            files.push(rel);
        }
    }
    Ok(files)
}

fn parse_unified_diff_lines(diff: &str, out: &mut BTreeMap<String, Option<BTreeSet<usize>>>) {
    let mut current_file: Option<String> = None;

    for raw_line in diff.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let cleaned = normalize_rel_path(rest.trim_end_matches('\t').trim_start_matches("./"));
            current_file = Some(cleaned.clone());
            out.entry(cleaned).or_insert_with(|| Some(BTreeSet::new()));
            continue;
        }
        if line.starts_with("+++ /dev/null") {
            current_file = None;
            continue;
        }
        if line.starts_with("@@ ")
            && let Some(ref file) = current_file
            && let Some((start, count)) = parse_hunk_new_range(line)
            && let Some(Some(set)) = out.get_mut(file)
        {
            for line_no in start..start.saturating_add(count) {
                set.insert(line_no);
            }
        }
    }
}

fn parse_hunk_new_range(header: &str) -> Option<(usize, usize)> {
    // Format: @@ -old_start[,old_count] +new_start[,new_count] @@
    let plus_pos = header.find('+')?;
    let after_plus = &header[plus_pos + 1..];
    let range_token = after_plus.split_whitespace().next()?;
    let mut parts = range_token.split(',');
    let start: usize = parts.next()?.parse().ok()?;
    let count: usize = match parts.next() {
        Some(c) => c.parse().ok()?,
        None => 1,
    };
    Some((start, count))
}

fn discover_explicit_paths(
    canonical_root: &Path,
    paths: &[PathBuf],
    ignore: &IgnoreMatcher,
) -> Result<Vec<TargetFile>> {
    let mut seen = BTreeSet::new();
    let mut targets = Vec::new();

    for raw in paths {
        let candidate = if raw.is_absolute() {
            raw.clone()
        } else {
            canonical_root.join(raw)
        };
        if !candidate.exists() {
            return Err(ChiselError::PathNotFound(candidate));
        }

        let canonical_target = fs::canonicalize(&candidate)
            .map_err(|_| ChiselError::PathNotFound(candidate.clone()))?;

        // Enforce strict root boundary confinement so `../outside.js` or escaping symlinks fail.
        if !canonical_target.starts_with(canonical_root) {
            return Err(ChiselError::PathOutsideRoot {
                path: raw.clone(),
                root: canonical_root.to_path_buf(),
            });
        }

        if canonical_target.is_file() {
            if let Some(language) = Language::from_path(&canonical_target) {
                let rel = make_rel_path(canonical_root, &canonical_target);
                if !ignore.is_ignored(&rel) && seen.insert(rel.clone()) {
                    targets.push(TargetFile {
                        abs_path: canonical_target,
                        rel_path: rel,
                        language,
                        changed_lines: None,
                    });
                }
            }
        } else if canonical_target.is_dir() {
            for target in walk_directory_with_ignore(canonical_root, &canonical_target, ignore)? {
                if seen.insert(target.rel_path.clone()) {
                    targets.push(target);
                }
            }
        }
    }

    targets.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(targets)
}

pub fn walk_directory(canonical_root: &Path, start: &Path) -> Result<Vec<TargetFile>> {
    walk_directory_with_ignore(canonical_root, start, &IgnoreMatcher::default())
}

pub fn walk_directory_with_ignore(
    canonical_root: &Path,
    start: &Path,
    ignore: &IgnoreMatcher,
) -> Result<Vec<TargetFile>> {
    walk_files_with_ignore(canonical_root, start, ignore, Language::from_path)
}

/// [`walk_directory_with_ignore`] that keeps every file `language_for` maps to a language.
pub(crate) fn walk_files_with_ignore(
    canonical_root: &Path,
    start: &Path,
    ignore: &IgnoreMatcher,
    language_for: impl Fn(&Path) -> Option<Language>,
) -> Result<Vec<TargetFile>> {
    let prune_root = canonical_root.to_path_buf();
    let prune = ignore.clone();
    let mut builder = WalkBuilder::new(start);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(move |entry| {
            if !entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return true;
            }
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| IGNORED_DIRS.contains(&name))
            {
                return false;
            }
            // Pruning ignored directories skips their contents without walking them.
            prune.is_empty() || !prune.is_ignored(&make_rel_path(&prune_root, entry.path()))
        });

    let mut targets = Vec::new();
    for entry in builder.build().flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(abs) = fs::canonicalize(entry.path()) else {
            continue;
        };
        if !abs.starts_with(canonical_root) {
            continue;
        }
        if let Some(language) = language_for(&abs) {
            let rel = make_rel_path(canonical_root, &abs);
            if ignore.is_ignored(&rel) {
                continue;
            }
            targets.push(TargetFile {
                abs_path: abs,
                rel_path: rel,
                language,
                changed_lines: None,
            });
        }
    }

    targets.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(targets)
}

pub fn make_rel_path(root: &Path, abs: &Path) -> String {
    let rel = abs.strip_prefix(root).unwrap_or(abs);
    normalize_rel_path(rel.to_string_lossy().trim_start_matches("./"))
}

pub fn normalize_rel_path(raw: &str) -> String {
    raw.replace('\\', "/").trim_start_matches("./").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hunk_ranges() {
        assert_eq!(
            parse_hunk_new_range("@@ -10,0 +12,4 @@ fn foo()"),
            Some((12, 4))
        );
        assert_eq!(parse_hunk_new_range("@@ -3 +7 @@"), Some((7, 1)));
        assert_eq!(parse_hunk_new_range("@@ -5,2 +9,0 @@"), Some((9, 0)));
    }

    #[test]
    fn extracts_lines_from_unified_diff() {
        let diff = "\
diff --git a/src/app.ts b/src/app.ts
--- a/src/app.ts
+++ b/src/app.ts
@@ -1,0 +2,3 @@
+const a = 1;
+const b = 2;
+const c = 3;
";
        let mut map = BTreeMap::new();
        parse_unified_diff_lines(diff, &mut map);
        let lines = map.get("src/app.ts").and_then(|o| o.as_ref()).unwrap();
        assert!(lines.contains(&2));
        assert!(lines.contains(&3));
        assert!(lines.contains(&4));
        assert!(!lines.contains(&5));
    }
}

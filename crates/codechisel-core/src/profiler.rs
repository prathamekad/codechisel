use crate::config::{IgnoreMatcher, ProfileConfig};
use crate::diff::{walk_directory_with_ignore, walk_files_with_ignore};
use crate::error::{ChiselError, Result};
use crate::lang::{CommentSyntax, adapter_for, extract_public_exports, parse_file};
use crate::model::{Language, LanguageFamily, RepoConventions, TargetFile, UtilitySymbol};
use crate::rules::{HeaderMacros, normalize_symbol_name};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use tree_sitter::Node;

const MAX_PROFILE_FILES: usize = 400;

/// Path words that mark a module as a shared utility when `[profile] utility_dirs` is unset.
pub const DEFAULT_UTILITY_DIRS: &[&str] =
    &["util", "utils", "helper", "helpers", "common", "shared"];

/// Entry points, lifecycle hooks, and CRUD verbs that say nothing about what a helper does, so
/// two functions sharing one are not duplicates. Compared without word separators, which also
/// covers `hashCode` and `isEmpty`.
const GENERIC_NAMES: &[&str] = &[
    "main",
    "init",
    "setup",
    "teardown",
    "run",
    "handler",
    "index",
    "render",
    "get",
    "post",
    "put",
    "patch",
    "delete",
    "head",
    "options",
    "clear",
    "load",
    "save",
    "build",
    "parse",
    "encode",
    "decode",
    "update",
    "search",
    "select",
    "next",
    "reset",
    "close",
    "start",
    "stop",
    "open",
    "read",
    "write",
    "copy",
    "clone",
    "create",
    "remove",
    "insert",
    "apply",
    "fetch",
    "send",
    "publish",
    "dispatch",
    "install",
    "register",
    "lookup",
    "extract",
    "consume",
    "record",
    "snapshot",
    "forget",
    "equals",
    "hashcode",
    "tostring",
    "compareto",
    "dispose",
    "destroy",
    "flush",
    "sync",
    "ping",
    "poll",
    "push",
    "pop",
    "peek",
    "contains",
    "size",
    "count",
    "length",
    "empty",
    "isempty",
];

/// Profiles repository coding conventions and indexes existing exported utility
/// functions so AI agents can match the repo's real human style and avoid reinventing helpers.
pub fn profile_repository(root: &Path) -> Result<RepoConventions> {
    let utility_dirs = ProfileConfig::default().utility_dirs;
    profile_repository_with(root, &IgnoreMatcher::default(), &utility_dirs)
}

pub fn profile_repository_with(
    root: &Path,
    ignore: &IgnoreMatcher,
    utility_dirs: &[String],
) -> Result<RepoConventions> {
    let canonical_root =
        fs::canonicalize(root).map_err(|_| ChiselError::PathNotFound(root.to_path_buf()))?;
    let files = walk_directory_with_ignore(&canonical_root, &canonical_root, ignore)?;
    let mut files_sampled = 0usize;
    let mut total_comment_lines = 0usize;
    let mut total_code_lines = 0usize;
    let mut total_fn_lines = 0usize;
    let mut total_fns = 0usize;

    let mut js_stmts_with_semi = 0usize;
    let mut js_stmts_total = 0usize;
    let mut single_quotes = 0usize;
    let mut double_quotes = 0usize;

    for target in files.iter().take(MAX_PROFILE_FILES) {
        let Ok(source) = fs::read_to_string(&target.abs_path) else {
            continue;
        };
        let Ok((language, parsed)) = parse_file(&target.rel_path, &source, target.language) else {
            continue;
        };
        if parsed.parse_errors > 0 {
            continue;
        }
        files_sampled += 1;
        let adapter = adapter_for(language);
        let syntax = adapter.comment_syntax();

        for line in source.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if starts_comment_line(t, &syntax) {
                total_comment_lines += 1;
            } else {
                total_code_lines += 1;
            }
        }

        collect_fn_stats(
            parsed.tree.root_node(),
            adapter.fn_node_kinds(),
            &mut total_fns,
            &mut total_fn_lines,
        );

        if language.is_js_like() {
            collect_js_style(
                &source,
                &mut js_stmts_with_semi,
                &mut js_stmts_total,
                &mut single_quotes,
                &mut double_quotes,
            );
        }
    }

    let avg_comment_ratio = if total_code_lines > 0 {
        round2(total_comment_lines as f64 / total_code_lines as f64)
    } else {
        0.0
    };
    let avg_function_lines = if total_fns > 0 {
        round2(total_fn_lines as f64 / total_fns as f64)
    } else {
        0.0
    };
    let js_semicolon_rate = if js_stmts_total > 0 {
        Some(round2(js_stmts_with_semi as f64 / js_stmts_total as f64))
    } else {
        None
    };
    let js_quote_style = if single_quotes + double_quotes > 0 {
        Some(if single_quotes >= double_quotes {
            "single".to_string()
        } else {
            "double".to_string()
        })
    } else {
        None
    };

    let mut existing_utils = extract_utility_symbols(&files, utility_dirs);
    existing_utils.sort_by(|a, b| a.file.cmp(&b.file).then(a.name.cmp(&b.name)));

    Ok(RepoConventions {
        root: root.to_string_lossy().to_string(),
        files_sampled,
        avg_comment_ratio,
        avg_function_lines,
        js_semicolon_rate,
        js_quote_style,
        existing_utils,
    })
}

#[cfg(test)]
thread_local! {
    pub(crate) static INDEX_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn index_repo_utilities(root: &Path) -> Vec<UtilitySymbol> {
    let utility_dirs = ProfileConfig::default().utility_dirs;
    index_repo_utilities_with(root, &IgnoreMatcher::default(), &utility_dirs)
}

pub fn index_repo_utilities_with(
    root: &Path,
    ignore: &IgnoreMatcher,
    utility_dirs: &[String],
) -> Vec<UtilitySymbol> {
    #[cfg(test)]
    INDEX_CALLS.with(|calls| calls.set(calls.get() + 1));
    let Ok(canonical_root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    let Ok(files) = walk_directory_with_ignore(&canonical_root, &canonical_root, ignore) else {
        return Vec::new();
    };
    extract_utility_symbols(&files, utility_dirs)
}

#[cfg(test)]
thread_local! {
    pub(crate) static HEADER_INDEX_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Header extensions whose `#define`s other C and C++ files can include, including template
/// and inline-definition files that no grammar is registered for.
const HEADER_EXTENSIONS: &[&str] = &[
    "h", "hpp", "hh", "hxx", "h++", "inl", "inc", "ipp", "tcc", "tpp",
];
/// Larger headers are generated tables or amalgamations; skipping one only loses blocks.
const MAX_HEADER_BYTES: u64 = 2 * 1024 * 1024;

/// Whether `path` has a C or C++ header extension the header index reads.
pub fn is_header_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| HEADER_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// Indexes the `#define`s in every C and C++ header under `root`, with the same ignore rules
/// and skipped directories as the rest of the scan. Unreadable and oversized headers are
/// left out.
pub fn index_header_macros_with(root: &Path, ignore: &IgnoreMatcher) -> HeaderMacros {
    let headers = index_header_files_with(root, ignore);
    HeaderMacros::merge_all(headers.iter().map(|(_, macros)| macros))
}

/// The `#define`s of each header under `root`, keyed by canonical path, so a caller can
/// replace one header's entry (such as an unsaved editor buffer) without re-reading the rest.
pub fn index_header_files_with(
    root: &Path,
    ignore: &IgnoreMatcher,
) -> Vec<(PathBuf, HeaderMacros)> {
    #[cfg(test)]
    HEADER_INDEX_CALLS.with(|calls| calls.set(calls.get() + 1));
    let Ok(canonical_root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    let header_language = |path: &Path| {
        is_header_file(path).then(|| Language::from_path(path).unwrap_or(Language::Cpp))
    };
    let Ok(headers) =
        walk_files_with_ignore(&canonical_root, &canonical_root, ignore, header_language)
    else {
        return Vec::new();
    };
    crate::par_map_ordered(&headers, |target| {
        Ok((
            target.abs_path.clone(),
            header_macros_from_file(&target.abs_path),
        ))
    })
    .unwrap_or_default()
}

/// The `#define`s of one header file, or none when it is unreadable or oversized.
pub fn header_macros_from_file(path: &Path) -> HeaderMacros {
    let mut macros = HeaderMacros::default();
    let small = fs::metadata(path).is_ok_and(|m| m.len() <= MAX_HEADER_BYTES);
    if small && let Ok(bytes) = fs::read(path) {
        // One Latin-1 `©` in a license comment must not drop every `#define` after it.
        macros.add_header(&String::from_utf8_lossy(&bytes));
    }
    macros
}

fn extract_utility_symbols(files: &[TargetFile], utility_dirs: &[String]) -> Vec<UtilitySymbol> {
    let default_dirs = is_default_utility_dirs(utility_dirs);
    let candidates: Vec<&TargetFile> = files
        .iter()
        .filter(|target| {
            is_utility_module_path(
                &target.rel_path,
                target.language,
                utility_dirs,
                default_dirs,
            )
        })
        .take(MAX_PROFILE_FILES)
        .collect();
    let per_file = crate::par_map_ordered(&candidates, |target| Ok(extract_file_utilities(target)))
        .unwrap_or_default();
    per_file.into_iter().flatten().collect()
}

fn extract_file_utilities(target: &TargetFile) -> Vec<UtilitySymbol> {
    let Ok(source) = fs::read_to_string(&target.abs_path) else {
        return Vec::new();
    };
    let Ok((language, parsed)) = parse_file(&target.rel_path, &source, target.language) else {
        return Vec::new();
    };
    if parsed.parse_errors > 0 {
        return Vec::new();
    }
    let adapter = adapter_for(language);
    let mut seen = HashSet::new();
    let mut utils = Vec::new();
    for exp in extract_public_exports(&source, &parsed.tree, language) {
        if !adapter.export_fn_kinds().contains(&exp.kind.as_str()) || exp.name.is_empty() {
            continue;
        }
        let normalized_name = normalize_symbol_name(&exp.name);
        if GENERIC_NAMES.contains(&normalized_name.replace('_', "").as_str()) {
            continue;
        }
        // Overloads share one name and resolve to the same declaration line.
        if !seen.insert(normalized_name.clone()) {
            continue;
        }
        let line = adapter.find_symbol_line(&source, &exp.name).unwrap_or(1);
        utils.push(UtilitySymbol {
            normalized_name,
            name: exp.name,
            file: target.rel_path.clone(),
            line,
            language,
        });
    }
    utils
}

fn is_default_utility_dirs(utility_dirs: &[String]) -> bool {
    utility_dirs
        .iter()
        .map(String::as_str)
        .eq(DEFAULT_UTILITY_DIRS.iter().copied())
}

fn is_utility_module_path(
    rel_path: &str,
    language: Language,
    utility_dirs: &[String],
    default_dirs: bool,
) -> bool {
    let (module_prefix, source_path) = split_module_path(rel_path);
    if language.family() == LanguageFamily::Jvm
        && module_prefix.is_some()
        && source_path
            .split_once('/')
            .is_some_and(|(dir, _)| is_test_source_set(dir))
    {
        return false;
    }
    let lower = rel_path.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or_default();
    if lower.split('/').any(|segment| {
        matches!(
            segment,
            "test" | "tests" | "__tests__" | "spec" | "fixtures"
        )
    }) || file.starts_with("test_")
        || file.ends_with("_test.py")
        || file.ends_with("_test.go")
        || (matches!(
            language.family(),
            LanguageFamily::CCpp | LanguageFamily::CSharp
        ) && is_c_family_test_path(&lower))
        || file.contains(".test.")
        || file.contains(".spec.")
        || file == "__init__.py"
        || matches!(
            file.split('.').next(),
            Some("route" | "routes" | "index" | "main")
        )
    {
        return false;
    }

    let names_utility = |word: &str| {
        utility_dirs
            .iter()
            .any(|dir| dir.eq_ignore_ascii_case(word))
    };
    if crate::rules::split_identifier_words(strip_main_source_set(source_path))
        .iter()
        .any(|word| names_utility(word))
    {
        return true;
    }
    // Package names before `src/` such as `packages/utils/src/date.ts` count too. In Gradle
    // builds, though, `shared/`, `sharedUi/`, and `common/` are routine module roots holding
    // the whole app, so there they only count when the config asks for them.
    let is_gradle_root = |word: &str| {
        default_dirs
            && language.family() == LanguageFamily::Jvm
            && matches!(word, "shared" | "common")
    };
    module_prefix.is_some_and(|prefix| {
        crate::rules::split_identifier_words(prefix)
            .iter()
            .any(|word| names_utility(word) && !is_gradle_root(word))
    })
}

/// `cache_test.cc`, `CacheTests.cs`, and .NET test projects such as `App.Tests/`.
fn is_c_family_test_path(lower_path: &str) -> bool {
    let (dirs, file) = lower_path.rsplit_once('/').unwrap_or(("", lower_path));
    let stem = file.split('.').next().unwrap_or(file);
    stem.ends_with("_test")
        || stem.ends_with("_tests")
        || (file.ends_with(".cs") && stem.ends_with("tests"))
        || dirs
            .split('/')
            .any(|dir| dir.ends_with(".tests") || dir.ends_with(".test"))
}

/// Splits `rel_path` around the first `src/` directory into the build module before it
/// (`shared/`, `packages/utils/`; empty when `src/` comes first) and the path inside it.
/// Without `src/` there is no module and the whole path is returned.
fn split_module_path(rel_path: &str) -> (Option<&str>, &str) {
    if let Some(tail) = rel_path.strip_prefix("src/") {
        return (Some(""), tail);
    }
    match rel_path.split_once("/src/") {
        Some((prefix, tail)) => (Some(prefix), tail),
        None => (None, rel_path),
    }
}

/// Gradle test source sets (`test`, `commonTest`, `androidTest`, `testFixtures`). Only
/// meaningful right after `src/`, since `abTest/` elsewhere is an ordinary directory.
fn is_test_source_set(dir: &str) -> bool {
    dir == "test" || dir.ends_with("Test") || dir == "testFixtures"
}

/// Drops a leading Gradle source set (`main/java/`, `commonMain/kotlin/`), which names a
/// platform rather than a utility directory.
fn strip_main_source_set(source_path: &str) -> &str {
    // The case-sensitive suffix keeps ordinary directories such as `domain`.
    let Some((_, tail)) = source_path
        .split_once('/')
        .filter(|(dir, _)| *dir == "main" || dir.ends_with("Main"))
    else {
        return source_path;
    };
    match tail.split_once('/') {
        Some(("kotlin" | "java", rest)) => rest,
        _ => tail,
    }
}

fn starts_comment_line(trimmed: &str, syntax: &CommentSyntax) -> bool {
    syntax.line_prefixes.iter().any(|p| trimmed.starts_with(p))
        || syntax
            .block_delimiters
            .is_some_and(|(open, _)| trimmed.starts_with(open))
        || syntax
            .block_line_prefix
            .is_some_and(|p| trimmed.starts_with(p))
}

fn collect_fn_stats(
    root: Node<'_>,
    fn_kinds: &[&str],
    total_fns: &mut usize,
    total_lines: &mut usize,
) {
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if fn_kinds.contains(&n.kind()) {
            *total_fns += 1;
            let lines = n.end_position().row.saturating_sub(n.start_position().row) + 1;
            *total_lines += lines;
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
}

fn collect_js_style(
    source: &str,
    with_semi: &mut usize,
    total: &mut usize,
    single_q: &mut usize,
    double_q: &mut usize,
) {
    for line in source.lines() {
        let t = line.trim();
        if t.starts_with("import ") || t.starts_with("const ") || t.starts_with("return ") {
            *total += 1;
            if t.ends_with(';') {
                *with_semi += 1;
            }
        }
        *single_q += t.matches('\'').count();
        *double_q += t.matches('"').count();
    }
}

fn round2(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_utility(path: &str, dirs: &[String]) -> bool {
        let language = Language::from_path(Path::new(path)).unwrap();
        is_utility_module_path(path, language, dirs, is_default_utility_dirs(dirs))
    }

    #[test]
    fn module_and_source_set_names_do_not_mark_utilities() {
        let dirs = ProfileConfig::default().utility_dirs;
        for path in [
            "shared/src/jvmSharedMain/kotlin/com/app/data/Foo.kt",
            "shared/src/commonMain/kotlin/com/app/data/Foo.kt",
            "shared/src/commonMain/Foo.kt",
            "sharedUi/src/androidMain/kotlin/com/app/Screen.kt",
            "common/src/main/java/com/app/Foo.java",
            "shared/src/commonTest/kotlin/com/app/utils/Foo.kt",
            "src/test/java/com/app/utils/Foo.java",
            "src/testFixtures/kotlin/com/app/utils/Foo.kt",
        ] {
            assert!(!is_utility(path, &dirs), "{path}");
        }
        for path in [
            "src/shared/Dates.kt",
            "src/utils/StringUtils.java",
            "app/src/main/java/com/app/utils/Bar.java",
            "shared/src/commonMain/kotlin/com/app/utils/Strings.kt",
            "utils/date.ts",
            "lib/dateUtils.ts",
            "utils/src/app.rs",
            "packages/utils/src/date.ts",
            "packages/shared/src/dates.ts",
            "crates/common/src/fmt.rs",
            "src/utils/abTest/variant.ts",
            "src/abTest/utils.ts",
        ] {
            assert!(is_utility(path, &dirs), "{path}");
        }
    }

    #[test]
    fn configured_utility_dirs_apply_to_module_roots_in_every_language() {
        for (path, dir) in [
            ("src/toolbox/dates.ts", "toolbox"),
            ("src/domain/dates.ts", "domain"),
            ("packages/shared/src/dates.ts", "shared"),
            ("shared/src/commonMain/kotlin/com/app/data/Foo.kt", "shared"),
        ] {
            assert!(is_utility(path, &[dir.to_string()]), "{path}");
        }
    }
}

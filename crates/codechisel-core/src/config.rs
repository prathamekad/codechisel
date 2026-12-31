//! Project configuration loaded from `.codechisel.toml`.
//!
//! A missing file yields [`ChiselConfig::default`], which reproduces the built-in behavior
//! exactly. Anything that cannot be applied faithfully (malformed TOML, unknown keys or rule
//! IDs, out-of-range thresholds, promoting a diagnostic to an auto-fix) is an error rather
//! than a warning, so CI never runs with a silently different policy than the one written.

use crate::diff::walk_directory_with_ignore;
use crate::error::{ChiselError, Result};
use crate::model::{Finding, Tier};
use crate::profiler::{DEFAULT_UTILITY_DIRS, profile_repository};
pub use crate::rules::catalog::{KNOWN_RULES, KnownRule, known_rule};
use crate::rules::{AnalysisOptions, MAX_NESTING_DEPTH, split_identifier_words};
use crate::verify::DEFAULT_VERIFY_TIMEOUT_SECS;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CONFIG_FILE_NAME: &str = ".codechisel.toml";

pub const DEEP_NESTING_RANGE: RangeInclusive<usize> = 2..=12;
pub const MAX_CLEAN_PASSES_RANGE: RangeInclusive<usize> = 1..=20;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChiselConfig {
    /// Globs relative to the scan root, excluded from discovery on top of `.gitignore`.
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub rules: BTreeMap<String, RuleMode>,
    #[serde(default)]
    pub thresholds: ThresholdConfig,
    #[serde(default)]
    pub verify: VerifyConfig,
    #[serde(default)]
    pub profile: ProfileConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleMode {
    Off,
    Diagnostic,
    Safe,
}

impl RuleMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Diagnostic => "diagnostic",
            Self::Safe => "safe",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThresholdConfig {
    pub deep_nesting: usize,
    pub max_clean_passes: usize,
}

impl Default for ThresholdConfig {
    fn default() -> Self {
        Self {
            deep_nesting: MAX_NESTING_DEPTH,
            max_clean_passes: crate::MAX_CLEAN_PASSES,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VerifyConfig {
    /// `None` keeps the built-in default; an explicit CLI `--verify-timeout` wins over both.
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfileConfig {
    /// Path words (directory or file-name parts) that mark a module as a shared utility.
    pub utility_dirs: Vec<String>,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            utility_dirs: DEFAULT_UTILITY_DIRS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl ChiselConfig {
    /// Parses and validates TOML text. `path` is only used in error messages.
    pub fn from_toml_str(text: &str, path: &Path) -> Result<Self> {
        let config: Self =
            toml::from_str(text).map_err(|err| invalid(path, toml_error(text, &err)))?;
        config
            .validate()
            .map_err(|message| invalid(path, message))?;
        Ok(config)
    }

    /// Returns the first problem as `key: reason` so the message points at what to edit.
    pub fn validate(&self) -> std::result::Result<(), String> {
        IgnoreMatcher::new(&self.ignore)?;
        for (id, mode) in &self.rules {
            let Some(rule) = known_rule(id) else {
                let known: Vec<&str> = KNOWN_RULES.iter().map(|r| r.id).collect();
                return Err(format!(
                    "rules.\"{id}\": unknown rule ID (known rules: {})",
                    known.join(", ")
                ));
            };
            if *mode == RuleMode::Safe && rule.tier == Tier::Diagnostic {
                return Err(format!(
                    "rules.\"{id}\" = \"safe\": `{id}` is a Tier 2 diagnostic rule and can never be promoted to a safe auto-fix (use \"diagnostic\" or \"off\")"
                ));
            }
        }
        check_range(
            "thresholds.deep_nesting",
            self.thresholds.deep_nesting,
            DEEP_NESTING_RANGE,
        )?;
        check_range(
            "thresholds.max_clean_passes",
            self.thresholds.max_clean_passes,
            MAX_CLEAN_PASSES_RANGE,
        )?;
        if self.verify.timeout_secs == Some(0) {
            return Err("verify.timeout_secs: must be at least 1".to_string());
        }
        for (idx, word) in self.profile.utility_dirs.iter().enumerate() {
            // Utility paths are matched word by word, so a multi-word entry could never match.
            if split_identifier_words(word).len() != 1 {
                return Err(format!(
                    "profile.utility_dirs[{idx}] = {word:?}: must be a single path word such as \"utils\""
                ));
            }
        }
        Ok(())
    }

    pub fn ignore_matcher(&self) -> Result<IgnoreMatcher> {
        IgnoreMatcher::new(&self.ignore)
            .map_err(|message| invalid(Path::new(CONFIG_FILE_NAME), message))
    }

    pub fn analysis_options(&self) -> AnalysisOptions {
        AnalysisOptions {
            deep_nesting: self.thresholds.deep_nesting,
        }
    }

    pub fn verify_timeout(&self) -> Duration {
        Duration::from_secs(
            self.verify
                .timeout_secs
                .unwrap_or(DEFAULT_VERIFY_TIMEOUT_SECS),
        )
    }

    pub fn rule_mode(&self, rule_id: &str) -> Option<RuleMode> {
        self.rules.get(rule_id).copied()
    }

    /// Drops `off` rules and strips the edit from rules lowered to `diagnostic`, so a
    /// downgraded rule is still reported but never rewritten.
    pub fn apply_rule_modes(&self, findings: &mut Vec<Finding>) {
        if self.rules.is_empty() {
            return;
        }
        findings.retain_mut(|finding| match self.rule_mode(&finding.rule_id) {
            Some(RuleMode::Off) => false,
            Some(RuleMode::Diagnostic) => {
                finding.tier = Tier::Diagnostic;
                finding.edit = None;
                true
            }
            Some(RuleMode::Safe) | None => true,
        });
    }

    /// Validates that every rule ID in `ids` exists and is a Tier 1 safe-fixable rule.
    pub fn validate_safe_rule_ids(ids: &[String]) -> std::result::Result<(), String> {
        for id in ids {
            let Some(rule) = known_rule(id) else {
                let known: Vec<&str> = KNOWN_RULES.iter().map(|r| r.id).collect();
                return Err(format!(
                    "unknown rule ID `{id}`\nKnown rules: {}",
                    known.join(", ")
                ));
            };
            if rule.tier != Tier::Safe {
                let safe_rules: Vec<&str> = KNOWN_RULES
                    .iter()
                    .filter(|r| r.tier == Tier::Safe)
                    .map(|r| r.id)
                    .collect();
                return Err(format!(
                    "rule `{id}` is Tier 2 (DIAGNOSTIC) and cannot be auto-fixed by `clean`\nTier 1 safe rules: {}",
                    safe_rules.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// Restricts auto-fixable rules to `allowed` while preserving stricter `.codechisel.toml`
    /// policies (`off` or `diagnostic`) on any allowed rule.
    pub fn restrict_safe_rules(&mut self, allowed: &[String]) -> std::result::Result<(), String> {
        Self::validate_safe_rule_ids(allowed)?;
        if allowed.is_empty() {
            return Ok(());
        }
        for rule in KNOWN_RULES.iter().filter(|r| r.tier == Tier::Safe) {
            if !allowed.iter().any(|id| id == rule.id) {
                self.rules.insert(rule.id.to_string(), RuleMode::Off);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoadedConfig {
    pub path: Option<PathBuf>,
    pub config: ChiselConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitPlan {
    pub config_path: PathBuf,
    pub toml: String,
    pub detected_languages: Vec<String>,
    pub suggested_verify: Option<String>,
    pub files_sampled: usize,
    pub utilities_indexed: usize,
    pub existed: bool,
}

/// Loads `explicit` when given (it must exist), else `<root>/.codechisel.toml` when present,
/// else the defaults. The implicit file comes from the repository being scanned, so it must
/// resolve inside `root`: a committed symlink cannot make CodeChisel read another file.
pub fn load_config(root: &Path, explicit: Option<&Path>) -> Result<ChiselConfig> {
    load_config_with_source(root, explicit).map(|loaded| loaded.config)
}

fn validate_root_dir(root: &Path) -> Result<PathBuf> {
    let canonical =
        fs::canonicalize(root).map_err(|_| ChiselError::PathNotFound(root.to_path_buf()))?;
    if !canonical.is_dir() {
        return Err(invalid(root, "root path must be a directory".to_string()));
    }
    Ok(canonical)
}

/// Like [`load_config`], returning the loaded file path alongside the parsed configuration
/// (`path: None` when no implicit `.codechisel.toml` exists and defaults are used).
pub fn load_config_with_source(root: &Path, explicit: Option<&Path>) -> Result<LoadedConfig> {
    let path = match explicit {
        Some(path) => path.to_path_buf(),
        None => root.join(CONFIG_FILE_NAME),
    };
    if explicit.is_none() {
        let real_root = validate_root_dir(root)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(LoadedConfig {
                    path: None,
                    config: ChiselConfig::default(),
                });
            }
            Err(err) => return Err(invalid(&path, format!("cannot read file: {err}"))),
        }
        let real = fs::canonicalize(&path)
            .map_err(|err| invalid(&path, format!("cannot resolve file: {err}")))?;
        if !real.starts_with(&real_root) {
            return Err(invalid(
                &path,
                "resolves outside the root; pass the file with --config to use it".to_string(),
            ));
        }
    }
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound && explicit.is_none() => {
            return Ok(LoadedConfig {
                path: None,
                config: ChiselConfig::default(),
            });
        }
        Err(err) => return Err(invalid(&path, format!("cannot read file: {err}"))),
    };
    let config = ChiselConfig::from_toml_str(&text, &path)?;
    Ok(LoadedConfig {
        path: Some(path),
        config,
    })
}

/// Inspects a repository and builds a validated starter `.codechisel.toml` without writing it.
pub fn plan_starter_config(root: &Path) -> Result<InitPlan> {
    let canonical_root = validate_root_dir(root)?;
    let config_path = root.join(CONFIG_FILE_NAME);
    let target = canonical_root.join(CONFIG_FILE_NAME);
    let existed = fs::symlink_metadata(&target).is_ok();

    let profile = profile_repository(&canonical_root)?;
    let files =
        walk_directory_with_ignore(&canonical_root, &canonical_root, &IgnoreMatcher::default())?;
    let detected_languages: Vec<String> = files
        .iter()
        .map(|target| target.language.as_str().to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let suggested_verify = detect_suggested_verify(&canonical_root);
    let utilities_indexed = profile.existing_utils.len();

    let toml = render_starter_config(
        &detected_languages,
        utilities_indexed,
        suggested_verify.as_deref(),
    );
    ChiselConfig::from_toml_str(&toml, &config_path)?;

    Ok(InitPlan {
        config_path,
        toml,
        detected_languages,
        suggested_verify,
        files_sampled: profile.files_sampled,
        utilities_indexed,
        existed,
    })
}

fn check_starter_target(target: &Path, display_path: &Path, force: bool) -> Result<bool> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() {
                return Err(invalid(
                    display_path,
                    format!("refusing to overwrite symlink {CONFIG_FILE_NAME}"),
                ));
            }
            if !ft.is_file() {
                return Err(invalid(
                    display_path,
                    format!("refusing to overwrite non-regular file {CONFIG_FILE_NAME}"),
                ));
            }
            if !force {
                return Err(invalid(
                    display_path,
                    "already exists (pass --force to overwrite)".to_string(),
                ));
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(invalid(display_path, format!("cannot inspect file: {err}"))),
    }
}

/// Generates and writes `<root>/.codechisel.toml`.
///
/// Refuses to overwrite an existing file unless `force` is `true`, and always refuses to
/// overwrite a symlink or non-regular file (even when dangling or with `force`).
pub fn write_starter_config(root: &Path, force: bool) -> Result<InitPlan> {
    let canonical_root = validate_root_dir(root)?;
    let display_path = root.join(CONFIG_FILE_NAME);
    let target = canonical_root.join(CONFIG_FILE_NAME);
    let existed = check_starter_target(&target, &display_path, force)?;

    let mut plan = plan_starter_config(root)?;
    plan.existed = existed;

    if !force {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|err| {
                if err.kind() == io::ErrorKind::AlreadyExists {
                    invalid(
                        &plan.config_path,
                        "already exists (pass --force to overwrite)".to_string(),
                    )
                } else {
                    invalid(&plan.config_path, format!("cannot write file: {err}"))
                }
            })?;
        file.write_all(plan.toml.as_bytes())
            .map_err(|err| invalid(&plan.config_path, format!("cannot write file: {err}")))?;
        return Ok(plan);
    }

    check_starter_target(&target, &plan.config_path, true)?;
    write_force_config(&canonical_root, &target, &plan.config_path, &plan.toml)?;
    Ok(plan)
}

#[cfg(unix)]
fn write_force_config(
    canonical_root: &Path,
    target: &Path,
    display_path: &Path,
    toml: &str,
) -> Result<()> {
    let tmp = canonical_root.join(format!("{CONFIG_FILE_NAME}.tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|err| invalid(display_path, format!("cannot write file: {err}")))?;
    if let Err(err) = file.write_all(toml.as_bytes()) {
        let _ = fs::remove_file(&tmp);
        return Err(invalid(display_path, format!("cannot write file: {err}")));
    }
    drop(file);
    fs::rename(&tmp, target).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        invalid(display_path, format!("cannot write file: {err}"))
    })
}

#[cfg(not(unix))]
fn write_force_config(
    _canonical_root: &Path,
    target: &Path,
    display_path: &Path,
    toml: &str,
) -> Result<()> {
    fs::write(target, toml)
        .map_err(|err| invalid(display_path, format!("cannot write file: {err}")))
}

fn detect_suggested_verify(root: &Path) -> Option<String> {
    const VERIFY_MARKERS: &[(&[&str], &str)] = &[
        (&["Cargo.toml"], "cargo test"),
        (&["go.mod"], "go test ./..."),
        (
            &["gradlew", "gradlew.bat", "build.gradle.kts", "build.gradle"],
            "./gradlew test",
        ),
        (&["pom.xml"], "mvn test"),
        (&["pyproject.toml", "pytest.ini", "setup.cfg"], "pytest"),
        (&["package.json"], "npm test"),
        (&["CMakeLists.txt"], "ctest"),
    ];
    for (markers, command) in VERIFY_MARKERS {
        if markers.iter().any(|marker| root.join(marker).is_file()) {
            return Some((*command).to_string());
        }
    }
    if has_root_file_with_extension(root, &["sln", "csproj"]) {
        return Some("dotnet test".to_string());
    }
    None
}

fn has_root_file_with_extension(root: &Path, extensions: &[&str]) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    extensions
                        .iter()
                        .any(|wanted| ext.eq_ignore_ascii_case(wanted))
                })
    })
}

fn render_starter_config(
    detected_languages: &[String],
    utilities_indexed: usize,
    suggested_verify: Option<&str>,
) -> String {
    let languages_line = if detected_languages.is_empty() {
        "none".to_string()
    } else {
        detected_languages.join(", ")
    };
    let verify_comment = match suggested_verify {
        Some(cmd) => {
            format!("# Suggested verify command: codechisel clean --apply --verify \"{cmd}\"\n")
        }
        None => String::new(),
    };
    let utility_dirs = DEFAULT_UTILITY_DIRS
        .iter()
        .map(|dir| format!("\"{dir}\""))
        .collect::<Vec<_>>()
        .join(", ");

    format!(
        "# CodeChisel configuration (generated by `codechisel init`)\n\
         # Detected languages: {languages_line}\n\
         # Utilities indexed: {utilities_indexed}\n\
         {verify_comment}\n\
         # Globs relative to the scan root, excluded on top of `.gitignore`.\n\
         # ignore = [\"generated/**\", \"vendor/**\"]\n\
         ignore = []\n\
         \n\
         [thresholds]\n\
         deep_nesting = {MAX_NESTING_DEPTH}\n\
         max_clean_passes = {}\n\
         \n\
         [verify]\n\
         # timeout_secs = {DEFAULT_VERIFY_TIMEOUT_SECS}\n\
         \n\
         [profile]\n\
         # utility_dirs = [{utility_dirs}]\n\
         \n\
         [rules]\n\
         # Disable a rule:\n\
         # \"comment/narration\" = \"off\"\n\
         # Downgrade a Tier 1 safe auto-fix to diagnostic-only:\n\
         # \"expr/redundant-bool\" = \"diagnostic\"\n",
        crate::MAX_CLEAN_PASSES,
    )
}

/// `line L, column C: message` without the source excerpt `toml` normally appends, so an
/// error never echoes file contents (a hard-linked file could hold secrets). The key on
/// that line is named only when it is one of ours.
fn toml_error(text: &str, err: &toml::de::Error) -> String {
    let message = err.message().trim_end();
    let Some(start) = err.span().map(|span| span.start.min(text.len())) else {
        return message.to_string();
    };
    let before = text.get(..start).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let column = before[line_start..].chars().count() + 1;
    let key = text[line_start..]
        .lines()
        .next()
        .and_then(|current| current.split_once('='))
        .map(|(key, _)| key.trim().trim_matches('"'))
        .filter(|key| CONFIG_KEYS.contains(key) || known_rule(key).is_some());
    match key {
        Some(key) => format!("line {line}, column {column} (`{key}`): {message}"),
        None => format!("line {line}, column {column}: {message}"),
    }
}

/// Every key `.codechisel.toml` accepts besides rule IDs.
const CONFIG_KEYS: &[&str] = &[
    "ignore",
    "rules",
    "thresholds",
    "deep_nesting",
    "max_clean_passes",
    "verify",
    "timeout_secs",
    "profile",
    "utility_dirs",
];

fn invalid(path: &Path, message: String) -> ChiselError {
    ChiselError::InvalidConfig {
        path: PathBuf::from(path),
        message,
    }
}

fn check_range(
    key: &str,
    value: usize,
    range: RangeInclusive<usize>,
) -> std::result::Result<(), String> {
    if range.contains(&value) {
        return Ok(());
    }
    Err(format!(
        "{key} = {value}: must be between {} and {}",
        range.start(),
        range.end()
    ))
}

/// Compiled `ignore` globs, matched against `/`-separated paths relative to the scan root.
#[derive(Debug, Clone)]
pub struct IgnoreMatcher {
    set: GlobSet,
}

impl Default for IgnoreMatcher {
    fn default() -> Self {
        Self {
            set: GlobSet::empty(),
        }
    }
}

impl IgnoreMatcher {
    pub fn new(patterns: &[String]) -> std::result::Result<Self, String> {
        let mut builder = GlobSetBuilder::new();
        for (idx, raw) in patterns.iter().enumerate() {
            // A leading `/` anchors at the root as in `.gitignore`; patterns are always
            // relative to it, so the slash itself carries no meaning.
            let pattern = raw.trim().trim_start_matches("./").trim_start_matches('/');
            let pattern = pattern.trim_end_matches('/');
            if pattern.is_empty() {
                return Err(format!("ignore[{idx}] = {raw:?}: empty pattern"));
            }
            // Explicit options keep matching identical on Windows, macOS, and Linux.
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .backslash_escape(true)
                .build()
                .map_err(|err| format!("ignore[{idx}] = {raw:?}: {err}"))?;
            builder.add(glob);
        }
        let set = builder.build().map_err(|err| format!("ignore: {err}"))?;
        Ok(Self { set })
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// A path is ignored when it or any of its parent directories matches, so `generated`
    /// excludes everything below it the way `.gitignore` does.
    pub fn is_ignored(&self, rel_path: &str) -> bool {
        if self.set.is_empty() {
            return false;
        }
        let rel = rel_path.trim_start_matches("./");
        rel.match_indices('/')
            .map(|(idx, _)| &rel[..idx])
            .chain(std::iter::once(rel))
            .any(|candidate| self.set.is_match(candidate))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CONFIG_FILE_NAME, ChiselConfig, RuleMode, load_config, load_config_with_source,
        plan_starter_config, write_starter_config,
    };
    use crate::error::ChiselError;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "codechisel-config-unit-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, content: &str) -> &Self {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
            self
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn restrict_safe_rules_keeps_stricter_config_modes_and_rejects_invalid_ids() {
        let mut config = ChiselConfig::default();
        config
            .rules
            .insert("expr/redundant-bool".to_string(), RuleMode::Diagnostic);
        config
            .restrict_safe_rules(&[
                "expr/redundant-bool".to_string(),
                "comment/divider-banner".to_string(),
            ])
            .unwrap();
        assert_eq!(
            config.rule_mode("expr/redundant-bool"),
            Some(RuleMode::Diagnostic)
        );
        assert_eq!(config.rule_mode("comment/divider-banner"), None);
        assert_eq!(config.rule_mode("comment/narration"), Some(RuleMode::Off));
        assert_eq!(config.rule_mode("comment/emoji-noise"), Some(RuleMode::Off));
        assert_eq!(config.rule_mode("syntax/empty-block"), Some(RuleMode::Off));

        let err =
            ChiselConfig::validate_safe_rule_ids(&["control/empty-catch".to_string()]).unwrap_err();
        assert!(err.contains("Tier 2 (DIAGNOSTIC)"), "{err}");
        let err = ChiselConfig::validate_safe_rule_ids(&["unknown/rule".to_string()]).unwrap_err();
        assert!(err.contains("unknown rule ID"), "{err}");
    }

    #[test]
    fn plan_starter_config_detects_rust_ts_python_and_empty_repos() {
        let rust_repo = TempDir::new("rust");
        rust_repo
            .write("Cargo.toml", "[package]\nname = \"demo\"\n")
            .write("src/lib.rs", "pub fn answer() -> usize { 42 }\n")
            .write(
                "src/utils.rs",
                "pub fn format_slug(raw: &str) -> String { raw.to_lowercase() }\n",
            );
        let rust_plan = plan_starter_config(rust_repo.path()).unwrap();
        assert_eq!(rust_plan.detected_languages, vec!["rust"]);
        assert_eq!(rust_plan.suggested_verify.as_deref(), Some("cargo test"));
        assert_eq!(rust_plan.files_sampled, 2);
        assert_eq!(rust_plan.utilities_indexed, 1);
        assert!(!rust_plan.existed);
        assert!(!rust_plan.toml.contains('\r'));
        assert!(rust_plan.toml.contains("cargo test"));
        assert_eq!(
            ChiselConfig::from_toml_str(&rust_plan.toml, &rust_plan.config_path).unwrap(),
            ChiselConfig::default()
        );

        let ts_repo = TempDir::new("ts");
        ts_repo
            .write("package.json", "{ \"name\": \"demo\" }\n")
            .write("src/app.ts", "export const ok = true;\n");
        let ts_plan = plan_starter_config(ts_repo.path()).unwrap();
        assert_eq!(ts_plan.detected_languages, vec!["typescript"]);
        assert_eq!(ts_plan.suggested_verify.as_deref(), Some("npm test"));
        assert_eq!(ts_plan.files_sampled, 1);
        assert_eq!(
            ChiselConfig::from_toml_str(&ts_plan.toml, &ts_plan.config_path).unwrap(),
            ChiselConfig::default()
        );

        let py_repo = TempDir::new("py");
        py_repo
            .write("pyproject.toml", "[project]\nname = \"demo\"\n")
            .write("app.py", "def run():\n    return 1\n");
        let py_plan = plan_starter_config(py_repo.path()).unwrap();
        assert_eq!(py_plan.detected_languages, vec!["python"]);
        assert_eq!(py_plan.suggested_verify.as_deref(), Some("pytest"));
        assert_eq!(py_plan.files_sampled, 1);
        assert_eq!(
            ChiselConfig::from_toml_str(&py_plan.toml, &py_plan.config_path).unwrap(),
            ChiselConfig::default()
        );

        let empty_repo = TempDir::new("empty");
        let empty_plan = plan_starter_config(empty_repo.path()).unwrap();
        assert!(empty_plan.detected_languages.is_empty());
        assert_eq!(empty_plan.suggested_verify, None);
        assert_eq!(empty_plan.files_sampled, 0);
        assert_eq!(empty_plan.utilities_indexed, 0);
        assert!(!empty_plan.toml.contains("Suggested verify command"));
        assert_eq!(
            ChiselConfig::from_toml_str(&empty_plan.toml, &empty_plan.config_path).unwrap(),
            ChiselConfig::default()
        );

        let missing = empty_repo.path().join("does-not-exist");
        assert!(matches!(
            plan_starter_config(&missing),
            Err(ChiselError::PathNotFound(_))
        ));
    }

    #[test]
    fn plan_starter_config_verify_priority_covers_go_gradle_and_maven() {
        let go_repo = TempDir::new("go");
        go_repo
            .write("go.mod", "module example.com/demo\n")
            .write("package.json", "{}\n");
        let go_plan = plan_starter_config(go_repo.path()).unwrap();
        assert_eq!(go_plan.suggested_verify.as_deref(), Some("go test ./..."));

        let gradle_repo = TempDir::new("gradle");
        gradle_repo
            .write("build.gradle.kts", "")
            .write("pom.xml", "<project/>");
        let gradle_plan = plan_starter_config(gradle_repo.path()).unwrap();
        assert_eq!(
            gradle_plan.suggested_verify.as_deref(),
            Some("./gradlew test")
        );

        let maven_repo = TempDir::new("maven");
        maven_repo.write("pom.xml", "<project/>");
        let maven_plan = plan_starter_config(maven_repo.path()).unwrap();
        assert_eq!(maven_plan.suggested_verify.as_deref(), Some("mvn test"));

        let cmake_repo = TempDir::new("cmake");
        cmake_repo
            .write("CMakeLists.txt", "cmake_minimum_required(VERSION 3.20)\n")
            .write("src/main.cpp", "int main() { return 0; }\n");
        let cmake_plan = plan_starter_config(cmake_repo.path()).unwrap();
        assert_eq!(cmake_plan.suggested_verify.as_deref(), Some("ctest"));
        assert_eq!(cmake_plan.detected_languages, vec!["cpp".to_string()]);

        let dotnet_repo = TempDir::new("dotnet");
        dotnet_repo
            .write("App.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\"/>\n")
            .write("Program.cs", "class Program { static void Main() {} }\n");
        let dotnet_plan = plan_starter_config(dotnet_repo.path()).unwrap();
        assert_eq!(dotnet_plan.suggested_verify.as_deref(), Some("dotnet test"));
        assert_eq!(dotnet_plan.detected_languages, vec!["csharp".to_string()]);
    }

    #[test]
    fn write_starter_config_creates_guards_and_overwrites_with_force() {
        let repo = TempDir::new("write");
        repo.write("Cargo.toml", "[package]\nname = \"demo\"\n")
            .write("src/lib.rs", "pub fn ping() -> bool { true }\n");

        let created = write_starter_config(repo.path(), false).unwrap();
        assert!(!created.existed);
        let written = fs::read_to_string(&created.config_path).unwrap();
        assert_eq!(written, created.toml);
        assert_eq!(
            load_config(repo.path(), None).unwrap(),
            ChiselConfig::default()
        );

        let custom = "[thresholds]\ndeep_nesting = 6\n";
        fs::write(&created.config_path, custom).unwrap();

        let err = write_starter_config(repo.path(), false).unwrap_err();
        assert!(
            matches!(err, ChiselError::InvalidConfig { ref message, .. } if message.contains("--force")),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&created.config_path).unwrap(), custom);

        let overwritten = write_starter_config(repo.path(), true).unwrap();
        assert!(overwritten.existed);
        assert_eq!(
            fs::read_to_string(&overwritten.config_path).unwrap(),
            overwritten.toml
        );
        assert_eq!(
            serde_json::to_value(&overwritten).unwrap()["existed"],
            serde_json::Value::Bool(true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_starter_config_refuses_to_overwrite_symlink() {
        use std::os::unix::fs::symlink;

        let repo = TempDir::new("symlink");
        let target = repo.path().join("outside-target.toml");
        let link = repo.path().join(CONFIG_FILE_NAME);
        symlink(&target, &link).unwrap();

        let err = write_starter_config(repo.path(), true).unwrap_err();
        assert!(
            matches!(err, ChiselError::InvalidConfig { ref message, .. } if message.contains("symlink")),
            "{err}"
        );
        assert!(!target.exists());
    }

    #[test]
    fn load_config_with_source_distinguishes_missing_implicit_and_explicit() {
        let repo = TempDir::new("source");

        let missing = load_config_with_source(repo.path(), None).unwrap();
        assert_eq!(missing.path, None);
        assert_eq!(missing.config, ChiselConfig::default());

        repo.write(CONFIG_FILE_NAME, "[thresholds]\ndeep_nesting = 3\n");
        let implicit = load_config_with_source(repo.path(), None).unwrap();
        assert_eq!(implicit.path, Some(repo.path().join(CONFIG_FILE_NAME)));
        assert_eq!(implicit.config.thresholds.deep_nesting, 3);

        let explicit_dir = TempDir::new("explicit");
        explicit_dir.write(
            "custom.toml",
            "[thresholds]\ndeep_nesting = 7\n[rules]\n\"comment/narration\" = \"off\"\n",
        );
        let explicit_path = explicit_dir.path().join("custom.toml");
        let explicit = load_config_with_source(repo.path(), Some(&explicit_path)).unwrap();
        assert_eq!(explicit.path, Some(explicit_path));
        assert_eq!(explicit.config.thresholds.deep_nesting, 7);
        assert_eq!(
            explicit.config.rule_mode("comment/narration"),
            Some(RuleMode::Off)
        );

        let serialized = serde_json::to_value(&explicit).unwrap();
        assert_eq!(serialized["config"]["thresholds"]["deep_nesting"], 7);
        assert_eq!(serialized["config"]["rules"]["comment/narration"], "off");
    }
}

//! Project configuration loaded from `.codechisel.toml`.
//!
//! A missing file yields [`ChiselConfig::default`], which reproduces the built-in behavior
//! exactly. Anything that cannot be applied faithfully (malformed TOML, unknown keys or rule
//! IDs, out-of-range thresholds, promoting a diagnostic to an auto-fix) is an error rather
//! than a warning, so CI never runs with a silently different policy than the one written.

use crate::error::{ChiselError, Result};
use crate::model::{Finding, Tier};
use crate::profiler::DEFAULT_UTILITY_DIRS;
pub use crate::rules::catalog::{KNOWN_RULES, KnownRule, known_rule};
use crate::rules::{AnalysisOptions, MAX_NESTING_DEPTH, split_identifier_words};
use crate::verify::DEFAULT_VERIFY_TIMEOUT_SECS;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CONFIG_FILE_NAME: &str = ".codechisel.toml";

pub const DEEP_NESTING_RANGE: RangeInclusive<usize> = 2..=12;
pub const MAX_CLEAN_PASSES_RANGE: RangeInclusive<usize> = 1..=20;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleMode {
    Off,
    Diagnostic,
    Safe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VerifyConfig {
    /// `None` keeps the built-in default; an explicit CLI `--verify-timeout` wins over both.
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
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

/// Loads `explicit` when given (it must exist), else `<root>/.codechisel.toml` when present,
/// else the defaults. The implicit file comes from the repository being scanned, so it must
/// resolve inside `root`: a committed symlink cannot make CodeChisel read another file.
pub fn load_config(root: &Path, explicit: Option<&Path>) -> Result<ChiselConfig> {
    let path = match explicit {
        Some(path) => path.to_path_buf(),
        None => root.join(CONFIG_FILE_NAME),
    };
    if explicit.is_none() {
        let real = match fs::canonicalize(&path) {
            Ok(real) => real,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(ChiselConfig::default());
            }
            Err(err) => return Err(invalid(&path, format!("cannot read file: {err}"))),
        };
        let real_root = fs::canonicalize(root)
            .map_err(|err| invalid(&path, format!("cannot resolve the root: {err}")))?;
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
            return Ok(ChiselConfig::default());
        }
        Err(err) => return Err(invalid(&path, format!("cannot read file: {err}"))),
    };
    ChiselConfig::from_toml_str(&text, &path)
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
    use super::{ChiselConfig, RuleMode};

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
}

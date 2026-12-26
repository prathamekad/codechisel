use codechisel_core::config::{CONFIG_FILE_NAME, ChiselConfig, KNOWN_RULES, RuleMode, load_config};
use codechisel_core::error::ChiselError;
use codechisel_core::model::{ScanReport, ScanScope, Tier};
use codechisel_core::{
    analyze_source_snippet, clean_repo, get_repo_conventions, scan_repo, scan_repo_with_config,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const SLOP_TS: &str = "\
// ==========
export function isAdult(age: number): boolean {
  // 🚀 Check the threshold
  if (age >= 18) {
    return true;
  } else {
    return false;
  }
}
";

struct TempRepo(PathBuf);

impl TempRepo {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "codechisel-config-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, text: &str) -> &Self {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        self
    }

    fn config(&self, toml: &str) -> &Self {
        self.write(CONFIG_FILE_NAME, toml)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn git(&self, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
            ])
            .args(args)
            .current_dir(&self.0)
            .status()
            .expect("git must be installed");
        assert!(status.success(), "git {args:?} failed");
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rule_ids(report: &ScanReport) -> Vec<&str> {
    report
        .files
        .iter()
        .flat_map(|f| &f.findings)
        .map(|f| f.rule_id.as_str())
        .collect()
}

fn scanned_paths(report: &ScanReport) -> Vec<&str> {
    report.files.iter().map(|f| f.path.as_str()).collect()
}

fn config_error(repo: &TempRepo) -> String {
    match load_config(repo.path(), None) {
        Err(err @ ChiselError::InvalidConfig { .. }) => err.to_string(),
        other => panic!("expected InvalidConfig, got {other:?}"),
    }
}

#[test]
fn missing_file_yields_defaults_and_unchanged_results() {
    let repo = TempRepo::new("missing");
    repo.write("app.ts", SLOP_TS);

    let config = load_config(repo.path(), None).unwrap();
    assert_eq!(config, ChiselConfig::default());
    assert_eq!(config.thresholds.deep_nesting, 4);
    assert_eq!(config.thresholds.max_clean_passes, 5);
    assert_eq!(config.verify_timeout(), Duration::from_secs(30));
    assert_eq!(
        config.profile.utility_dirs,
        ["util", "utils", "helper", "helpers", "common", "shared"]
    );

    let implicit = scan_repo(repo.path(), &ScanScope::All).unwrap();
    let explicit = scan_repo_with_config(repo.path(), &ScanScope::All, &config).unwrap();
    assert_eq!(
        serde_json::to_value(&implicit.files).unwrap(),
        serde_json::to_value(&explicit.files).unwrap()
    );
    assert!(rule_ids(&implicit).contains(&"comment/divider-banner"));
}

#[test]
fn empty_file_is_valid_and_equals_defaults() {
    let repo = TempRepo::new("empty");
    repo.config("");
    assert_eq!(
        load_config(repo.path(), None).unwrap(),
        ChiselConfig::default()
    );
}

#[test]
fn full_config_round_trips_every_table() {
    let repo = TempRepo::new("full");
    repo.config(
        r#"
ignore = ["generated/**", "**/*.pb.ts"]

[rules]
"comment/narration" = "off"
"comment/emoji-noise" = "diagnostic"
"expr/redundant-bool" = "safe"
"complexity/deep-nesting" = "diagnostic"

[thresholds]
deep_nesting = 3
max_clean_passes = 2

[verify]
timeout_secs = 120

[profile]
utility_dirs = ["toolbox"]
"#,
    );
    let config = load_config(repo.path(), None).unwrap();
    assert_eq!(config.ignore, ["generated/**", "**/*.pb.ts"]);
    assert_eq!(config.rule_mode("comment/narration"), Some(RuleMode::Off));
    assert_eq!(
        config.rule_mode("comment/emoji-noise"),
        Some(RuleMode::Diagnostic)
    );
    assert_eq!(config.rule_mode("syntax/empty-block"), None);
    assert_eq!(config.thresholds.deep_nesting, 3);
    assert_eq!(config.thresholds.max_clean_passes, 2);
    assert_eq!(config.verify_timeout(), Duration::from_secs(120));
    assert_eq!(config.profile.utility_dirs, ["toolbox"]);
}

#[test]
fn rule_off_removes_findings_and_edits() {
    let repo = TempRepo::new("off");
    repo.write("app.ts", SLOP_TS)
        .config("[rules]\n\"comment/divider-banner\" = \"off\"\n");

    let report = scan_repo(repo.path(), &ScanScope::All).unwrap();
    let rules = rule_ids(&report);
    assert!(!rules.contains(&"comment/divider-banner"), "{rules:?}");
    assert!(rules.contains(&"comment/emoji-noise"), "{rules:?}");
    assert_eq!(report.total_findings, rules.len());

    clean_repo(repo.path(), &ScanScope::All, true, None).unwrap();
    let cleaned = fs::read_to_string(repo.path().join("app.ts")).unwrap();
    assert!(cleaned.starts_with("// ==========\n"), "{cleaned}");
    assert!(cleaned.contains("return age >= 18;"), "{cleaned}");
}

#[test]
fn safe_rule_downgraded_to_diagnostic_is_reported_but_never_applied() {
    let repo = TempRepo::new("downgrade");
    repo.write("app.ts", SLOP_TS)
        .config("[rules]\n\"expr/redundant-bool\" = \"diagnostic\"\n");

    let report = scan_repo(repo.path(), &ScanScope::All).unwrap();
    let finding = report.files[0]
        .findings
        .iter()
        .find(|f| f.rule_id == "expr/redundant-bool")
        .expect("downgraded rule is still reported");
    assert_eq!(finding.tier, Tier::Diagnostic);
    assert!(finding.edit.is_none());
    assert_eq!(
        report.safe_fixable + report.diagnostics,
        report.total_findings
    );
    assert!(report.diagnostics >= 1);

    let dry = clean_repo(repo.path(), &ScanScope::All, false, None).unwrap();
    assert!(!dry.rule_counts.contains_key("expr/redundant-bool"));
    clean_repo(repo.path(), &ScanScope::All, true, None).unwrap();
    let cleaned = fs::read_to_string(repo.path().join("app.ts")).unwrap();
    assert!(cleaned.contains("return true;"), "{cleaned}");
    assert!(!cleaned.contains("=========="), "{cleaned}");
}

#[test]
fn promoting_a_diagnostic_rule_to_safe_fails_closed() {
    for rule in KNOWN_RULES.iter().filter(|r| r.tier == Tier::Diagnostic) {
        let repo = TempRepo::new("promote");
        repo.write("app.ts", SLOP_TS)
            .config(&format!("[rules]\n\"{}\" = \"safe\"\n", rule.id));
        let message = config_error(&repo);
        assert!(message.contains(CONFIG_FILE_NAME), "{message}");
        assert!(
            message.contains(&format!("rules.\"{}\" = \"safe\"", rule.id)),
            "{message}"
        );
        assert!(message.contains("Tier 2 diagnostic"), "{message}");
        assert!(matches!(
            scan_repo(repo.path(), &ScanScope::All),
            Err(ChiselError::InvalidConfig { .. })
        ));
        assert!(clean_repo(repo.path(), &ScanScope::All, true, None).is_err());
        assert_eq!(
            fs::read_to_string(repo.path().join("app.ts")).unwrap(),
            SLOP_TS
        );
    }
}

#[test]
fn safe_rules_may_be_set_to_any_mode() {
    for rule in KNOWN_RULES.iter().filter(|r| r.tier == Tier::Safe) {
        for mode in ["off", "diagnostic", "safe"] {
            let repo = TempRepo::new("modes");
            repo.config(&format!("[rules]\n\"{}\" = \"{mode}\"\n", rule.id));
            load_config(repo.path(), None).unwrap();
        }
    }
}

#[test]
fn unknown_keys_rule_ids_and_values_are_rejected() {
    let cases = [
        ("colour = \"red\"\n", "colour"),
        ("[thresholds]\ndepth = 3\n", "depth"),
        ("[verify]\ncommand = \"npm test\"\n", "command"),
        ("[profile]\nutility = [\"x\"]\n", "utility"),
        ("[output]\nformat = \"json\"\n", "output"),
        (
            "[rules]\n\"comment/does-not-exist\" = \"off\"\n",
            "rules.\"comment/does-not-exist\": unknown rule ID",
        ),
        ("[rules]\n\"comment/narration\" = \"auto\"\n", "auto"),
        (
            "[rules]\n\"comment/narration\" = true\n",
            "comment/narration",
        ),
        ("ignore = \"generated/**\"\n", "ignore"),
    ];
    for (toml, needle) in cases {
        let repo = TempRepo::new("unknown");
        repo.config(toml);
        let message = config_error(&repo);
        assert!(message.contains(CONFIG_FILE_NAME), "{toml}: {message}");
        assert!(message.contains(needle), "{toml}: {message}");
    }
}

#[test]
fn malformed_toml_reports_the_location() {
    let repo = TempRepo::new("malformed");
    repo.config("[rules\n\"comment/narration\" = \"off\"\n");
    let message = config_error(&repo);
    assert!(message.contains(CONFIG_FILE_NAME), "{message}");
    assert!(message.contains("line 1"), "{message}");
}

#[test]
fn config_errors_never_echo_file_contents() {
    // A hard-linked or symlinked config could be any file, such as a credentials store.
    let repo = TempRepo::new("no-echo");
    repo.config("[default]\naws_access_key_id = AKIAEXAMPLESECRET123\n");
    let message = config_error(&repo);
    assert!(message.contains("line 2, column"), "{message}");
    assert!(!message.contains("AKIAEXAMPLESECRET123"), "{message}");
}

#[test]
fn a_root_config_that_links_outside_the_root_is_refused() {
    let outside = TempRepo::new("outside");
    outside.write("secrets.toml", "[rules]\n\"comment/narration\" = \"off\"\n");
    let repo = TempRepo::new("linked");
    let link = repo.path().join(CONFIG_FILE_NAME);
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(outside.path().join("secrets.toml"), &link);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(outside.path().join("secrets.toml"), &link);
    if linked.is_err() {
        // Windows only allows symlinks with Developer Mode or elevation.
        eprintln!("skipping: cannot create a symlink here");
        return;
    }
    let message = config_error(&repo);
    assert!(message.contains("outside the root"), "{message}");

    // An explicit --config path is the caller's choice and may live anywhere.
    let explicit = outside.path().join("secrets.toml");
    let config = load_config(repo.path(), Some(&explicit)).unwrap();
    assert_eq!(config.rule_mode("comment/narration"), Some(RuleMode::Off));

    // A link to another file inside the root is fine.
    repo.write(
        "ci/codechisel.toml",
        "[rules]\n\"comment/emoji-noise\" = \"off\"\n",
    );
    fs::remove_file(&link).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(repo.path().join("ci/codechisel.toml"), &link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(repo.path().join("ci/codechisel.toml"), &link).unwrap();
    let config = load_config(repo.path(), None).unwrap();
    assert_eq!(config.rule_mode("comment/emoji-noise"), Some(RuleMode::Off));
}

#[test]
fn out_of_range_values_are_rejected() {
    let cases = [
        (
            "[thresholds]\ndeep_nesting = 1\n",
            "thresholds.deep_nesting = 1",
        ),
        (
            "[thresholds]\ndeep_nesting = 13\n",
            "thresholds.deep_nesting = 13",
        ),
        (
            "[thresholds]\nmax_clean_passes = 0\n",
            "thresholds.max_clean_passes = 0",
        ),
        ("[thresholds]\ndeep_nesting = -1\n", "deep_nesting"),
        ("[verify]\ntimeout_secs = 0\n", "verify.timeout_secs"),
        ("ignore = [\"src/[a\"]\n", "ignore[0]"),
        ("ignore = [\"\"]\n", "ignore[0]"),
        (
            "[profile]\nutility_dirs = [\"shared/lib\"]\n",
            "profile.utility_dirs[0]",
        ),
    ];
    for (toml, needle) in cases {
        let repo = TempRepo::new("range");
        repo.config(toml);
        let message = config_error(&repo);
        assert!(message.contains(needle), "{toml}: {message}");
    }
    for depth in [2, 12] {
        let repo = TempRepo::new("range-ok");
        repo.config(&format!("[thresholds]\ndeep_nesting = {depth}\n"));
        load_config(repo.path(), None).unwrap();
    }
}

#[test]
fn explicit_config_path_overrides_root_file_and_must_exist() {
    let repo = TempRepo::new("explicit");
    repo.write("app.ts", SLOP_TS)
        .config("[rules]\n\"comment/narration\" = \"auto\"\n")
        .write(
            "ci/strict.toml",
            "[rules]\n\"comment/emoji-noise\" = \"off\"\n",
        );

    let explicit = repo.path().join("ci/strict.toml");
    let config = load_config(repo.path(), Some(&explicit)).unwrap();
    assert_eq!(config.rule_mode("comment/emoji-noise"), Some(RuleMode::Off));
    let report = scan_repo_with_config(repo.path(), &ScanScope::All, &config).unwrap();
    assert!(!rule_ids(&report).contains(&"comment/emoji-noise"));

    let missing = repo.path().join("ci/missing.toml");
    let err = load_config(repo.path(), Some(&missing)).unwrap_err();
    assert!(err.to_string().contains("missing.toml"), "{err}");
}

#[test]
fn ignore_globs_filter_every_discovery_scope() {
    let repo = TempRepo::new("ignore");
    repo.write("src/app.ts", SLOP_TS)
        .write("src/api.pb.ts", SLOP_TS)
        .write("generated/deep/client.ts", SLOP_TS)
        .write("vendored/lib.py", "# ==========\nx = 1\n")
        .config("ignore = [\"generated/**\", \"**/*.pb.ts\", \"/vendored/\"]\n");

    let all = scan_repo(repo.path(), &ScanScope::All).unwrap();
    assert_eq!(scanned_paths(&all), ["src/app.ts"]);

    let paths = scan_repo(
        repo.path(),
        &ScanScope::Paths(vec![
            PathBuf::from("src"),
            PathBuf::from("generated/deep/client.ts"),
            PathBuf::from("vendored"),
        ]),
    )
    .unwrap();
    assert_eq!(scanned_paths(&paths), ["src/app.ts"]);

    repo.git(&["init", "-q", "-b", "main"]);
    let diff = scan_repo(repo.path(), &ScanScope::GitDiff { base: None }).unwrap();
    assert_eq!(scanned_paths(&diff), ["src/app.ts"]);

    let dry = clean_repo(repo.path(), &ScanScope::All, false, None).unwrap();
    let cleaned: Vec<&str> = dry.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(cleaned, ["src/app.ts"]);
}

#[test]
fn ignore_globs_do_not_cross_directories_with_single_star() {
    let repo = TempRepo::new("star");
    repo.write("gen/a.ts", SLOP_TS)
        .write("gen/nested/b.ts", SLOP_TS)
        .write("other/gen/c.ts", SLOP_TS)
        .config("ignore = [\"gen/*.ts\"]\n");
    let report = scan_repo(repo.path(), &ScanScope::All).unwrap();
    assert_eq!(
        scanned_paths(&report),
        ["gen/nested/b.ts", "other/gen/c.ts"]
    );
}

#[test]
fn deep_nesting_threshold_is_configurable() {
    let src = "\
export function check(a: number, b: number) {
  if (a > 0) {
    if (b > 0) {
      return 1;
    }
  }
  return 0;
}
";
    let repo = TempRepo::new("nesting");
    repo.write("app.ts", src);
    let default = scan_repo(repo.path(), &ScanScope::All).unwrap();
    assert!(!rule_ids(&default).contains(&"complexity/deep-nesting"));

    repo.config("[thresholds]\ndeep_nesting = 2\n");
    let strict = scan_repo(repo.path(), &ScanScope::All).unwrap();
    let finding = strict.files[0]
        .findings
        .iter()
        .find(|f| f.rule_id == "complexity/deep-nesting")
        .expect("depth 2 reaches the configured threshold");
    assert!(
        finding.message.contains("(threshold: 2)"),
        "{}",
        finding.message
    );

    // The scoped threshold must not leak into later analyses on the same thread.
    let snippet =
        analyze_source_snippet("app.ts", src, codechisel_core::model::Language::TypeScript)
            .unwrap();
    assert!(
        snippet
            .iter()
            .all(|f| f.rule_id != "complexity/deep-nesting")
    );
}

#[test]
fn deep_nesting_threshold_applies_to_every_language() {
    let sources = [
        (
            "a.py",
            "def f(a, b):\n    if a:\n        if b:\n            return 1\n    return 0\n",
        ),
        (
            "a.go",
            "package p\n\nfunc f(a, b int) int {\n\tif a > 0 {\n\t\tif b > 0 {\n\t\t\treturn 1\n\t\t}\n\t}\n\treturn 0\n}\n",
        ),
        (
            "a.rs",
            "fn f(a: i32, b: i32) -> i32 {\n    if a > 0 {\n        if b > 0 {\n            return 1;\n        }\n    }\n    0\n}\n",
        ),
    ];
    let repo = TempRepo::new("nesting-langs");
    for (path, src) in sources {
        repo.write(path, src);
    }
    repo.config("[thresholds]\ndeep_nesting = 2\n");
    let report = scan_repo(repo.path(), &ScanScope::All).unwrap();
    for file in &report.files {
        assert!(
            file.findings
                .iter()
                .any(|f| f.rule_id == "complexity/deep-nesting"),
            "{}: {:?}",
            file.path,
            file.findings
        );
    }
    assert_eq!(report.files.len(), 3);
}

#[test]
fn max_clean_passes_bounds_the_fixpoint_loop() {
    // The `else` only becomes empty, and so removable, after pass 1 deletes its banner.
    let src = "\
export function run(flag: boolean): void {
  if (flag) {
    work();
  } else {
    // ==========
  }
}
";
    let repo = TempRepo::new("passes");
    repo.write("app.ts", src)
        .config("[thresholds]\nmax_clean_passes = 1\n");
    let one = clean_repo(repo.path(), &ScanScope::All, false, None).unwrap();
    assert_eq!(one.rule_counts.get("comment/divider-banner"), Some(&1));
    assert_eq!(one.rule_counts.get("syntax/empty-block"), None);

    repo.config("");
    let default = clean_repo(repo.path(), &ScanScope::All, false, None).unwrap();
    assert_eq!(default.rule_counts.get("comment/divider-banner"), Some(&1));
    assert_eq!(default.rule_counts.get("syntax/empty-block"), Some(&1));
}

#[test]
fn utility_dirs_control_reinvented_util_detection() {
    let repo = TempRepo::new("utility");
    repo.write(
        "src/toolbox/dates.ts",
        "export function formatDate(d: Date): string { return d.toISOString(); }\n",
    )
    .write(
        "src/features/report.ts",
        "function formatDate(d: Date): string { return d.toISOString(); }\nexport const x = formatDate(new Date());\n",
    );
    let scope = ScanScope::Paths(vec![PathBuf::from("src/features/report.ts")]);

    let default = scan_repo(repo.path(), &scope).unwrap();
    assert!(!rule_ids(&default).contains(&"duplication/reinvented-util"));

    repo.config("[profile]\nutility_dirs = [\"toolbox\"]\n");
    let custom = scan_repo(repo.path(), &scope).unwrap();
    assert!(rule_ids(&custom).contains(&"duplication/reinvented-util"));
    let conventions = get_repo_conventions(repo.path()).unwrap();
    assert_eq!(conventions.existing_utils.len(), 1);
    assert_eq!(conventions.existing_utils[0].file, "src/toolbox/dates.ts");

    repo.config("ignore = [\"src/toolbox\"]\n[profile]\nutility_dirs = [\"toolbox\"]\n");
    let ignored = scan_repo(repo.path(), &scope).unwrap();
    assert!(!rule_ids(&ignored).contains(&"duplication/reinvented-util"));
    assert!(
        get_repo_conventions(repo.path())
            .unwrap()
            .existing_utils
            .is_empty()
    );
}

#[test]
fn broken_config_fails_closed_for_every_root_api() {
    // `codechisel hook` relies on this error to fail open with `{}` (see the CLI hook tests).
    let repo = TempRepo::new("broken");
    repo.write("app.ts", SLOP_TS).config("this is = = not toml");
    let is_config_error = |err: ChiselError| matches!(err, ChiselError::InvalidConfig { .. });
    assert!(is_config_error(
        scan_repo(repo.path(), &ScanScope::All).unwrap_err()
    ));
    assert!(is_config_error(
        clean_repo(repo.path(), &ScanScope::All, true, None).unwrap_err()
    ));
    assert!(is_config_error(
        get_repo_conventions(repo.path()).unwrap_err()
    ));
    assert!(is_config_error(
        codechisel_core::verify_workspace(repo.path(), &ScanScope::All, None).unwrap_err()
    ));
    assert_eq!(
        fs::read_to_string(repo.path().join("app.ts")).unwrap(),
        SLOP_TS
    );
}

#[test]
fn every_emitted_rule_id_is_registered() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let report = scan_repo(&root, &ScanScope::Paths(vec![PathBuf::from("fixtures")])).unwrap();
    let mut seen: Vec<&str> = rule_ids(&report);
    seen.sort_unstable();
    seen.dedup();
    assert!(seen.len() >= 8, "{seen:?}");
    for id in seen {
        assert!(
            codechisel_core::config::known_rule(id).is_some(),
            "`{id}` is missing from KNOWN_RULES"
        );
    }
}

use codechisel_core::model::{Language, ScanScope};
use codechisel_core::{analyze_source_snippet, clean_repo, clean_source_snippet};
use std::fs;
use std::path::{Path, PathBuf};

fn fixture(path: &str) -> String {
    fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(path),
    )
    .unwrap()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("codechisel-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn snippet_clean_matches_dry_run_clean_repo_on_fixtures() {
    for (fixture_path, file, language) in [
        (
            "fixtures/ts_slop/sample.ts",
            "sample.ts",
            Language::TypeScript,
        ),
        ("fixtures/py_slop/sample.py", "sample.py", Language::Python),
    ] {
        let source = fixture(fixture_path);
        let dir = temp_dir("snippet-parity");
        fs::write(dir.join(file), &source).unwrap();

        let report = clean_repo(&dir, &ScanScope::Paths(vec![file.into()]), false, None).unwrap();
        let repo_file = &report.files[0];
        let snippet = clean_source_snippet(file, &source, language).unwrap();

        assert!(
            repo_file.edits_applied > 0,
            "{file}: fixture must be cleanable"
        );
        assert_eq!(snippet.file.diff, repo_file.diff, "{file}");
        assert_eq!(snippet.file.rule_counts, repo_file.rule_counts, "{file}");
        assert_eq!(snippet.file.edits_applied, repo_file.edits_applied);
        assert_eq!(snippet.file.lines_removed, repo_file.lines_removed);
        assert_eq!(snippet.file.lines_added, repo_file.lines_added);
        assert_eq!(snippet.file.bytes_saved, repo_file.bytes_saved);
        assert!(snippet.file.exports_preserved && snippet.file.skipped_reason.is_none());
        assert_eq!(
            snippet.cleaned.len() as i64,
            source.len() as i64 - repo_file.bytes_saved
        );
        assert_eq!(
            snippet.findings,
            analyze_source_snippet(file, &source, language).unwrap()
        );
        assert_eq!(fs::read_to_string(dir.join(file)).unwrap(), source);

        let again = clean_source_snippet(file, &snippet.cleaned, language).unwrap();
        assert_eq!(
            again.file.edits_applied, 0,
            "{file}: clean must be idempotent"
        );
        assert_eq!(again.cleaned, snippet.cleaned);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn snippet_clean_leaves_negative_controls_untouched() {
    for (path, language) in [
        ("fixtures/negative_controls/human.ts", Language::TypeScript),
        ("fixtures/negative_controls/human.py", Language::Python),
    ] {
        let source = fixture(path);
        let result = clean_source_snippet(path, &source, language).unwrap();
        assert!(result.findings.is_empty(), "{path}: {:?}", result.findings);
        assert_eq!(result.cleaned, source);
        assert_eq!(result.file.edits_applied, 0);
        assert!(result.file.diff.is_empty());
    }
}

#[test]
fn snippet_clean_fails_closed_on_syntax_errors() {
    let broken = "export function broken( { return ;;\n";
    let result = clean_source_snippet("broken.ts", broken, Language::TypeScript).unwrap();
    assert!(result.parse_errors > 0);
    assert!(result.findings.is_empty());
    assert_eq!(result.cleaned, broken);
    assert!(
        result
            .file
            .skipped_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("fail-closed"))
    );
}

#[test]
fn snippet_result_serializes_flat_json_for_the_playground() {
    let source = "export function isAdult(age: number): boolean {\n  if (age >= 18) {\n    return true;\n  } else {\n    return false;\n  }\n}\n";
    let result = clean_source_snippet("adult.ts", source, Language::TypeScript).unwrap();
    let json = serde_json::to_value(&result).unwrap();
    assert_eq!(json["language"], "type_script");
    assert_eq!(json["path"], "adult.ts");
    assert_eq!(json["rule_counts"]["expr/redundant-bool"], 1);
    assert!(
        json["cleaned"]
            .as_str()
            .unwrap()
            .contains("return age >= 18;")
    );
    assert!(json["diff"].as_str().unwrap().starts_with("--- a/adult.ts"));
}

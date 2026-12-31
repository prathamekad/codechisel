use codechisel_core::clean_source_snippet;
use codechisel_core::model::Language;
use codechisel_wasm::{clean_json, resolve_language, scan_json};
use serde_json::Value;
use std::fs;
use std::path::Path;

fn fixture(path: &str) -> String {
    fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(path),
    )
    .unwrap()
}

fn parse(json: Result<String, String>) -> Value {
    serde_json::from_str(&json.unwrap()).unwrap()
}

#[test]
fn resolves_languages_from_file_names_and_extensions() {
    for (name, file, language) in [
        (
            "handlers/users.ts",
            "handlers/users.ts",
            Language::TypeScript,
        ),
        (".tsx", "snippet.tsx", Language::Tsx),
        ("mjs", "snippet.mjs", Language::JavaScript),
        (" loader.py ", "loader.py", Language::Python),
        ("net/packet.c", "net/packet.c", Language::C),
        ("h", "snippet.h", Language::C),
        ("billing/pricing.cpp", "billing/pricing.cpp", Language::Cpp),
        (".hpp", "snippet.hpp", Language::Cpp),
        (
            "Services/OrderService.cs",
            "Services/OrderService.cs",
            Language::CSharp,
        ),
    ] {
        assert_eq!(
            resolve_language(name),
            Ok((file.to_string(), language)),
            "{name}"
        );
    }
    for name in ["", ".", "README.md", "rb"] {
        assert!(resolve_language(name).is_err(), "{name}");
    }
}

#[test]
fn clean_json_is_the_core_snippet_result_plus_tier_counts() {
    let source = fixture("fixtures/ts_slop/sample.ts");
    let report = parse(clean_json("sample.ts", &source));
    let core = clean_source_snippet("sample.ts", &source, Language::TypeScript).unwrap();

    assert_eq!(report["language"], "typescript");
    assert_eq!(report["path"], "sample.ts");
    assert_eq!(report["cleaned"], core.cleaned.as_str());
    assert_eq!(report["diff"], core.file.diff.as_str());
    assert_eq!(report["bytes_saved"], core.file.bytes_saved);
    assert_eq!(report["net_lines_saved"], core.file.net_lines_saved);
    assert_eq!(report["edits_applied"], core.file.edits_applied);
    let findings = report["findings"].as_array().unwrap();
    let safe = findings.iter().filter(|f| f["tier"] == "safe").count();
    assert_eq!(report["total_findings"], findings.len());
    assert_eq!(report["safe_fixable"], safe);
    assert_eq!(report["diagnostics"], findings.len() - safe);
    assert!(safe > 0 && findings.len() > safe);
}

#[test]
fn scan_json_reports_findings_and_fails_closed_on_parse_errors() {
    let source = fixture("fixtures/py_slop/sample.py");
    let report = parse(scan_json("sample.py", &source));
    assert_eq!(report["language"], "python");
    assert_eq!(report["parse_errors"], 0);
    assert!(report.get("parse_error_span").is_none());
    assert!(report["total_findings"].as_u64().unwrap() > 0);
    assert!(report.get("cleaned").is_none());

    let clean_valid = parse(clean_json("sample.py", &source));
    assert_eq!(clean_valid["parse_errors"], 0);
    assert!(clean_valid.get("parse_error_span").is_none());

    let broken = parse(scan_json(
        "broken.ts",
        "export function broken( { return ;;\n",
    ));
    assert!(broken["parse_errors"].as_u64().unwrap() > 0);
    assert_eq!(broken["parse_error_span"]["start_line"].as_u64(), Some(1));
    assert!(broken["parse_error_span"]["start_col"].as_u64().unwrap() >= 1);
    assert_eq!(broken["total_findings"], 0);
    let broken = parse(clean_json(
        "broken.ts",
        "export function broken( { return ;;\n",
    ));
    assert!(broken["parse_errors"].as_u64().unwrap() > 0);
    assert_eq!(broken["parse_error_span"]["start_line"].as_u64(), Some(1));
    assert!(broken["parse_error_span"]["start_col"].as_u64().unwrap() >= 1);
    assert!(
        broken["skipped_reason"]
            .as_str()
            .unwrap()
            .starts_with("fail-closed")
    );

    let err = scan_json("notes.rb", "puts 1").unwrap_err();
    assert!(err.contains("unsupported language"), "{err}");
}

#[test]
fn inline_suppressions_apply_in_scan_and_clean() {
    let unsuppressed = "export function isAdult(age: number): boolean {\n  if (age >= 18) {\n    return true;\n  } else {\n    return false;\n  }\n}\n";
    let baseline_scan = parse(scan_json("guard.ts", unsuppressed));
    assert!(baseline_scan["safe_fixable"].as_u64().unwrap() > 0);
    let baseline_clean = parse(clean_json("guard.ts", unsuppressed));
    assert!(baseline_clean["edits_applied"].as_u64().unwrap() > 0);
    assert_ne!(baseline_clean["cleaned"].as_str().unwrap(), unsuppressed);

    let suppressed = "export function isAdult(age: number): boolean {\n  // codechisel-ignore-next-line\n  if (age >= 18) {\n    return true;\n  } else {\n    return false;\n  }\n}\n";
    let scan = parse(scan_json("guard.ts", suppressed));
    assert_eq!(scan["parse_errors"], 0);
    assert_eq!(scan["total_findings"], 0);
    assert_eq!(scan["safe_fixable"], 0);
    assert!(scan.get("suppression_warnings").is_none());

    let warned = "// codechisel-ignore-next-line typo/rule\nexport const x = 1;\n";
    let scan_warn = parse(scan_json("warn.ts", warned));
    assert_eq!(scan_warn["total_findings"], 0);
    assert_eq!(
        scan_warn["suppression_warnings"][0]["unknown_tokens"][0],
        "typo/rule"
    );

    let clean = parse(clean_json("guard.ts", suppressed));
    assert_eq!(clean["parse_errors"], 0);
    assert_eq!(clean["total_findings"], 0);
    assert_eq!(clean["edits_applied"], 0);
    assert_eq!(clean["cleaned"].as_str().unwrap(), suppressed);
}

#[test]
fn wasm_build_excludes_native_core_features() {
    let manifest = fixture("crates/codechisel-wasm/Cargo.toml");
    assert!(manifest.contains(
        r#"codechisel-core = { path = "../codechisel-core", default-features = false }"#
    ));
}

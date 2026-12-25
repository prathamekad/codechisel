use codechisel_core::model::{Language, ScanScope};
use codechisel_core::{analyze_source_snippet, scan_repo};
use std::fmt::Write;
use std::fs;
use std::time::{Duration, Instant};

#[test]
fn scans_6500_else_if_branches_in_under_two_seconds() {
    let mut source = String::from("function classify(x: number) {\n");
    for i in 0..6500 {
        write!(source, "if (x === {i}) {{ return true; }}\nelse ").unwrap();
    }
    source.push_str("{ return false; }\n}\n");

    let root = std::env::temp_dir().join(format!("codechisel-chains-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::write(root.join("chain.ts"), source).unwrap();
    let start = Instant::now();
    let report = scan_repo(&root, &ScanScope::All).unwrap();
    let elapsed = start.elapsed();
    fs::remove_dir_all(root).unwrap();

    eprintln!("6,500-branch scan_repo: {elapsed:?}");
    assert_eq!(report.files_scanned, 1);
    assert_eq!(report.files_skipped, 0);
    assert_eq!(report.total_findings, 0, "{:?}", report.files);
    assert!(elapsed < Duration::from_secs(2), "scan took {elapsed:?}");
}

#[test]
fn functions_in_chain_branches_do_not_trigger_root_searches() {
    let mut source = String::from("function outer(x: number) {\n");
    for i in 0..1500 {
        write!(
            source,
            "if (x === {i}) {{ function inner() {{ return {i}; }} }}\nelse "
        )
        .unwrap();
    }
    source.push_str("{ /** Last. */ function last() { return fallback(); } }\n}\n");

    let start = Instant::now();
    let findings = analyze_source_snippet("chain.ts", &source, Language::TypeScript).unwrap();
    let elapsed = start.elapsed();
    eprintln!("1,500 branches with local functions: {elapsed:?}");
    assert_eq!(findings.len(), 2, "{findings:?}");
    assert_eq!(findings[0].rule_id, "docs/parroting-docstring");
    assert_eq!(findings[1].rule_id, "abstraction/single-use-wrapper");
    assert!(elapsed < Duration::from_secs(2), "scan took {elapsed:?}");
}

#[test]
fn nested_python_else_branches_do_not_rescan_a_long_elif_tail() {
    let mut source = String::from("def classify(x):\n");
    let mut indent = String::from("    ");
    for i in 0..80 {
        writeln!(source, "{indent}if x == {i}: return True\n{indent}else:").unwrap();
        indent.push(' ');
    }
    writeln!(source, "{indent}if x is None: return False").unwrap();
    for i in 80..2080 {
        writeln!(source, "{indent}elif x == {i}: return True").unwrap();
    }
    writeln!(source, "{indent}else: pass").unwrap();

    let start = Instant::now();
    let findings = analyze_source_snippet("chain.py", &source, Language::Python).unwrap();
    let elapsed = start.elapsed();
    eprintln!("Python nested else with 2,000 elif branches: {elapsed:?}");
    assert_eq!(findings.len(), 2, "{findings:?}");
    assert_eq!(findings[0].rule_id, "complexity/deep-nesting");
    assert!(findings[0].message.contains("depth 81 "));
    assert_eq!(findings[1].rule_id, "syntax/empty-block");
    assert!(elapsed < Duration::from_secs(2), "scan took {elapsed:?}");
}

#[test]
fn depth_is_reported_once_per_nested_function_not_its_parent() {
    let ts = r#"
function outer(x: number) {
    if (x) {
        function* inner() {
            if (x) {} else if (x > 0) {
                while (x) { if (x) { if (x) { yield x; } } }
            }
        }
    }
}
"#;
    let py = r#"
def outer(x):
    if x:
        def inner():
            if x: pass
            elif x > 0:
                while x:
                    if x:
                        if x: yield x
"#;
    for (file, source, lang) in [
        ("example.py", py, Language::Python),
        ("example.ts", ts, Language::TypeScript),
    ] {
        let findings = analyze_source_snippet(file, source, lang).unwrap();
        assert_eq!(findings.len(), 1, "{file}: {findings:?}");
        let finding = &findings[0];
        assert_eq!(finding.rule_id, "complexity/deep-nesting");
        assert!(finding.message.contains("`inner`"), "{file}: {finding:?}");
        assert!(finding.message.contains("depth 4 "), "{file}: {finding:?}");
    }
}

#[test]
fn only_uncommented_candidates_inside_chain_branches_are_editable() {
    let ts = r#"
function check(x: number) {
    if (x === 0) { return true; } else if (x > 0) {
        if (x === 1) { return true; } /* keep */ else { return false; }
        if (x === 2) { work(); } else { /* keep */ }
        if (x === 3) { work(); } /* keep */ else {}
        if (x === 4) { work(); } else {}
        if (x === 5) { return true; } else { return false; }
    }
}
"#;
    let py = r#"
def check(x):
    if x == 0: return True
    elif x > 0:
        if x is None: return True
        # invariant: keep this branch
        else: return False
        if x == 2: work()
        else: # pragma: no cover
            pass
        if x == 4: work()
        else: pass
        if x is not None: return True
        else: return False
"#;
    for (file, source, lang, expected) in [
        ("check.ts", ts, Language::TypeScript, "return x === 5;"),
        ("check.py", py, Language::Python, "return x is not None"),
    ] {
        let findings = analyze_source_snippet(file, source, lang).unwrap();
        let edits: Vec<_> = findings.iter().filter_map(|f| f.edit.as_ref()).collect();
        assert_eq!(edits.len(), 2, "{file}: {findings:?}");
        assert_eq!(edits[0].rule_id, "syntax/empty-block");
        assert!(edits[0].start_byte > source.find("== 4").unwrap());
        assert_eq!(edits[1].replacement, expected);
    }
}

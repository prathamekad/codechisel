//! Cross-file and scaling behavior specific to C, C++, and C#: resolving ambiguous `.h`
//! headers, looking inside include guards, and staying linear on generated code.

use codechisel_core::model::{FileStatus, Language, ScanReport, ScanScope};
use codechisel_core::{analyze_source_snippet, clean_repo, clean_source_snippet, scan_repo};
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Repo(PathBuf);

impl Repo {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let root =
            std::env::temp_dir().join(format!("codechisel-c-family-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, source) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
        }
        Self(root)
    }

    fn scan(&self) -> ScanReport {
        scan_repo(&self.0, &ScanScope::All).unwrap()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rules_in(report: &ScanReport, path: &str) -> Vec<String> {
    let file = report.files.iter().find(|f| f.path == path);
    file.map(|f| f.findings.iter().map(|x| x.rule_id.clone()).collect())
        .unwrap_or_default()
}

const CPP_HEADER: &str = "\
#pragma once
class Gate {
public:
    bool open(int level) const {
        if (level > 3) { return true; } else { return false; }
    }
};
";

#[test]
fn dot_h_headers_fall_back_to_cpp_only_when_c_cannot_parse_them() {
    let repo = Repo::new(
        "headers",
        &[
            ("gate.h", CPP_HEADER),
            ("plain.h", "int add(int a, int b);\n// ==========\nint x;\n"),
            ("broken.h", "class {{{ nope\n"),
        ],
    );
    let report = repo.scan();
    let file = |path: &str| report.files.iter().find(|f| f.path == path).unwrap();
    assert_eq!(file("gate.h").language, Language::Cpp);
    assert_eq!(file("gate.h").status, FileStatus::Scanned);
    assert_eq!(rules_in(&report, "gate.h"), ["expr/redundant-bool"]);
    assert_eq!(file("plain.h").language, Language::C);
    assert_eq!(file("broken.h").status, FileStatus::SkippedParseError);

    // Cleaning must keep using the resolved language on every pass and in the safety gate.
    let cleaned = clean_repo(&repo.0, &ScanScope::All, true, None).unwrap();
    assert_eq!(cleaned.files_modified, 2, "{cleaned:?}");
    let on_disk = fs::read_to_string(repo.0.join("gate.h")).unwrap();
    assert!(on_disk.contains("return level > 3;"), "{on_disk}");

    let snippet = clean_source_snippet("gate.h", CPP_HEADER, Language::C).unwrap();
    assert_eq!(snippet.language, Language::Cpp);
    assert_eq!(snippet.cleaned, on_disk);
    // A `.c` file is never ambiguous.
    let c_file = clean_source_snippet("gate.c", CPP_HEADER, Language::C).unwrap();
    assert_eq!(c_file.language, Language::C);
    assert!(c_file.parse_errors > 0);
}

#[test]
fn dot_h_headers_that_parse_as_c_by_accident_are_read_as_cpp() {
    let report = Repo::new(
        "namespace",
        &[
            ("src/utils/a.h", "namespace app {\n\nstruct A;\n\n}\n"),
            ("src/utils/b.h", "namespace app {\n\nstruct B;\n\n}\n"),
            ("legacy.h", "struct s { int class; };\n"),
        ],
    )
    .scan();
    for file in &report.files {
        let want = if file.path == "legacy.h" {
            Language::C
        } else {
            Language::Cpp
        };
        assert_eq!(file.language, want, "{}", file.path);
        assert!(file.findings.is_empty(), "{:?}", file.findings);
    }
    assert_eq!(report.files_scanned, 3);
}

#[test]
fn split_extern_c_guards_parse_and_keep_their_text() {
    let src = "\
#ifndef A_H
#define A_H
#ifdef __cplusplus
extern \"C\" {
#endif

// ==========
bool deep(int a);
static inline bool isBig(int a) {
    if (a > 9) { return true; } else { return false; }
}

#if defined(__cplusplus)
} /* extern \"C\" */
#endif
#endif
";
    for (file, lang) in [("a.h", Language::C), ("a.hpp", Language::Cpp)] {
        let result = clean_source_snippet(file, src, lang).unwrap();
        assert_eq!(result.parse_errors, 0, "{file}");
        assert_eq!(result.language, lang);
        let want = src.replace("// ==========\n", "").replace(
            "if (a > 9) { return true; } else { return false; }",
            "return a > 9;",
        );
        assert_eq!(result.cleaned, want, "{file}");
    }
    // A missing half stays a parse error instead of being papered over.
    let half = "#ifdef __cplusplus\nextern \"C\" {\n#endif\nint x;\n";
    let result = clean_source_snippet("a.h", half, Language::C).unwrap();
    assert!(result.parse_errors > 0);
}

#[test]
fn utilities_behind_include_guards_are_indexed_and_prototypes_are_not() {
    let repo = Repo::new(
        "utils",
        &[
            (
                "src/utils/time.hpp",
                "#ifndef TIME_HPP\n#define TIME_HPP\nnamespace t {\ninline int parse_duration(const char *s) { return s[0]; }\n}\n#endif\n",
            ),
            (
                "src/utils/text.h",
                "#ifndef TEXT_H\n#define TEXT_H\nint slugify_title(const char *s);\n#endif\n",
            ),
            (
                "src/utils/text.c",
                "#include \"text.h\"\nint slugify_title(const char *s) { return s[0]; }\n",
            ),
            (
                "src/utils/env_test.cc",
                "int raiseLimits(int n) { return n; }\n",
            ),
            ("src/env.cc", "int raiseLimits(int n) { return n + 1; }\n"),
            (
                "src/app.cpp",
                "int parse_duration(const char *s) { return s[1]; }\nint slugify_title(const char *s) { return s[1]; }\n",
            ),
        ],
    );
    let report = repo.scan();
    const DUP: &str = "duplication/reinvented-util";
    assert_eq!(rules_in(&report, "src/app.cpp"), [DUP, DUP]);
    assert_eq!(rules_in(&report, "src/env.cc"), [""; 0]);
    // A header prototype must not make its own definition a duplicate.
    assert_eq!(rules_in(&report, "src/utils/text.c"), [""; 0]);
}

#[test]
fn docs_inside_include_guards_are_checked() {
    let src = "#ifndef A_HPP\n#define A_HPP\n/// Gets the user.\nint getUser(int id) { return id; }\n#endif\n";
    let findings = analyze_source_snippet("a.hpp", src, Language::Cpp).unwrap();
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].rule_id, "docs/parroting-docstring");
}

#[test]
fn jumps_into_nested_blocks_and_case_breaks_are_not_unreachable() {
    for (file, lang) in [("a.c", Language::C), ("a.cpp", Language::Cpp)] {
        let count = |body: &str| {
            let src = format!("int f(int x) {{ {body} }}\n");
            analyze_source_snippet(file, &src, lang)
                .unwrap()
                .iter()
                .filter(|f| f.rule_id == "control/unreachable-code")
                .count()
        };
        assert_eq!(count("return x; run(x);"), 1, "{file}");
        assert_eq!(count("return x; break;"), 1, "{file}");
        assert_eq!(
            count("if (x) goto fail; return x; { fail: run(x); }"),
            0,
            "{file}"
        );
        assert_eq!(
            count("switch (x) { case 1: return x; break; default: return 0; }"),
            0,
            "{file}"
        );
        assert_eq!(
            count("switch (x) { case 1: return x; run(x); break; default: return 0; }"),
            1,
            "{file}"
        );
    }
}

#[test]
fn long_chains_stay_linear() {
    let mut chain = String::new();
    for i in 0..4000 {
        write!(chain, "if (x == {i}) {{ run(x); }}\nelse ").unwrap();
    }
    chain.push_str("{ stop(x); }\n");
    let sum = vec!["x"; 6000].join(" + ");
    let body = format!("int f(int x) {{\n{chain}return {sum};\n}}\n");
    for (file, lang, src) in [
        ("a.c", Language::C, body.clone()),
        ("a.cpp", Language::Cpp, body.clone()),
        ("A.cs", Language::CSharp, format!("class A {{\n{body}}}\n")),
    ] {
        let start = Instant::now();
        let findings = analyze_source_snippet(file, &src, lang).unwrap();
        let elapsed = start.elapsed();
        eprintln!("{file}: {elapsed:?}");
        assert!(findings.is_empty(), "{file}: {findings:?}");
        assert!(elapsed < Duration::from_secs(2), "{file} took {elapsed:?}");
    }
}

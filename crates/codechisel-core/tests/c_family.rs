//! Cross-file and scaling behavior specific to C, C++, and C#: resolving ambiguous `.h`
//! headers, looking inside include guards, and staying linear on generated code.

use codechisel_core::model::{FileStatus, Language, ScanReport, ScanScope, Tier};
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

/// Annotation macros masked to parse `src`; zero when it parses as written or not at all.
fn masked_macros(src: &str, language: Language) -> usize {
    codechisel_core::lang::parse_source(src, language)
        .unwrap()
        .masked_macros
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

const EXPORT_HEADER: &str = "\
#ifndef CACHE_H_
#define CACHE_H_
#include \"export.h\"

namespace store {

class LEVELDB_EXPORT Cache {
 public:
  FMT_CONSTEXPR Cache(int n) noexcept : n_(n) {}
  virtual ~Cache();
  bool Full(int level) const LOCKS_EXCLUDED(mu_) {
    if (level > 3) { return true; } else { return false; }
  }

 private:
  int n_ GUARDED_BY(mu_);
  int slots_[4] GUARDED_BY(mu_);
};

LEVELDB_EXPORT Cache* NewLRUCache(int capacity);
FMT_CONSTEXPR FMT_INLINE auto Twice(int v) -> int { return v * 2; }

}  // namespace store

#endif  // CACHE_H_
";

#[test]
fn annotation_macros_no_longer_skip_the_file_and_stay_byte_for_byte() {
    assert_eq!(masked_macros(EXPORT_HEADER, Language::Cpp), 8);
    for (file, lang) in [("cache.h", Language::C), ("cache.hpp", Language::Cpp)] {
        let result = clean_source_snippet(file, EXPORT_HEADER, lang).unwrap();
        assert_eq!(result.parse_errors, 0, "{file}");
        assert_eq!(result.language, Language::Cpp, "{file}");
        let want = EXPORT_HEADER.replace(
            "if (level > 3) { return true; } else { return false; }",
            "return level > 3;",
        );
        assert_eq!(result.cleaned, want, "{file}");
    }

    let repo = Repo::new("annotations", &[("include/cache.h", EXPORT_HEADER)]);
    let report = repo.scan();
    assert_eq!(report.files_skipped, 0, "{report:?}");
    assert_eq!(
        rules_in(&report, "include/cache.h"),
        ["expr/redundant-bool"]
    );
    let cleaned = clean_repo(&repo.0, &ScanScope::All, true, None).unwrap();
    assert_eq!(cleaned.files_modified, 1, "{cleaned:?}");
    let on_disk = fs::read_to_string(repo.0.join("include/cache.h")).unwrap();
    for kept in [
        "class LEVELDB_EXPORT Cache {",
        "FMT_CONSTEXPR Cache(int n) noexcept",
        "const LOCKS_EXCLUDED(mu_) {",
        "int n_ GUARDED_BY(mu_);",
        "LEVELDB_EXPORT Cache* NewLRUCache(int capacity);",
        "FMT_CONSTEXPR FMT_INLINE auto Twice",
    ] {
        assert!(on_disk.contains(kept), "{kept}\n{on_disk}");
    }
}

#[test]
fn c_calling_conventions_namespace_markers_and_trailing_attributes_parse() {
    let src = "\
#include <stdio.h>
FMT_BEGIN_NAMESPACE
int FMT_CAPI fmt_vformat(char* buffer, int size);
void log_line(const char* fmt, ...) __attribute__((format(printf, 1, 2)));
FMT_END_NAMESPACE

// ==========
int is_big(int a) {
    if (a > 9) { return 1; }
    return 0;
}
";
    assert_eq!(masked_macros(src, Language::C), 4);
    let result = clean_source_snippet("fmt.c", src, Language::C).unwrap();
    assert_eq!(result.parse_errors, 0);
    assert_eq!(result.cleaned, src.replace("// ==========\n", ""));
}

#[test]
fn real_syntax_errors_next_to_macros_still_fail_closed() {
    for (file, lang, src) in [
        (
            "broken.hpp",
            Language::Cpp,
            "class LEVELDB_EXPORT Cache {\n  int n_ GUARDED_BY(mu_);\n};\nint f( { return 1; }\n",
        ),
        (
            "broken.c",
            Language::C,
            "LEVELDB_EXPORT int open_db(int n);\nint g(int a) { return a +; }\n",
        ),
        (
            "unbalanced.cc",
            Language::Cpp,
            "FMT_BEGIN_NAMESPACE\nvoid f() LOCKS_EXCLUDED(mu_ {\n}\n",
        ),
    ] {
        let result = clean_source_snippet(file, src, lang).unwrap();
        assert!(result.parse_errors > 0, "{file}");
        assert_eq!(result.cleaned, src, "{file}");
    }

    let repo = Repo::new(
        "macro-broken",
        &[(
            "src/broken.cc",
            "LEVELDB_EXPORT int open_db(int n);\nint g(int a) { return a +; }\n",
        )],
    );
    let report = repo.scan();
    let file = &report.files[0];
    assert_eq!(file.status, FileStatus::SkippedParseError);
    assert!(file.parse_errors > 0);
    assert!(file.parse_error_span.is_some());
}

#[test]
fn macros_inside_function_bodies_are_never_masked() {
    // `if FMT_CONSTEXPR20 (...)` may expand to `if constexpr`, which Tier 1 rules must see,
    // and statement macros hide control flow, so these files stay skipped.
    for src in [
        "FMT_CONSTEXPR bool f(int a) {\n  if FMT_CONSTEXPR20 (a > 1) { return true; } else { return false; }\n}\n",
        "LEVELDB_EXPORT int g(int a) {\n  FMT_TRY { run(a); }\n  return a;\n}\n",
        "LEVELDB_EXPORT int h(int a) {\n  FMT_UNUSED int x = a;\n  return x;\n}\n",
    ] {
        let result = clean_source_snippet("body.cc", src, Language::Cpp).unwrap();
        assert!(result.parse_errors > 0, "{src}");
        assert_eq!(result.cleaned, src);
    }
}

#[test]
fn masked_files_keep_every_tier_one_macro_guard() {
    // The bool redefinition and the function-like macro stay visible to the rules, so the
    // branch is not rewritten even though the file only parses with masking.
    let src = "\
#define true 0
#define BIG(a) (a > 9)
LEVELDB_EXPORT int open_db(int n);
int f(int a) {
    if (a > 9) { return true; } else { return false; }
}
int g(int a) {
    if (BIG(a)) { return true; } else { return false; }
}
";
    assert_eq!(masked_macros(src, Language::C), 1);
    let result = clean_source_snippet("guards.c", src, Language::C).unwrap();
    assert_eq!(result.parse_errors, 0);
    assert_eq!(result.cleaned, src);
    let findings = analyze_source_snippet("guards.c", src, Language::C).unwrap();
    assert!(
        findings
            .iter()
            .all(|f| f.tier != codechisel_core::model::Tier::Safe),
        "{findings:?}"
    );
}

#[test]
fn files_that_parse_as_written_are_never_masked() {
    // `HANDLE` is a type here; masking it would turn the declaration into an assignment.
    let src = "typedef void *HANDLE;\nHANDLE h = 0;\nint is_big(int a) {\n    if (a > 9) { return 1; }\n    return 0;\n}\n";
    let parsed = codechisel_core::lang::parse_source(src, Language::C).unwrap();
    assert_eq!(parsed.parse_errors, 0);
    assert_eq!(parsed.masked_macros, 0);
    let declaration = parsed.tree.root_node().named_child(1).unwrap();
    assert_eq!(declaration.kind(), "declaration");
}

const MACROS_H: &str = "\
#pragma once
#define wrap(x) #x
#define flag 1 || other
#define Q 1 || other
#define spaced (x)
#define LIMIT 3
";

impl Repo {
    fn clean(&self) -> codechisel_core::model::CleanReport {
        clean_repo(&self.0, &ScanScope::All, true, None).unwrap()
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.0.join(path)).unwrap()
    }
}

#[test]
fn header_macros_from_other_files_block_c_rewrites() {
    let main = "\
#include <stdbool.h>
#include \"macros.h\"
int other = 2;
const char *wrapped(int a, int b) {
    return wrap((a > b) == true);
}
bool uses_flag(int x) {
    if (x == flag) { return true; } else { return false; }
}
bool uses_q(int x) {
    if (x == Q) { return true; } else { return false; }
}
bool compares_flag(void) {
    return flag == true;
}
bool plain(int a, int b) {
    return (a > b) == true;
}
bool ordinary(int limit) {
    const int spaced_out = 2;
    if (limit > spaced_out) { return true; } else { return false; }
}
";
    // Without the index, the snippet API cannot see `wrap` and `flag` are macros.
    let snippet = clean_source_snippet("src/main.c", main, Language::C).unwrap();
    assert!(!snippet.cleaned.contains("wrap((a > b) == true)"));
    assert!(!snippet.cleaned.contains("if (x == flag)"));

    let repo = Repo::new(
        "header-macros-c",
        &[("include/macros.h", MACROS_H), ("src/main.c", main)],
    );
    repo.clean();
    let cleaned = repo.read("src/main.c");
    for kept in [
        "return wrap((a > b) == true);",
        "if (x == flag) { return true; } else { return false; }",
        "if (x == Q) { return true; } else { return false; }",
        "return flag == true;",
    ] {
        assert!(cleaned.contains(kept), "{kept} was rewritten:\n{cleaned}");
    }
    assert_eq!(cleaned.matches("== true").count(), 2, "{cleaned}");
    assert!(cleaned.contains("return limit > spaced_out;"), "{cleaned}");
    assert_eq!(repo.read("include/macros.h"), MACROS_H);
}

#[test]
fn header_macros_from_other_files_block_cpp_rewrites() {
    let main = "\
#include \"macros.h\"
int other = 2;
const char *wrapped(int a, int b) {
    return wrap((a > b) == true);
}
bool uses_flag(int x) {
    if (x == flag) { return true; } else { return false; }
}
bool uses_q(int x) {
    if (x == Q) { return true; } else { return false; }
}
bool calls_spaced(int a, int b) {
    return spaced((a > b) == true);
}
bool plain(int a, int b) {
    return (a > b) == true;
}
bool ordinary(int limit) {
    if (limit > 2) { return true; } else { return false; }
}
";
    let snippet = clean_source_snippet("src/main.cpp", main, Language::Cpp).unwrap();
    assert!(!snippet.cleaned.contains("wrap((a > b) == true)"));

    let repo = Repo::new(
        "header-macros-cpp",
        &[("include/macros.hpp", MACROS_H), ("src/main.cpp", main)],
    );
    repo.clean();
    let cleaned = repo.read("src/main.cpp");
    for kept in [
        "return wrap((a > b) == true);",
        "if (x == flag) { return true; } else { return false; }",
        "if (x == Q) { return true; } else { return false; }",
    ] {
        assert!(cleaned.contains(kept), "{kept} was rewritten:\n{cleaned}");
    }
    // `#define spaced (x)` is object-like, so `spaced(...)` is not a macro call.
    assert!(!cleaned.contains("spaced((a > b) == true)"), "{cleaned}");
    assert_eq!(cleaned.matches("== true").count(), 1, "{cleaned}");
    assert!(cleaned.contains("return limit > 2;"), "{cleaned}");
}

#[test]
fn header_redefining_bool_literals_disables_bool_rewrites() {
    let main = "\
#include \"compat.h\"
int is_big(int a) {
    if (a > 9) { return true; } else { return false; }
}
";
    let repo = Repo::new(
        "header-bools",
        &[
            ("compat.h", "#define true 1\n#define false 0\n"),
            ("main.c", main),
        ],
    );
    repo.clean();
    assert_eq!(repo.read("main.c"), main);
}

#[test]
fn source_file_defines_and_unrelated_names_are_not_indexed() {
    // A `.c` file's own `#define`s are not visible to other files, and a header only blocks
    // the names it defines.
    let main = "\
bool ok(int x) {
    if (x > 1) { return true; } else { return false; }
}
";
    let repo = Repo::new(
        "header-scope",
        &[
            ("other.c", "#define x 1 || y\n"),
            ("util.h", "#define unrelated(a) #a\n"),
            ("main.c", main),
        ],
    );
    repo.clean();
    assert!(repo.read("main.c").contains("return x > 1;"));
}

/// Line numbers of findings that carry an edit, and of those that only report.
fn fixed_and_reported(file: &str, src: &str, lang: Language) -> (Vec<usize>, Vec<usize>) {
    let findings = analyze_source_snippet(file, src, lang).unwrap();
    let lines = |with_edit: bool| {
        findings
            .iter()
            .filter(|f| f.edit.is_some() == with_edit)
            .map(|f| f.span.start_line)
            .collect()
    };
    (lines(true), lines(false))
}

#[test]
fn csharp_var_locals_with_primitive_initializers_are_proven() {
    let src = "\
class P {
    bool A() { var n = 0; return (n == 0) == true; }
    bool B() { var limit = 10L; if (limit > 3) { return true; } else { return false; } }
    bool C(object o) { var k = (int)o; return (k < 5u) == true; }
    bool D() { var size = sizeof(int); return (size >= 4) == true; }
    bool E(int a, int b) { var less = a < b; var both = !less && (a != b); return (!both) == true; }
    bool F() { var c = 'x'; var neg = -2.5m; return (c == 'y' || neg < 0) == true; }
    bool G(object y) { var f = (bool)y; return (f && true) == false; }
    bool H() { for (var i = 0; i < 3; i++) { if ((i == 2) == true) { return true; } } return false; }
}
";
    let (fixed, reported) = fixed_and_reported("A.cs", src, Language::CSharp);
    assert_eq!(fixed, [2, 3, 4, 5, 6, 7, 8, 9], "reported: {reported:?}");
    let cleaned = clean_source_snippet("A.cs", src, Language::CSharp)
        .unwrap()
        .cleaned;
    assert!(cleaned.contains("return n == 0;"), "{cleaned}");
    assert!(cleaned.contains("return limit > 3;"), "{cleaned}");
    assert!(cleaned.contains("return !both;"), "{cleaned}");
}

#[test]
fn csharp_var_locals_without_provable_initializers_are_not_rewritten() {
    let src = "\
class N {
    Money x;
    bool A() { var x = GetValue(); return (x == 1) == true; }
    bool B(Foo obj) { var x = obj.Prop; return (x == 1) == true; }
    bool C() { var x = new Foo(); return (x == 1) == true; }
    bool D(bool flag) { var x = (bool?)flag; return (!x) == true; }
    bool E() { var x = (dynamic)1; return (x == 1) == true; }
    bool F(int? a, int b) { var x = a ?? b; return (x == 1) == true; }
    bool G() { var x = null; return (x == 1) == true; }
    bool H() { var x = default; return (x == 1) == true; }
    bool I(int n) { var x = (int?)n; return (x == 1) == true; }
    bool J() { var s = \"a\"; return (s == \"b\") == true; }
    bool K() { var y = Field < 2; return (!y) == true; }
    bool L() { { var x = 1; Use(x); } return (x == 1) == true; }
    bool M() { var x = 1; Func<bool> f = () => { return (x == 1) == true; }; return f(); }
    bool O() { var x = 1; Func<bool> f = delegate { return (x == 1) == true; }; return f(); }
    bool Q() { var x = 1; bool Local() { return (x == 1) == true; } return Local(); }
    void R() { var x = 1; Expression<Func<bool>> e = () => (x == 1) == true; }
    void S(IEnumerable<Money> ms) { var x = 1; var q = from x2 in ms where (x == 1) == true select x2; }
    bool T() { var x = 1; Debug.Assert((x == 1) == true); return false; }
}
";
    let (fixed, _) = fixed_and_reported("N.cs", src, Language::CSharp);
    assert!(fixed.is_empty(), "rewrote lines {fixed:?}");
}

#[test]
fn csharp_var_inference_is_off_when_the_file_names_a_type_var() {
    let body = "class P { bool A() { var n = 0; return (n == 0) == true; } }\n";
    for prefix in [
        "class var { }\n",
        "using var = Money;\n",
        "class G<var> { }\n",
        "class @var { }\n",
        "using @var = Money;\n",
    ] {
        let src = format!("{prefix}{body}");
        let (fixed, _) = fixed_and_reported("V.cs", &src, Language::CSharp);
        assert!(fixed.is_empty(), "{src}");
    }
    let (fixed, _) = fixed_and_reported("V.cs", body, Language::CSharp);
    assert_eq!(fixed, [1]);
}

#[test]
fn header_pointer_and_sizeof_comparisons_are_proven_builtin() {
    let src = "\
#include <stdbool.h>
#include <stddef.h>
static inline bool is_empty(const struct node *head) {
    if (head == NULL) { return true; } else { return false; }
}
static inline bool same(struct node *a, struct node *b) { return (a == b) == true; }
static inline bool set(Foo *p) { return (p != nullptr) == true; }
static inline bool zero(Foo **pp) { return (0 == *pp || pp == 0) == true; }
static inline bool fits(size_t n) { return (sizeof(struct node) <= n) == true; }
static inline bool wider(void) { return (sizeof(int) < sizeof(long)) == true; }
static inline bool local(void) { const Foo *q = lookup(); return (q != NULL) == true; }
static inline bool tagged(void) { struct node *q = first(); return (NULL == q) == true; }
";
    let (fixed, reported) = fixed_and_reported("inc/list.h", src, Language::C);
    // `*pp` is not a declared pointer, so line 8 is left alone.
    assert_eq!(fixed, [4, 6, 7, 9, 10, 11, 12], "reported: {reported:?}");
    let cleaned = clean_source_snippet("inc/list.h", src, Language::C)
        .unwrap()
        .cleaned;
    assert!(cleaned.contains("return head == NULL;"), "{cleaned}");
    assert!(cleaned.contains("return a == b;"), "{cleaned}");
    assert!(
        cleaned.contains("return sizeof(struct node) <= n;"),
        "{cleaned}"
    );
}

#[test]
fn header_values_shadowed_pointers_and_macros_are_not_rewritten() {
    let src = "\
#include <stdbool.h>
static inline bool values(Foo a, Foo b) { return (a == b) == true; }
static inline bool smart(MySmartPtr p) { return (p == NULL) == true; }
static inline bool shadowed(Foo *p) { { Foo p = make(); return (p == NULL) == true; } }
static inline bool untyped(void) { Foo *q; return (q == NULL) == true; }
static inline bool ordered(Foo *p, Foo *q) { return (p < q) == true; }
static inline bool deref(Foo *p) { return (*p == NULL) == true; }
static inline bool member(struct s *p) { return (p->next == NULL) == true; }
static inline bool funcptr(int (*fp)(void)) { return (fp == NULL) == true; }
static inline bool array(Foo *p[]) { return (p == NULL) == true; }
";
    let (fixed, _) = fixed_and_reported("inc/neg.h", src, Language::C);
    assert!(fixed.is_empty(), "rewrote lines {fixed:?}");
    let as_source = analyze_source_snippet("src/neg.c", src, Language::C).unwrap();
    assert!(as_source.iter().any(|f| f.edit.is_some()));

    // `NULL` redefined in this file as more than one value.
    let null_macro = "\
#include <stdbool.h>
#define NULL 0 + 1
static inline bool null_macro(Foo *p) { return (p == NULL) == true; }
";
    let (fixed, _) = fixed_and_reported("inc/null.h", null_macro, Language::C);
    assert!(fixed.is_empty(), "rewrote lines {fixed:?}");
}

#[test]
fn header_pointer_names_defined_as_macros_elsewhere_are_not_rewritten() {
    let list = "\
#include <stdbool.h>
#include \"aliases.h\"
static inline bool at_end(struct node *cur) { return (cur == NULL) == true; }
static inline bool unset(struct node *head) { return (head == nil) == true; }
static inline bool plain(struct node *n) { return (n == NULL) == true; }
";
    let repo = Repo::new(
        "header-pointer-macros",
        &[
            (
                "include/aliases.h",
                "#define cur list->head + 1\n#define nil 0 + 0\n",
            ),
            ("include/list.h", list),
        ],
    );
    repo.clean();
    let cleaned = repo.read("include/list.h");
    assert!(
        cleaned.contains("return (cur == NULL) == true;"),
        "{cleaned}"
    );
    assert!(
        cleaned.contains("return (head == nil) == true;"),
        "{cleaned}"
    );
    assert!(cleaned.contains("return n == NULL;"), "{cleaned}");
}

/// Multi-line `if`/`else` that `expr/redundant-bool` folds into one line, a standalone
/// narration comment that `comment/narration` deletes, and a same-line `== true`.
const LINE_SHIFTING_C: &str = "\
#include <stdbool.h>
bool big(int a) {
    // Check if a is big
    if (a > 9) {
        return true;
    } else {
        return false;
    }
}
bool positive(int a) {
    return (a > 0) == true;
}
";

fn line_count(text: &str) -> usize {
    text.matches('\n').count()
}

/// Asserts the guard kept every line in place and still applied the same-line fix.
fn assert_lines_kept(original: &str, cleaned: &str) {
    assert_eq!(line_count(cleaned), line_count(original), "{cleaned}");
    assert!(cleaned.contains("// Check if a is big"), "{cleaned}");
    assert!(cleaned.contains("    if (a > 9) {\n"), "{cleaned}");
    assert!(!cleaned.contains("== true"), "{cleaned}");
    assert!(cleaned.contains("return a > 0;"), "{cleaned}");
}

#[test]
fn files_without_line_observers_clean_normally() {
    let result = clean_source_snippet("plain.c", LINE_SHIFTING_C, Language::C).unwrap();
    assert!(
        !result.cleaned.contains("// Check if a is big"),
        "{}",
        result.cleaned
    );
    assert!(
        result.cleaned.contains("return a > 9;"),
        "{}",
        result.cleaned
    );
    assert!(line_count(&result.cleaned) < line_count(LINE_SHIFTING_C));
}

#[test]
fn line_observing_c_and_cpp_files_keep_line_numbers() {
    let cases = [
        (
            "direct.c",
            Language::C,
            "int here(void) { return __LINE__; }\n",
        ),
        (
            "define.c",
            Language::C,
            "#define LOG(m) log_at(__LINE__, (m))\n",
        ),
        (
            "direct.cpp",
            Language::Cpp,
            "int here() { return __LINE__; }\n",
        ),
        (
            "define.cpp",
            Language::Cpp,
            "#define HERE \\\n    __LINE__\n",
        ),
    ];
    for (file, lang, tail) in cases {
        let src = format!("{LINE_SHIFTING_C}{tail}");
        let findings = analyze_source_snippet(file, &src, lang).unwrap();
        for rule in ["comment/narration", "expr/redundant-bool"] {
            let finding = findings.iter().find(|f| f.rule_id == rule);
            let finding = finding.unwrap_or_else(|| panic!("{file}: no {rule}"));
            assert_eq!(finding.tier, Tier::Diagnostic, "{file}: {rule}");
            assert!(finding.edit.is_none(), "{file}: {rule}");
            assert!(finding.message.contains("line numbers"), "{file}: {rule}");
        }
        let compare = findings
            .iter()
            .find(|f| f.rule_id == "expr/bool-literal-compare")
            .unwrap_or_else(|| panic!("{file}: no bool-literal-compare"));
        assert_eq!(compare.tier, Tier::Safe, "{file}");

        let result = clean_source_snippet(file, &src, lang).unwrap();
        assert_lines_kept(&src, &result.cleaned);
        assert!(result.cleaned.ends_with(tail), "{file}");
    }
}

#[test]
fn line_observers_in_comments_or_strings_do_not_block_cleaning() {
    let cases = [
        ("comment.c", Language::C, "// logs __LINE__ elsewhere\n"),
        ("block.cpp", Language::Cpp, "/* __LINE__ */\n"),
        (
            "string.c",
            Language::C,
            "const char *name = \"__LINE__\";\n",
        ),
        (
            "define.c",
            Language::C,
            "#define NAME \"__LINE__\" /* __LINE__ */\n",
        ),
    ];
    for (file, lang, tail) in cases {
        let src = format!("{LINE_SHIFTING_C}{tail}");
        let result = clean_source_snippet(file, &src, lang).unwrap();
        assert!(
            result.cleaned.contains("return a > 9;"),
            "{file}: {}",
            result.cleaned
        );
        assert!(!result.cleaned.contains("// Check if a is big"), "{file}");
    }
}

const LINE_SHIFTING_CS: &str = "\
using System.Runtime.CompilerServices;
class Gate {
    bool Big(int a) {
        // Check if a is big
        if (a > 9) {
            return true;
        } else {
            return false;
        }
    }
    bool Positive(int a) {
        return (a > 0) == true;
    }
";

#[test]
fn csharp_caller_line_number_keeps_line_numbers() {
    for (attribute, observes) in [
        ("[CallerLineNumber]", true),
        (
            "[System.Runtime.CompilerServices.CallerLineNumberAttribute]",
            true,
        ),
        ("[CallerMemberName]", false),
    ] {
        let src = format!("{LINE_SHIFTING_CS}    void Log({attribute} int line = 0) {{}}\n}}\n");
        let result = clean_source_snippet("Gate.cs", &src, Language::CSharp).unwrap();
        if observes {
            assert_eq!(line_count(&result.cleaned), line_count(&src), "{attribute}");
            assert!(
                result.cleaned.contains("// Check if a is big"),
                "{attribute}"
            );
            assert!(
                result.cleaned.contains("        if (a > 9) {\n"),
                "{attribute}"
            );
        } else {
            assert!(
                result.cleaned.contains("return a > 9;"),
                "{}",
                result.cleaned
            );
        }
        assert!(
            result.cleaned.contains("return a > 0;"),
            "{}",
            result.cleaned
        );
    }

    let src = format!(
        "{LINE_SHIFTING_CS}    string Name = \"CallerLineNumber\"; // CallerLineNumberAttribute\n}}\n"
    );
    let result = clean_source_snippet("Gate.cs", &src, Language::CSharp).unwrap();
    assert!(
        result.cleaned.contains("return a > 9;"),
        "{}",
        result.cleaned
    );
}

#[test]
fn header_macro_reading_line_guards_its_users_and_config_cannot_reenable() {
    let main = format!("#include \"log.h\"\n{LINE_SHIFTING_C}void note(void) {{ LOG(\"x\"); }}\n");
    let repo = Repo::new(
        "line-observers",
        &[
            (
                "include/log.h",
                "#pragma once\n#define LOG(m) log_at(__LINE__, (m))\n",
            ),
            ("src/main.c", &main),
            (
                ".codechisel.toml",
                "[rules]\n\"expr/redundant-bool\" = \"safe\"\n\"comment/narration\" = \"safe\"\n",
            ),
        ],
    );
    let report = repo.scan();
    let file = report
        .files
        .iter()
        .find(|f| f.path == "src/main.c")
        .unwrap();
    let bool_finding = file
        .findings
        .iter()
        .find(|f| f.rule_id == "expr/redundant-bool")
        .unwrap();
    assert_eq!(bool_finding.tier, Tier::Diagnostic);
    assert!(
        bool_finding.message.contains("`LOG`"),
        "{}",
        bool_finding.message
    );

    repo.clean();
    assert_lines_kept(&main, &repo.read("src/main.c"));
}

#[test]
fn header_line_observers_reach_macros_that_call_them_from_other_headers() {
    let main =
        format!("#include \"info.h\"\n{LINE_SHIFTING_C}void note(void) {{ LOG_INFO(\"x\"); }}\n");
    let repo = Repo::new(
        "line-observers-transitive",
        &[
            ("include/info.h", "#define LOG_INFO(m) LOG(1, m)\n"),
            (
                "include/log.h",
                "#define LOG(l, m) log_at(l, __LINE__, m)\n",
            ),
            ("src/main.c", &main),
        ],
    );
    repo.clean();
    assert_lines_kept(&main, &repo.read("src/main.c"));
}

#[test]
fn masked_macros_that_read_the_line_still_guard_the_file() {
    let main = format!("class REGISTER_AT(__LINE__) Widget {{}};\n{LINE_SHIFTING_C}");
    assert!(masked_macros(&main, Language::Cpp) > 0);
    let repo = Repo::new("line-observers-masked", &[("src/main.cpp", &main)]);
    repo.clean();
    assert_lines_kept(&main, &repo.read("src/main.cpp"));
}

#[test]
fn null_defined_as_anything_but_a_null_literal_blocks_pointer_rewrites() {
    let list = "\
#include <stdbool.h>
static inline bool plain(struct node *n) { return (n == NULL) == true; }
";
    let repo = Repo::new(
        "header-null-object",
        &[
            ("include/null.h", "#define NULL (make_null())\n"),
            ("include/list.h", list),
        ],
    );
    repo.clean();
    let cleaned = repo.read("include/list.h");
    assert!(cleaned.contains("return (n == NULL) == true;"), "{cleaned}");

    let in_file = "\
#include <stdbool.h>
#define NULL (make_null())
static inline bool plain(struct node *n) { return (n == NULL) == true; }
";
    let (fixed, _) = fixed_and_reported("inc/null.h", in_file, Language::C);
    assert!(fixed.is_empty(), "rewrote lines {fixed:?}");

    let literal = "\
#include <stdbool.h>
#define NULL ((void*)0)
static inline bool plain(struct node *n) { return (n == NULL) == true; }
";
    let (fixed, _) = fixed_and_reported("inc/null.h", literal, Language::C);
    assert_eq!(fixed, [3]);
}

#[test]
fn header_index_reads_non_utf8_and_template_headers() {
    let main = "\
#include <stdbool.h>
bool a(int x) {
    if (x == flag) { return true; } else { return false; }
}
bool b(int x) {
    if (x == inl_flag) { return true; } else { return false; }
}
bool c(int x) {
    if (x > 2) { return true; } else { return false; }
}
";
    let repo = Repo::new(
        "header-lossy",
        &[
            ("include/detail.inl", "#define inl_flag 1 || other\n"),
            ("src/main.c", main),
        ],
    );
    fs::write(
        repo.0.join("include/legacy.h"),
        b"/* (c) \xA9 Acme */\n#define flag 1 || other\n",
    )
    .unwrap();
    repo.clean();
    let cleaned = repo.read("src/main.c");
    assert!(cleaned.contains("if (x == flag)"), "{cleaned}");
    assert!(cleaned.contains("if (x == inl_flag)"), "{cleaned}");
    assert!(cleaned.contains("return x > 2;"), "{cleaned}");
}

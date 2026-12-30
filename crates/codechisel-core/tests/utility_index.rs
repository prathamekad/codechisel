use codechisel_core::{get_repo_conventions, model::ScanScope, scan_repo};
use std::{fs, path::PathBuf};

struct Repo(PathBuf);

impl Repo {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("codechisel-{label}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, file: &str, source: &str) {
        let path = self.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn excludes_test_paths_and_generic_directories() {
    let repo = Repo::new("util-paths");
    let py = "def load_data():\n    return 1\n";
    for path in [
        "test/utils.py",
        "tests/utils.py",
        "src/__tests__/utils.py",
        "spec/utils.py",
        "fixtures/utils.py",
        "test_utils.py",
        "utils/data_test.py",
        "lib/app.py",
        "scripts/app.py",
        "utils/__init__.py",
    ] {
        repo.write(path, py);
    }
    let ts = "export function loadData() { return 1; }\n";
    for path in [
        "utils/data.test.ts",
        "helpers/data.spec.tsx",
        "lib/route.ts",
        "utils/routes.ts",
        "utils/index.ts",
        "helpers/main.ts",
        "scripts/route.ts",
    ] {
        repo.write(path, ts);
    }
    repo.write(
        "lib/dateUtils.ts",
        "export function formatDate() { return 1; }\n",
    );
    repo.write("report.py", py);
    repo.write("report.ts", ts);
    let scope = ScanScope::Paths(vec!["report.py".into(), "report.ts".into()]);
    let report = scan_repo(&repo.0, &scope).unwrap();
    assert_eq!(report.files_scanned, 2);
    assert_eq!(report.diagnostics, 0, "{:?}", report.files);
    let profile = get_repo_conventions(&repo.0).unwrap();
    assert_eq!(
        profile.existing_utils.len(),
        1,
        "{:?}",
        profile.existing_utils
    );
    assert_eq!(profile.existing_utils[0].name, "formatDate");
}

#[test]
fn excludes_generic_entrypoint_lifecycle_and_http_names() {
    let repo = Repo::new("util-names");
    let source: String = [
        "main", "Init", "setup", "teardown", "run", "handler", "index", "render", "get", "POST",
        "Put", "patch", "delete", "HEAD", "options", "pOsT",
    ]
    .iter()
    .map(|name| format!("def {name}():\n    return 1\n"))
    .collect();
    repo.write("utils.py", &source);
    repo.write("app.py", &source);
    let report = scan_repo(&repo.0, &ScanScope::Paths(vec!["app.py".into()])).unwrap();
    assert_eq!(report.files_scanned, 1);
    assert_eq!(report.diagnostics, 0);
    assert!(
        get_repo_conventions(&repo.0)
            .unwrap()
            .existing_utils
            .is_empty()
    );
}

#[test]
fn utility_budget_is_independent_of_style_sample() {
    let repo = Repo::new("late-util");
    for n in 0..450 {
        repo.write(&format!("app/{n}.ts"), "export const x = 1;\n");
    }
    let source = "export function formatDate(d: Date) { return d.toISOString(); }\n";
    repo.write("utils/date.ts", source);
    repo.write("report.ts", source);

    let report = scan_repo(&repo.0, &ScanScope::Paths(vec!["report.ts".into()])).unwrap();
    assert!(report.files[0].findings.iter().any(|f| f.rule_id == "duplication/reinvented-util" && f.message.contains("formatDate")));
    let profile = get_repo_conventions(&repo.0).unwrap();
    assert_eq!(profile.files_sampled, 400);
    assert_eq!(profile.existing_utils.len(), 1);
    assert_eq!(profile.existing_utils[0].name, "formatDate");
}

/// `(name, file, line)` of every indexed utility, in report order.
fn indexed(repo: &Repo) -> Vec<(String, String, usize)> {
    get_repo_conventions(&repo.0)
        .unwrap()
        .existing_utils
        .into_iter()
        .map(|u| (u.name, u.file, u.line))
        .collect()
}

/// Names of the functions in `file` reported as duplicates of an indexed utility.
fn reinvented(repo: &Repo, file: &str) -> Vec<String> {
    let report = scan_repo(&repo.0, &ScanScope::Paths(vec![file.into()])).unwrap();
    assert_eq!(report.files_scanned, 1);
    report.files[0]
        .findings
        .iter()
        .filter(|f| f.rule_id == "duplication/reinvented-util")
        .map(|f| f.message.split('`').nth(1).unwrap().to_string())
        .collect()
}

#[test]
fn kmp_module_and_source_set_names_are_not_utility_dirs() {
    let repo = Repo::new("util-kmp");
    let source = "package com.app\n\nfun formatPrice(cents: Long): String = \"$cents\"\n";
    for path in [
        "shared/src/commonMain/kotlin/com/app/data/Prices.kt",
        "sharedUi/src/jvmSharedMain/kotlin/com/app/ui/Prices.kt",
        "common/src/main/java/com/app/data/Prices.kt",
        "shared/src/commonTest/kotlin/com/app/utils/TestPrices.kt",
        "app/src/androidTest/java/com/app/utils/TestPrices.kt",
        "app/src/testFixtures/kotlin/com/app/utils/FixturePrices.kt",
    ] {
        repo.write(path, source);
    }
    assert_eq!(indexed(&repo), []);

    let strings = "shared/src/commonMain/kotlin/com/app/utils/Strings.kt";
    repo.write(
        strings,
        "package com.app.utils\n\nfun slugify(s: String): String = s\n",
    );
    let pkg_util = "packages/utils/src/date.ts";
    repo.write(
        pkg_util,
        "export function formatDate(d: Date): string { return d.toISOString(); }\n",
    );
    assert_eq!(
        indexed(&repo),
        [
            ("formatDate".into(), pkg_util.into(), 1),
            ("slugify".into(), strings.into(), 3),
        ]
    );
}

#[test]
fn package_roots_named_shared_or_common_are_utility_dirs_outside_the_jvm() {
    let repo = Repo::new("util-monorepo");
    let ts = |name: &str| format!("export function {name}() {{ return 1; }}\n");
    let expected = [
        ("crates/common/src/fmt.rs", "format_bytes"),
        ("packages/shared/src/dates.ts", "formatDate"),
        ("packages/utils/src/strings.ts", "slugify"),
        ("src/utils/abTest/variant.ts", "pickVariant"),
        ("utils/src/app.rs", "clamp_width"),
    ];
    for (path, name) in expected {
        let source = if path.ends_with(".rs") {
            format!("pub fn {name}() -> u8 {{\n    1\n}}\n")
        } else {
            ts(name)
        };
        repo.write(path, &source);
    }
    assert_eq!(
        indexed(&repo),
        expected.map(|(path, name)| (name.to_string(), path.to_string(), 1))
    );
}

#[test]
fn explicit_shared_utility_dir_covers_kmp_module_roots() {
    let repo = Repo::new("util-explicit-shared");
    let file = "shared/src/commonMain/kotlin/com/app/data/Prices.kt";
    repo.write(
        file,
        "package com.app\n\nfun formatPrice(cents: Long): String = \"$cents\"\n",
    );
    assert_eq!(indexed(&repo), []);
    repo.write(
        ".codechisel.toml",
        "[profile]\nutility_dirs = [\"shared\"]\n",
    );
    assert_eq!(indexed(&repo), [("formatPrice".into(), file.into(), 3)]);
}

#[test]
fn kotlin_expect_and_actual_functions_are_not_reinvented_utils() {
    let repo = Repo::new("util-expect-actual");
    repo.write(
        "src/utils/Strings.kt",
        "package utils\n\nfun slugify(s: String): String = s\n",
    );
    let file = "src/app/Slugs.kt";
    for (declaration, expected) in [
        ("fun slugify(s: String): String = s", 1),
        ("expect fun slugify(s: String): String", 0),
        ("actual fun slugify(s: String): String = s", 0),
        ("internal actual fun slugify(s: String): String = s", 0),
    ] {
        repo.write(file, &format!("package app\n\n{declaration}\n"));
        assert_eq!(reinvented(&repo, file).len(), expected, "{declaration}");
    }
}

#[test]
fn java_overloads_are_indexed_once() {
    let repo = Repo::new("util-overloads");
    let file = "src/utils/Strings.java";
    repo.write(
        file,
        "public final class Strings {\n    public static String slugify(String s) { return s; }\n    public static String slugify(String s, int max) { return s; }\n    public static String clamp(String s) { return s; }\n}\n",
    );
    assert_eq!(
        indexed(&repo),
        [
            ("clamp".into(), file.into(), 4),
            ("slugify".into(), file.into(), 2),
        ]
    );
}

#[test]
fn generic_verbs_are_not_indexed_but_specific_names_are() {
    let repo = Repo::new("util-verbs");
    let source: String = [
        "clear",
        "load",
        "Save",
        "parse",
        "lookup",
        "snapshot",
        "hashCode",
        "toString",
        "isEmpty",
        "loadData",
        "parseDate",
        "formatDate",
        "slugify",
        "debounce",
        "clamp",
    ]
    .iter()
    .map(|name| format!("export function {name}() {{ return 1; }}\n"))
    .collect();
    repo.write("utils/misc.ts", &source);
    repo.write("app.ts", &source);
    let specific = [
        "loadData",
        "parseDate",
        "formatDate",
        "slugify",
        "debounce",
        "clamp",
    ];
    assert_eq!(reinvented(&repo, "app.ts"), specific);
    assert_eq!(indexed(&repo).len(), specific.len());
}

#[test]
fn only_static_and_top_level_jvm_functions_are_compared() {
    let repo = Repo::new("util-jvm-scope");
    repo.write(
        "src/utils/Strings.kt",
        "package utils\n\nfun slugify(s: String): String = s\n",
    );
    repo.write(
        "src/app/Post.java",
        "class Post {\n    String slugify(String s) { return s; }\n    static class Slugs {\n        private static String slugify(String s, int max) { return s; }\n    }\n}\n",
    );
    assert_eq!(reinvented(&repo, "src/app/Post.java"), ["slugify"]);

    let method = "    fun slugify(s: String): String {\n        return s\n    }\n";
    for (owner, expected) in [
        ("class Post", 0),
        ("interface Post", 0),
        ("object Post", 1),
        ("class Post {\n    companion object", 1),
        ("object Post {\n    class Inner", 0),
    ] {
        let close = "}\n".repeat(owner.matches('{').count() + 1);
        repo.write(
            "src/app/Post.kt",
            &format!("package app\n\n{owner} {{\n{method}{close}"),
        );
        assert_eq!(
            reinvented(&repo, "src/app/Post.kt").len(),
            expected,
            "{owner}"
        );
    }
    repo.write(
        "src/app/Post.kt",
        &format!("package app\n\n{method}\nval post = object : Slugger {{\n{method}}}\n"),
    );
    assert_eq!(reinvented(&repo, "src/app/Post.kt"), ["slugify"]);
}

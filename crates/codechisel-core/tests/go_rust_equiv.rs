//! Seeded generators emit hundreds of Go and Rust programs full of the slop the Tier 1
//! rules target, interleaved with constructs they must leave alone. Each corpus is cleaned
//! and checked for parse errors, export drift, lost protected comments, and a non-idempotent
//! second pass. When `rustc` or `go` is on PATH, both versions are also compiled and run,
//! and their stdout must match byte for byte.

use codechisel_core::clean_repo;
use codechisel_core::lang::{extract_public_exports, parse_source};
use codechisel_core::model::{CleanReport, Language, ScanScope};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROGRAMS: usize = 500;
const SEED: u64 = 0xC0DE_C415_E1A5_7001;

const TIER1_RULES: &[&str] = &[
    "comment/divider-banner",
    "comment/emoji-noise",
    "comment/narration",
    "expr/redundant-bool",
    "syntax/empty-block",
];

/// SplitMix64: tiny, dependency-free, and identical on every platform.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn small(&mut self) -> i64 {
        self.below(5) as i64 - 2
    }
}

#[derive(Default)]
struct Source {
    text: String,
    /// Exact lines the cleaner must never remove or alter.
    keep: Vec<String>,
}

impl Source {
    fn line(&mut self, line: impl AsRef<str>) {
        self.text.push_str(line.as_ref());
        self.text.push('\n');
    }

    fn keep(&mut self, line: impl AsRef<str>) {
        self.keep.push(line.as_ref().to_string());
        self.line(line);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Go,
    Rust,
}

#[derive(Clone, Copy)]
enum Next {
    If,
    Let,
    For,
    Return,
}

/// Optional comment above a statement: matching narration, a decorative emoji, or a
/// comment that must survive.
fn statement_comment(src: &mut Source, rng: &mut Rng, indent: &str, next: Next, lang: Lang) {
    match rng.below(10) {
        0..=2 => {
            let narration = match next {
                Next::If => "Check if the inputs match",
                Next::Let => "Initialize the value",
                Next::For => "Loop through the values",
                Next::Return => "Return the result",
            };
            src.line(format!("{indent}// {narration}"));
        }
        3 => src.line(format!("{indent}// 🚀 Compute the next step")),
        4 => src.keep(format!(
            "{indent}// TODO: tune this threshold before launch."
        )),
        5 => src.keep(format!(
            "{indent}// The bound must stay inclusive because callers rely on it."
        )),
        6 => match lang {
            Lang::Rust => src.keep(format!(
                "{indent}// SAFETY: no unsafe code is involved in this branch."
            )),
            Lang::Go => src.keep(format!("{indent}//nolint:gocritic // explicit on purpose")),
        },
        _ => {}
    }
}

fn banner(src: &mut Source, rng: &mut Rng, k: usize) {
    if !rng.chance(30) {
        return;
    }
    src.line("// ==========================================");
    src.keep(format!("// Section {k} helpers"));
    src.line("// ==========================================");
    src.line("");
}

fn bool_pair(rng: &mut Rng) -> (&'static str, &'static str) {
    if rng.chance(50) {
        ("true", "false")
    } else {
        ("false", "true")
    }
}

fn maybe_parens(rng: &mut Rng, expr: String) -> String {
    if rng.chance(35) {
        format!("({expr})")
    } else {
        expr
    }
}

fn condition(rng: &mut Rng, depth: usize, lang: Lang) -> String {
    if depth == 0 || rng.chance(45) {
        let n = rng.small();
        return match (rng.below(12), lang) {
            (0, _) => "a > b".to_string(),
            (1, _) => "a < b".to_string(),
            (2, _) => "a == b".to_string(),
            (3, _) => "a != b".to_string(),
            (4, Lang::Rust) => "a % 3 == 0".to_string(),
            (4, Lang::Go) => "a%3 == 0".to_string(),
            (5, Lang::Rust) => "b % 2 != 0".to_string(),
            (5, Lang::Go) => "b%2 != 0".to_string(),
            (6, Lang::Rust) => format!("a + b >= {n}"),
            (6, Lang::Go) => format!("a+b >= {n}"),
            (7, Lang::Rust) => format!("a - b <= {n}"),
            (7, Lang::Go) => format!("a-b <= {n}"),
            (8, Lang::Rust) => format!("a.abs() < {}", n + 3),
            (8, Lang::Go) => format!("a*b > {n}"),
            (9, _) => "!(a == b)".to_string(),
            // A method call alone is not a provable boolean, so its `if` must survive.
            (10, Lang::Rust) => "b.is_positive()".to_string(),
            (10, Lang::Go) => "a >= 0".to_string(),
            _ => bool_pair(rng).0.to_string(),
        };
    }
    let op = if rng.chance(50) { "&&" } else { "||" };
    let left = condition(rng, depth - 1, lang);
    let left = maybe_parens(rng, left);
    let right = condition(rng, depth - 1, lang);
    let right = maybe_parens(rng, right);
    format!("{left} {op} {right}")
}

fn loop_condition(rng: &mut Rng, lang: Lang) -> &'static str {
    match (rng.below(4), lang) {
        (0, Lang::Rust) => "i % 2 == 0",
        (0, Lang::Go) => "i%2 == 0",
        (1, _) => "i > a",
        (2, Lang::Rust) => "i + b > 1",
        (2, Lang::Go) => "i+b > 1",
        _ => "i == b",
    }
}

fn rust_doc(src: &mut Source, rng: &mut Rng, k: usize) {
    match rng.below(6) {
        0 => src.keep(format!(
            "/// Returns whether rule {k} holds for the inputs."
        )),
        1 => {
            src.keep(format!("/// 🚀 Fast path for rule {k}."));
            src.keep("/// ==========");
        }
        2 => {
            src.keep(format!("/// Checks rule {k}."));
            src.keep("///");
            src.keep("/// # Examples");
            src.keep("/// ```");
            src.keep("/// assert!(\"🚀 ok\".len() > 2);");
            src.keep("/// ```");
        }
        3 => {
            src.keep(format!("/// Rule {k} applies the partner threshold."));
            src.line("#[inline]");
        }
        _ => {}
    }
}

fn rust_fn(src: &mut Source, rng: &mut Rng, vis: &str, name: &str) {
    let (t, f) = bool_pair(rng);
    let cond = condition(rng, 2, Lang::Rust);
    match rng.below(8) {
        0 => {
            src.line(format!("{vis}fn {name}(a: i64, b: i64) -> bool {{"));
            statement_comment(src, rng, "    ", Next::If, Lang::Rust);
            src.line(format!("    if {cond} {{"));
            src.line(format!("        return {t};"));
            src.line("    } else {");
            src.line(format!("        return {f};"));
            src.line("    }");
        }
        1 => {
            src.line(format!("{vis}fn {name}(a: i64, b: i64) -> bool {{"));
            statement_comment(src, rng, "    ", Next::If, Lang::Rust);
            src.line(format!("    if {cond} {{ {t} }} else {{ {f} }}"));
        }
        2 => {
            src.line(format!("{vis}fn {name}(a: i64, b: i64) -> bool {{"));
            statement_comment(src, rng, "    ", Next::Let, Lang::Rust);
            src.line(format!("    let r = if {cond} {{ {t} }} else {{ {f} }};"));
            src.line("    r");
        }
        3 => {
            src.line(format!("{vis}fn {name}(a: i64, b: i64) -> bool {{"));
            src.line(format!(
                "    let check = |x: i64| if x > b {{ {t} }} else {{ {f} }};"
            ));
            src.line(format!(
                "    check(a) && take(if {cond} {{ true }} else {{ false }})"
            ));
        }
        4 => {
            src.line(format!("{vis}fn {name}(a: i64, b: i64) -> i64 {{"));
            statement_comment(src, rng, "    ", Next::Let, Lang::Rust);
            src.line("    let mut total = 0;");
            statement_comment(src, rng, "    ", Next::For, Lang::Rust);
            src.line("    for i in 0..4 {");
            src.line(format!("        if {} {{", loop_condition(rng, Lang::Rust)));
            src.line("            total += i;");
            src.line("        } else {");
            src.line("        }");
            src.line("    }");
            src.line(format!("    if {cond} {{"));
            src.line("        total += 10;");
            src.line("    } else {}");
            src.line("    if a > 0 {");
            src.line("        total += 1;");
            src.line("    } else if b > 0 {");
            src.line("        total += 2;");
            src.line("    } else {}");
            src.line("    total");
        }
        5 => {
            // Every branch here is outside what the rules may rewrite.
            let other = condition(rng, 1, Lang::Rust);
            src.line(format!("{vis}fn {name}(a: i64, b: i64) -> bool {{"));
            src.line("    let maybe = if a > b { Some(a) } else { None };");
            src.line("    let mut hits = 0;");
            src.line(format!(
                "    let unit = if {cond} {{ hits += 1; }} else {{}};"
            ));
            src.line("    let _ = unit;");
            src.line(format!("    let flag = {other};"));
            src.line("    let first = if let Some(v) = maybe { v > hits } else { false };");
            src.line("    let second = if flag { true } else { false };");
            src.line("    first || second");
        }
        6 => {
            src.line(format!("{vis}fn {name}(a: i64, b: i64) -> bool {{"));
            src.line("    let inner = |x: i64| -> bool {");
            src.line("        if x > b {");
            src.line(format!("            return {t};"));
            src.line("        } else {");
            src.line(format!("            return {f};"));
            src.line("        }");
            src.line("    };");
            src.line(format!("    if {cond} {{"));
            src.keep("        // The partner contract requires this explicit branch.");
            src.line("        return inner(a);");
            src.line("    } else {");
            src.line("        return false;");
            src.line("    }");
        }
        _ => {
            src.line(format!("{vis}fn {name}(a: i64, b: i64) -> i64 {{"));
            src.line("    // 🚀 Compute the value");
            src.line("    let value = a * 2 + b;");
            statement_comment(src, rng, "    ", Next::Let, Lang::Rust);
            src.line(format!("    let result = value - {};", rng.small()));
            statement_comment(src, rng, "    ", Next::Return, Lang::Rust);
            src.line("    return result;");
        }
    }
    src.line("}");
}

fn rust_program(id: usize, rng: &mut Rng) -> Source {
    let mut src = Source::default();
    if rng.chance(25) {
        src.keep(format!("//! 🚀 Generated program {id}."));
        src.keep("//! ==========");
        src.line("");
    }
    src.line("fn take(v: bool) -> bool {");
    src.line("    v");
    src.line("}");

    let count = 3 + rng.below(4);
    for k in 0..count {
        src.line("");
        banner(&mut src, rng, k);
        if rng.chance(20) {
            src.keep(format!("pub const LIMIT_{k}: i64 = {};", rng.small()));
            src.line("");
        }
        rust_doc(&mut src, rng, k);
        let vis = ["", "pub ", "pub(crate) "][rng.below(3)];
        rust_fn(&mut src, rng, vis, &format!("f{k}"));
    }

    let placeholders = vec!["{:?}"; count].join(" ");
    let calls: Vec<String> = (0..count).map(|k| format!("f{k}(a, b)")).collect();
    src.line("");
    src.line("pub fn run(out: &mut Vec<String>) {");
    src.line("    for a in -3..=3i64 {");
    src.line("        for b in -3..=3i64 {");
    src.line(format!(
        "            out.push(format!(\"{id} {{a}} {{b}} {placeholders}\", {}));",
        calls.join(", ")
    ));
    src.line("        }");
    src.line("    }");
    src.line("}");
    src
}

fn rust_main(programs: usize) -> String {
    let mut main = String::from("#![allow(warnings)]\n");
    for id in 0..programs {
        writeln!(main, "mod p{id};").unwrap();
    }
    main.push_str("\nfn main() {\n    let mut out = Vec::new();\n");
    for id in 0..programs {
        writeln!(main, "    p{id}::run(&mut out);").unwrap();
    }
    main.push_str("    println!(\"{}\", out.join(\"\\n\"));\n}\n");
    main
}

fn go_fn(src: &mut Source, rng: &mut Rng, id: usize, name: &str) {
    let (t, f) = bool_pair(rng);
    let cond = condition(rng, 2, Lang::Go);
    match rng.below(9) {
        0 => {
            src.line(format!("func {name}(a, b int) bool {{"));
            statement_comment(src, rng, "\t", Next::If, Lang::Go);
            src.line(format!("\tif {cond} {{"));
            src.line(format!("\t\treturn {t}"));
            src.line("\t} else {");
            src.line(format!("\t\treturn {f}"));
            src.line("\t}");
        }
        1 => {
            src.line(format!("func {name}(a, b int) bool {{"));
            statement_comment(src, rng, "\t", Next::If, Lang::Go);
            src.line(format!("\tif {cond} {{"));
            src.line(format!("\t\treturn {t}"));
            src.line("\t}");
            src.line(format!("\treturn {f}"));
        }
        2 => {
            src.line(format!("func {name}(a, b int) bool {{"));
            src.line(format!("\tif {cond} {{ return {t} }}; return {f}"));
        }
        3 => {
            src.line(format!("func {name}(a, b int) int {{"));
            statement_comment(src, rng, "\t", Next::Let, Lang::Go);
            src.line("\ttotal := 0");
            statement_comment(src, rng, "\t", Next::For, Lang::Go);
            src.line("\tfor i := 0; i < 4; i++ {");
            src.line(format!("\t\tif {} {{", loop_condition(rng, Lang::Go)));
            src.line("\t\t\ttotal += i");
            src.line("\t\t} else {");
            src.line("\t\t}");
            src.line("\t}");
            src.line(format!("\tif {cond} {{"));
            src.line("\t\ttotal += 10");
            src.line("\t} else {}");
            src.line("\tif a > 0 {");
            src.line("\t\ttotal++");
            src.line("\t} else if b > 0 {");
            src.line("\t\ttotal += 2");
            src.line("\t} else {");
            src.line("\t}");
            src.line("\treturn total");
        }
        4 => {
            // Named bool types and `if` initializers must keep their branches.
            src.line(format!("func {name}(a, b int) bool {{"));
            src.line(format!("\tvar flag {name}Flag = {cond}"));
            src.line(format!("\tif d := a - b; d > {} {{", rng.small()));
            src.line(format!("\t\treturn {t}"));
            src.line("\t} else if flag {");
            src.line("\t\treturn true");
            src.line("\t} else {");
            src.line("\t\treturn false");
            src.line("\t}");
            src.line("}");
            // Declared after the function so a preceding `//go:noinline` stays attached to it.
            src.line("");
            src.line(format!("type {name}Flag bool"));
            return;
        }
        5 => {
            src.line(format!("func {name}(a, b int) int {{"));
            src.line("\t// 🚀 Compute the value");
            src.line("\tvalue := a*2 + b");
            statement_comment(src, rng, "\t", Next::Let, Lang::Go);
            src.line(format!("\tresult := value - {}", rng.below(3)));
            statement_comment(src, rng, "\t", Next::Return, Lang::Go);
            src.line("\treturn result");
        }
        6 => {
            src.line(format!("func {name}(a, b int) bool {{"));
            src.keep("\t//nolint:gocritic");
            src.line(format!("\tok := {cond}"));
            src.keep("\t// Output:");
            src.keep(format!("\t// 🚀 {id}"));
            src.keep("\t// ==========");
            src.line("\treturn ok");
        }
        7 => {
            src.line(format!("func {name}(a, b int) bool {{"));
            src.line(format!("\tif {cond} {{"));
            src.keep("\t\t// The partner contract requires this explicit branch.");
            src.line(format!("\t\treturn {t}"));
            src.line("\t}");
            src.line(format!("\treturn {f}"));
        }
        _ => {
            // Rebinding `true` locally switches the rule off for the whole file.
            if rng.chance(25) {
                src.line(format!("func {name}(a, b int) bool {{"));
                src.line("\ttrue := a > b");
                src.line("\tif true {");
                src.line("\t\treturn true");
                src.line("\t}");
                src.line("\treturn false");
            } else {
                src.line(format!("func {name}(a, b int) bool {{"));
                src.line(format!("\treturn {cond}"));
            }
        }
    }
    src.line("}");
}

fn go_program(id: usize, rng: &mut Rng) -> Source {
    let mut src = Source::default();
    src.line("package main");
    src.line("");
    src.line("import \"fmt\"");

    let count = 3 + rng.below(4);
    let mut names = Vec::new();
    for k in 0..count {
        src.line("");
        banner(&mut src, rng, k);
        let exported = rng.chance(50);
        let name = if exported {
            format!("P{id}F{k}")
        } else {
            format!("p{id}f{k}")
        };
        match (exported, rng.below(4)) {
            (true, 0) => src.keep(format!("// {name} reports whether rule {k} holds.")),
            (true, 1) => {
                src.keep(format!("// 🚀 {name} is the fast path."));
                src.keep("// Check if the inputs match");
            }
            (false, 0) => src.line(format!("// {name} applies rule {k}.")),
            _ => {}
        }
        if rng.chance(15) {
            src.keep("//go:noinline");
        }
        go_fn(&mut src, rng, id, &name);
        names.push(name);
    }

    let calls: Vec<String> = names.iter().map(|n| format!("{n}(a, b)")).collect();
    src.line("");
    src.line(format!("func p{id}Run() {{"));
    src.line("\tfor a := -3; a <= 3; a++ {");
    src.line("\t\tfor b := -3; b <= 3; b++ {");
    src.line(format!(
        "\t\t\tfmt.Println({id}, a, b, {})",
        calls.join(", ")
    ));
    src.line("\t\t}");
    src.line("\t}");
    src.line("}");
    src
}

fn go_main(programs: usize) -> String {
    let mut main = String::from("package main\n\nfunc main() {\n");
    for id in 0..programs {
        writeln!(main, "\tp{id}Run()").unwrap();
    }
    main.push_str("}\n");
    main
}

struct Workspace {
    root: PathBuf,
    before: PathBuf,
    after: PathBuf,
}

impl Workspace {
    fn new(label: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("codechisel-equiv-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let before = root.join("before");
        let after = root.join("after");
        fs::create_dir_all(&before).unwrap();
        fs::create_dir_all(&after).unwrap();
        Self {
            root,
            before,
            after,
        }
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.before.join(name), text).unwrap();
        fs::write(self.after.join(name), text).unwrap();
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn assert_clean_is_safe(
    language: Language,
    dir: &Path,
    programs: &[(String, Source)],
) -> CleanReport {
    for (name, program) in programs {
        let parsed = parse_source(&program.text, language).unwrap();
        assert_eq!(
            parsed.parse_errors, 0,
            "generator emitted unparsable {name}:\n{}",
            program.text
        );
    }

    let report = clean_repo(dir, &ScanScope::All, true, None).unwrap();
    eprintln!(
        "{language:?}: {} of {} files rewritten, edits per rule {:?}",
        report.files_modified,
        programs.len(),
        report.rule_counts
    );
    assert!(!report.rolled_back);
    let skipped: Vec<_> = report
        .files
        .iter()
        .filter_map(|f| f.skipped_reason.as_ref().map(|r| (&f.path, r)))
        .collect();
    assert!(skipped.is_empty(), "rewrites were refused: {skipped:?}");
    for rule in TIER1_RULES {
        assert!(
            report.rule_counts.contains_key(*rule),
            "{rule} never fired: {:?}",
            report.rule_counts
        );
    }

    for (name, program) in programs {
        let cleaned = fs::read_to_string(dir.join(name)).unwrap();
        let after = parse_source(&cleaned, language).unwrap();
        assert_eq!(after.parse_errors, 0, "{name} no longer parses:\n{cleaned}");
        let before = parse_source(&program.text, language).unwrap();
        assert_eq!(
            extract_public_exports(&program.text, &before.tree, language),
            extract_public_exports(&cleaned, &after.tree, language),
            "{name} changed its exports:\n{cleaned}"
        );
        let lines: HashSet<&str> = cleaned.lines().collect();
        for kept in &program.keep {
            assert!(
                lines.contains(kept.as_str()),
                "{name} lost {kept:?}:\n{cleaned}"
            );
        }
    }

    let second = clean_repo(dir, &ScanScope::All, true, None).unwrap();
    assert_eq!(
        second.total_edits, 0,
        "second pass was not a no-op: {:?}",
        second.rule_counts
    );
    report
}

fn assert_same_output(language: &str, before: &str, after: &str) {
    if before == after {
        return;
    }
    let first_diff = before.lines().zip(after.lines()).position(|(x, y)| x != y);
    panic!(
        "{language} runtime output diverged after cleaning (first differing line: {first_diff:?}, {} vs {} lines)",
        before.lines().count(),
        after.lines().count()
    );
}

fn tool_works(program: &OsString, version_flag: &str) -> bool {
    Command::new(program)
        .arg(version_flag)
        .output()
        .is_ok_and(|out| out.status.success())
}

fn run_binary(exe: &Path) -> String {
    let run = Command::new(exe).output().unwrap();
    assert!(run.status.success(), "{} failed", exe.display());
    String::from_utf8(run.stdout).unwrap()
}

fn rust_output(dir: &Path, rustc: &OsString, entry: &str) -> String {
    let exe = dir.join(format!("equiv{}", std::env::consts::EXE_SUFFIX));
    let build = Command::new(rustc)
        .current_dir(dir)
        .args([
            "--edition",
            "2021",
            "-C",
            "opt-level=0",
            "-C",
            "debuginfo=0",
            "-A",
            "warnings",
            "-o",
        ])
        .arg(&exe)
        .arg(entry)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "rustc failed in {}:\n{}",
        dir.display(),
        String::from_utf8_lossy(&build.stderr)
    );
    run_binary(&exe)
}

fn go_build(dir: &Path, go: &OsString, exe: Option<&Path>) {
    let mut cmd = Command::new(go);
    cmd.current_dir(dir)
        .env("CGO_ENABLED", "0")
        .env("GOTOOLCHAIN", "local")
        .arg("build");
    if let Some(exe) = exe {
        cmd.arg("-o").arg(exe);
    }
    let build = cmd.arg(".").output().unwrap();
    assert!(
        build.status.success(),
        "go build failed in {}:\n{}",
        dir.display(),
        String::from_utf8_lossy(&build.stderr)
    );
}

fn rustc() -> Option<OsString> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    if tool_works(&rustc, "--version") {
        Some(rustc)
    } else {
        eprintln!("rustc is not on PATH; skipping Rust runtime parity");
        None
    }
}

fn go() -> Option<OsString> {
    let go = OsString::from("go");
    if tool_works(&go, "version") {
        Some(go)
    } else {
        eprintln!("go is not on PATH; skipping Go runtime parity");
        None
    }
}

#[test]
fn generated_rust_programs_clean_safely_and_keep_runtime_behavior() {
    let ws = Workspace::new("rust");
    let mut rng = Rng(SEED);
    let programs: Vec<(String, Source)> = (0..PROGRAMS)
        .map(|id| (format!("p{id}.rs"), rust_program(id, &mut rng)))
        .collect();
    for (name, program) in &programs {
        ws.write(name, &program.text);
    }
    ws.write("main.rs", &rust_main(PROGRAMS));

    let report = assert_clean_is_safe(Language::Rust, &ws.after, &programs);
    assert!(report.files_modified >= PROGRAMS / 2, "{report:?}");

    if let Some(rustc) = rustc() {
        let before = rust_output(&ws.before, &rustc, "main.rs");
        let after = rust_output(&ws.after, &rustc, "main.rs");
        assert_eq!(before.lines().count(), PROGRAMS * 49);
        assert_same_output("Rust", &before, &after);
    }
}

#[test]
fn generated_go_programs_clean_safely_and_keep_runtime_behavior() {
    let ws = Workspace::new("go");
    let mut rng = Rng(SEED ^ 0x60);
    let programs: Vec<(String, Source)> = (0..PROGRAMS)
        .map(|id| (format!("p{id}.go"), go_program(id, &mut rng)))
        .collect();
    for (name, program) in &programs {
        ws.write(name, &program.text);
    }
    ws.write("main.go", &go_main(PROGRAMS));
    ws.write("go.mod", "module equiv\n\ngo 1.18\n");

    let report = assert_clean_is_safe(Language::Go, &ws.after, &programs);
    assert!(report.files_modified >= PROGRAMS / 2, "{report:?}");

    if let Some(go) = go() {
        let exe = |dir: &Path| dir.join(format!("equiv{}", std::env::consts::EXE_SUFFIX));
        go_build(&ws.before, &go, Some(&exe(&ws.before)));
        go_build(&ws.after, &go, Some(&exe(&ws.after)));
        let before = run_binary(&exe(&ws.before));
        let after = run_binary(&exe(&ws.after));
        assert_eq!(before.lines().count(), PROGRAMS * 49);
        assert_same_output("Go", &before, &after);
    }
}

#[test]
fn slop_fixtures_still_build_and_behave_the_same_after_cleaning() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let read = |path: &str| {
        fs::read_to_string(fixtures.join(path))
            .unwrap()
            .replace("\r\n", "\n")
    };

    let rust = Workspace::new("fixture-rust");
    rust.write("sample.rs", &read("rust_slop/sample.rs"));
    rust.write(
        "main.rs",
        r#"#![allow(warnings)]
mod sample;

fn main() {
    let mut flags = std::collections::HashMap::new();
    flags.insert("A1".to_string(), true);
    flags.insert("b2".to_string(), false);
    for count in 0..8 {
        println!("{}", sample::is_low_stock(count));
    }
    println!("{}", sample::format_item_label(" Widget ", " A1 "));
    for sku in ["A1", "b2", "c3"] {
        println!("{}", sample::restock_total(&[1, 4, 12, 9], &flags, sku));
    }
}
"#,
    );
    let cleaned = clean_repo(&rust.after, &ScanScope::All, true, None).unwrap();
    assert_eq!(cleaned.files_modified, 1, "{cleaned:?}");
    if let Some(rustc) = rustc() {
        let before = rust_output(&rust.before, &rustc, "main.rs");
        let after = rust_output(&rust.after, &rustc, "main.rs");
        assert_same_output("Rust fixture", &before, &after);
    }

    let go_ws = Workspace::new("fixture-go");
    go_ws.write("sample.go", &read("go_slop/sample.go"));
    go_ws.write("go.mod", "module orders\n\ngo 1.18\n");
    let cleaned = clean_repo(&go_ws.after, &ScanScope::All, true, None).unwrap();
    assert_eq!(cleaned.files_modified, 1, "{cleaned:?}");
    if let Some(go) = go() {
        go_build(&go_ws.before, &go, None);
        go_build(&go_ws.after, &go, None);
    }
}

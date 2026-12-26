//! Seeded generators emit hundreds of Java and Kotlin programs full of the slop the Tier 1
//! rules target, interleaved with constructs they must leave alone. Each corpus is cleaned
//! and checked for parse errors, export drift, lost protected lines, and a non-idempotent
//! second pass. When `javac` or `kotlinc` is on PATH, both versions are also compiled and
//! run, and their stdout must match byte for byte.

use codechisel_core::lang::{extract_public_exports, parse_source};
use codechisel_core::model::{CleanReport, Language, ScanScope};
use codechisel_core::{clean_repo, scan_repo};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROGRAMS: usize = 300;
const SEED: u64 = 0x1A7A_C0DE_5EED_0042;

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
    Java,
    Kotlin,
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
            Lang::Java => src.keep(format!("{indent}// noinspection ConstantConditions")),
            Lang::Kotlin => src.keep(format!("{indent}// ktlint-disable no-multi-spaces")),
        },
        _ => {}
    }
}

fn banner(src: &mut Source, rng: &mut Rng, indent: &str, k: usize) {
    if !rng.chance(30) {
        return;
    }
    src.line(format!(
        "{indent}// =========================================="
    ));
    src.keep(format!("{indent}// Section {k} helpers"));
    src.line(format!(
        "{indent}// =========================================="
    ));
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
        return match (rng.below(11), lang) {
            (0, _) => "a > b".to_string(),
            (1, _) => "a < b".to_string(),
            (2, _) => "a == b".to_string(),
            (3, _) => "a != b".to_string(),
            (4, _) => "a % 3 == 0".to_string(),
            (5, _) => "b % 2 != 0".to_string(),
            (6, _) => format!("a + b >= {n}"),
            (7, _) => format!("a - b <= {n}"),
            (8, Lang::Java) => format!("Math.abs(a) < {}", n + 3),
            (8, Lang::Kotlin) => format!("kotlin.math.abs(a) < {}", n + 3),
            (9, _) => "!(a == b)".to_string(),
            // A call alone is not a provable boolean, so its `if` must survive.
            _ => "isPositive(b)".to_string(),
        };
    }
    let op = if rng.chance(50) { "&&" } else { "||" };
    let left = condition(rng, depth - 1, lang);
    let left = maybe_parens(rng, left);
    let right = condition(rng, depth - 1, lang);
    let right = maybe_parens(rng, right);
    format!("{left} {op} {right}")
}

fn loop_condition(rng: &mut Rng) -> &'static str {
    ["i % 2 == 0", "i > a", "i + b > 1", "i == b"][rng.below(4)]
}

fn doc(src: &mut Source, rng: &mut Rng, indent: &str, k: usize, lang: Lang) {
    match rng.below(5) {
        0 => src.keep(format!(
            "{indent}/** Returns whether rule {k} holds for the inputs. */"
        )),
        1 => src.keep(format!("{indent}/** 🚀 Fast path for rule {k}. */")),
        2 => {
            src.keep(format!("{indent}/**"));
            src.keep(format!(
                "{indent} * Checks rule {k} against the partner table."
            ));
            src.keep(format!("{indent} * =========="));
            src.keep(format!("{indent} */"));
        }
        3 => match lang {
            Lang::Java => src.keep(format!("{indent}@SuppressWarnings(\"unused\")")),
            Lang::Kotlin => src.keep(format!("{indent}@Suppress(\"UNUSED_PARAMETER\")")),
        },
        _ => {}
    }
}

fn java_fn(src: &mut Source, rng: &mut Rng, name: &str) {
    let (t, f) = bool_pair(rng);
    let cond = condition(rng, 2, Lang::Java);
    let ret = ["boolean", "Boolean", "Object"][rng.below(3)];
    match rng.below(8) {
        0 => {
            src.line(format!("    static {ret} {name}(int a, int b) {{"));
            statement_comment(src, rng, "        ", Next::If, Lang::Java);
            src.line(format!("        if ({cond}) {{"));
            src.line(format!("            return {t};"));
            src.line("        } else {");
            src.line(format!("            return {f};"));
            src.line("        }");
        }
        1 => {
            src.line(format!("    static {ret} {name}(int a, int b) {{"));
            statement_comment(src, rng, "        ", Next::If, Lang::Java);
            if rng.chance(50) {
                src.line(format!("        if ({cond}) return {t};"));
            } else {
                src.line(format!("        if ({cond}) {{ return {t}; }}"));
            }
            src.line(format!("        return {f};"));
        }
        2 => {
            src.line(format!("    static int {name}(int a, int b) {{"));
            statement_comment(src, rng, "        ", Next::Let, Lang::Java);
            src.line("        int total = 0;");
            statement_comment(src, rng, "        ", Next::For, Lang::Java);
            src.line("        for (int i = 0; i < 4; i++) {");
            src.line(format!("            if ({}) {{", loop_condition(rng)));
            src.line("                total += i;");
            src.line("            } else {");
            src.line("            }");
            src.line("        }");
            src.line(format!("        if ({cond}) {{"));
            src.line("            total += 10;");
            src.line("        } else {}");
            src.line("        if (a > 0) {");
            src.line("            total += 1;");
            src.line("        } else if (b > 0) {");
            src.line("            total += 2;");
            src.line("        } else {}");
            src.line("        return total;");
        }
        3 => {
            // A boxed `Boolean` condition could hand a distinct instance to `Object`.
            src.line(format!("    static Object {name}(int a, int b) {{"));
            src.line(format!("        Boolean flag = {cond};"));
            src.keep("        if (flag) {");
            src.line(format!("            return {t};"));
            src.line("        } else {");
            src.line(format!("            return {f};"));
            src.line("        }");
        }
        4 => {
            src.line(format!("    static {ret} {name}(int a, int b) {{"));
            src.line(format!("        if ({cond}) {{"));
            src.keep("            // The partner contract requires this explicit branch.");
            src.line(format!("            return {t};"));
            src.line("        } else {");
            src.line(format!("            return {f};"));
            src.line("        }");
        }
        5 => {
            src.line(format!("    static int {name}(int a, int b) {{"));
            src.line("        // 🚀 Compute the value");
            src.line("        int value = a * 2 + b;");
            statement_comment(src, rng, "        ", Next::Let, Lang::Java);
            src.line(format!("        int result = value - {};", rng.below(3)));
            statement_comment(src, rng, "        ", Next::Return, Lang::Java);
            src.line("        return result;");
        }
        6 => {
            // Removing the inner `else {}` would re-attach the outer `else`.
            src.line(format!("    static int {name}(int a, int b) {{"));
            src.line("        int total = 0;");
            src.keep("        if (a > 0) if (b > 0) { total += 1; } else {} else { total += 2; }");
            src.line("        return total;");
        }
        _ => {
            src.line(format!("    static {ret} {name}(int a, int b) {{"));
            src.line(format!("        if ({cond}) {{"));
            src.line(format!("            return {t};"));
            src.keep("        } else if (isPositive(a)) {");
            src.line(format!("            return {f};"));
            src.line("        } else {");
            src.line(format!("            return {t};"));
            src.line("        }");
        }
    }
    src.line("    }");
}

fn java_program(id: usize, rng: &mut Rng) -> Source {
    let mut src = Source::default();
    if rng.chance(25) {
        src.keep(format!("/** 🚀 Generated program {id}. */"));
    }
    src.line(format!("final class P{id} {{"));
    src.line("    private static boolean isPositive(int v) {");
    src.line("        return v > 0;");
    src.line("    }");
    let count = 3 + rng.below(4);
    for k in 0..count {
        src.line("");
        banner(&mut src, rng, "    ", k);
        doc(&mut src, rng, "    ", k, Lang::Java);
        java_fn(&mut src, rng, &format!("f{k}"));
    }
    src.line("");
    src.line("    static void run(StringBuilder out) {");
    src.line("        for (int a = -3; a <= 3; a++) {");
    src.line("            for (int b = -3; b <= 3; b++) {");
    let mut call = format!("                out.append(\"{id} \" + a + \" \" + b)");
    for k in 0..count {
        write!(call, ".append(' ').append(f{k}(a, b))").unwrap();
    }
    src.line(format!("{call}.append('\\n');"));
    src.line("            }");
    src.line("        }");
    src.line("    }");
    src.line("}");
    src
}

fn java_main(programs: usize) -> String {
    let mut main = String::from(
        "public class Main {\n    public static void main(String[] args) {\n        StringBuilder out = new StringBuilder();\n",
    );
    for id in 0..programs {
        writeln!(main, "        P{id}.run(out);").unwrap();
    }
    main.push_str("        System.out.print(out);\n    }\n}\n");
    main
}

fn kotlin_fn(src: &mut Source, rng: &mut Rng, vis: &str, name: &str) {
    let (t, f) = bool_pair(rng);
    let cond = condition(rng, 2, Lang::Kotlin);
    let ret = ["Boolean", "Boolean?", "Any"][rng.below(3)];
    match rng.below(8) {
        0 => {
            src.line(format!("{vis}fun {name}(a: Int, b: Int): {ret} {{"));
            statement_comment(src, rng, "    ", Next::If, Lang::Kotlin);
            src.line(format!("    if ({cond}) {{"));
            src.line(format!("        return {t}"));
            src.line("    } else {");
            src.line(format!("        return {f}"));
            src.line("    }");
        }
        1 => {
            src.line(format!("{vis}fun {name}(a: Int, b: Int): {ret} {{"));
            statement_comment(src, rng, "    ", Next::If, Lang::Kotlin);
            match rng.below(3) {
                0 => src.line(format!("    if ({cond}) return {t}")),
                1 => src.line(format!("    if ({cond}) {{ return {t} }}")),
                _ => {
                    src.line(format!("    if ({cond}) return {t} else return {f}"));
                    src.line("}");
                    return;
                }
            }
            src.line(format!("    return {f}"));
        }
        2 => {
            src.line(format!("{vis}fun {name}(a: Int, b: Int): Int {{"));
            statement_comment(src, rng, "    ", Next::Let, Lang::Kotlin);
            src.line("    var total = 0");
            statement_comment(src, rng, "    ", Next::For, Lang::Kotlin);
            src.line("    for (i in 0 until 4) {");
            src.line(format!("        if ({}) {{", loop_condition(rng)));
            src.line("            total += i");
            src.line("        } else {");
            src.line("        }");
            src.line("    }");
            src.line(format!("    if ({cond}) {{"));
            src.line("        total += 10");
            src.line("    } else {}");
            src.line("    if (a > 0) {");
            src.line("        total += 1");
            src.line("    } else if (b > 0) {");
            src.line("        total += 2");
            src.line("    } else {}");
            // The lambda's last expression is its value, so this `else` must stay.
            src.keep("    val bump = run { if (a > b) { 1 } else { } }");
            src.line("    total += if (bump == 1) 100 else 0");
            src.line("    return total");
        }
        3 => {
            src.line(format!("{vis}fun {name}(a: Int, b: Int): Any {{"));
            src.keep("    if (isPositive(a)) {");
            src.line(format!("        return {t}"));
            src.line("    } else {");
            src.line(format!("        return {f}"));
            src.line("    }");
        }
        4 => {
            src.line(format!("{vis}fun {name}(a: Int, b: Int): {ret} {{"));
            src.line(format!("    if ({cond}) {{"));
            src.keep("        // The partner contract requires this explicit branch.");
            src.line(format!("        return {t}"));
            src.line("    } else {");
            src.line(format!("        return {f}"));
            src.line("    }");
        }
        5 => {
            src.line(format!("{vis}fun {name}(a: Int, b: Int): Int {{"));
            src.line("    // 🚀 Compute the value");
            src.line("    val value = a * 2 + b");
            statement_comment(src, rng, "    ", Next::Let, Lang::Kotlin);
            src.line(format!("    val result = value - {}", rng.below(3)));
            statement_comment(src, rng, "    ", Next::Return, Lang::Kotlin);
            src.line("    return result");
        }
        6 => {
            // An `if` used as a value needs its `else`, even an empty one.
            src.line(format!("{vis}fun {name}(a: Int, b: Int): String {{"));
            src.line(format!("    val r = if ({cond}) {{ 1 }} else {{ 2 }}"));
            src.keep("    val u: Any = if (a > b) { 1 } else { }");
            src.line("    return \"$r/$u\"");
        }
        _ => {
            src.line(format!("{vis}fun {name}(a: Int, b: Int): {ret} {{"));
            src.line(format!("    if ({cond}) {{"));
            src.line(format!("        return {t}"));
            src.keep("    } else if (isPositive(a)) {");
            src.line(format!("        return {f}"));
            src.line("    } else {");
            src.line(format!("        return {t}"));
            src.line("    }");
        }
    }
    src.line("}");
}

fn kotlin_program(id: usize, rng: &mut Rng) -> Source {
    let mut src = Source::default();
    if rng.chance(25) {
        src.keep(format!("/** 🚀 Generated program {id}. */"));
    }
    src.line("private fun isPositive(v: Int): Boolean = v > 0");
    let count = 3 + rng.below(4);
    for k in 0..count {
        src.line("");
        banner(&mut src, rng, "", k);
        doc(&mut src, rng, "", k, Lang::Kotlin);
        let vis = ["", "internal ", "private "][rng.below(3)];
        kotlin_fn(&mut src, rng, vis, &format!("p{id}f{k}"));
    }
    src.line("");
    src.line(format!("fun p{id}Run(out: StringBuilder) {{"));
    src.line("    for (a in -3..3) {");
    src.line("        for (b in -3..3) {");
    let mut call = format!("            out.append(\"{id} $a $b\")");
    for k in 0..count {
        write!(call, ".append(' ').append(p{id}f{k}(a, b))").unwrap();
    }
    src.line(format!("{call}.append('\\n')"));
    src.line("        }");
    src.line("    }");
    src.line("}");
    src
}

fn kotlin_main(programs: usize) -> String {
    let mut main = String::from("fun main() {\n    val out = StringBuilder()\n");
    for id in 0..programs {
        writeln!(main, "    p{id}Run(out)").unwrap();
    }
    main.push_str("    print(out)\n}\n");
    main
}

struct Workspace {
    root: PathBuf,
    before: PathBuf,
    after: PathBuf,
}

impl Workspace {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "codechisel-jvm-equiv-{label}-{}",
            std::process::id()
        ));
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
        for dir in [&self.before, &self.after] {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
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

fn tool(name: &str, version_flag: &str) -> Option<OsString> {
    let program = OsString::from(name);
    let works = Command::new(&program)
        .arg(version_flag)
        .output()
        .is_ok_and(|out| out.status.success());
    if !works {
        eprintln!("{name} is not on PATH; skipping its runtime parity check");
    }
    works.then_some(program)
}

/// Compiles every `.java` file in `dir` and returns the stdout of `main_class`.
fn java_output(dir: &Path, javac: &OsString, main_class: &str) -> String {
    let classes = dir.join("classes");
    let mut sources: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            (path.extension().is_some_and(|e| e == "java"))
                .then(|| path.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    sources.sort();
    // An argument file keeps hundreds of sources under the Windows command-line limit.
    let argfile = dir.join("sources.txt");
    let quoted: Vec<String> = sources.iter().map(|s| format!("\"{s}\"")).collect();
    fs::write(&argfile, quoted.join("\n")).unwrap();
    let build = Command::new(javac)
        .args(["-nowarn", "-encoding", "UTF-8", "-d"])
        .arg(&classes)
        .arg(format!("@{}", argfile.display()))
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "javac failed in {}:\n{}",
        dir.display(),
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new("java")
        .arg("-cp")
        .arg(&classes)
        .arg(main_class)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "java {main_class} failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    String::from_utf8(run.stdout).unwrap()
}

fn kotlin_output(dir: &Path, kotlinc: &OsString) -> String {
    let jar = dir.join("equiv.jar");
    let mut sources: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "kt"))
        .collect();
    sources.sort();
    let build = Command::new(kotlinc)
        .args(&sources)
        .args(["-nowarn", "-include-runtime", "-d"])
        .arg(&jar)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "kotlinc failed in {}:\n{}",
        dir.display(),
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new("java").arg("-jar").arg(&jar).output().unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    String::from_utf8(run.stdout).unwrap()
}

#[test]
fn generated_java_programs_clean_safely_and_keep_runtime_behavior() {
    let ws = Workspace::new("java");
    let mut rng = Rng(SEED);
    let programs: Vec<(String, Source)> = (0..PROGRAMS)
        .map(|id| (format!("P{id}.java"), java_program(id, &mut rng)))
        .collect();
    for (name, program) in &programs {
        ws.write(name, &program.text);
    }
    ws.write("Main.java", &java_main(PROGRAMS));

    let report = assert_clean_is_safe(Language::Java, &ws.after, &programs);
    assert!(report.files_modified >= PROGRAMS / 2, "{report:?}");

    if let Some(javac) = tool("javac", "-version") {
        let before = java_output(&ws.before, &javac, "Main");
        let after = java_output(&ws.after, &javac, "Main");
        assert_eq!(before.lines().count(), PROGRAMS * 49);
        assert_same_output("Java", &before, &after);
    }
}

#[test]
fn generated_kotlin_programs_clean_safely_and_keep_runtime_behavior() {
    let ws = Workspace::new("kotlin");
    let mut rng = Rng(SEED ^ 0x4B);
    let programs: Vec<(String, Source)> = (0..PROGRAMS)
        .map(|id| (format!("p{id}.kt"), kotlin_program(id, &mut rng)))
        .collect();
    for (name, program) in &programs {
        ws.write(name, &program.text);
    }
    ws.write("main.kt", &kotlin_main(PROGRAMS));

    let report = assert_clean_is_safe(Language::Kotlin, &ws.after, &programs);
    assert!(report.files_modified >= PROGRAMS / 2, "{report:?}");

    if let Some(kotlinc) = tool("kotlinc", "-version") {
        let before = kotlin_output(&ws.before, &kotlinc);
        let after = kotlin_output(&ws.after, &kotlinc);
        assert_eq!(before.lines().count(), PROGRAMS * 49);
        assert_same_output("Kotlin", &before, &after);
    }
}

fn fixture(path: &str) -> String {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    fs::read_to_string(fixtures.join(path))
        .unwrap()
        .replace("\r\n", "\n")
}

#[test]
fn slop_fixtures_clean_idempotently_and_behave_the_same() {
    let java = Workspace::new("fixture-java");
    java.write("Sample.java", &fixture("java_slop/Sample.java"));
    java.write(
        "Harness.java",
        r#"import java.util.List;
import java.util.Map;

public class Harness {
    public static void main(String[] args) {
        for (int count = 0; count < 8; count++) {
            System.out.println(Sample.isLowStock(count) + " " + Sample.isActive(count));
        }
        System.out.println(Sample.formatItemLabel(" Widget ", " A1 "));
        Map<String, Boolean> flags = Map.of("A1", true, "b2", false);
        for (String sku : List.of("A1", "b2", "c3")) {
            System.out.println(Sample.restockTotal(List.of(1, 4, 12, 9), flags, sku));
        }
        System.out.println(Sample.parseQuantity(" 42 "));
    }
}
"#,
    );
    let kotlin = Workspace::new("fixture-kotlin");
    kotlin.write("Sample.kt", &fixture("kotlin_slop/Sample.kt"));

    for (ws, language) in [(&java, Language::Java), (&kotlin, Language::Kotlin)] {
        let cleaned = clean_repo(&ws.after, &ScanScope::All, true, None).unwrap();
        assert_eq!(cleaned.files_modified, 1, "{language:?}: {cleaned:?}");
        for rule in TIER1_RULES {
            assert!(
                cleaned.rule_counts.contains_key(*rule),
                "{language:?}: {rule} never fired: {:?}",
                cleaned.rule_counts
            );
        }
        let second = clean_repo(&ws.after, &ScanScope::All, true, None).unwrap();
        assert_eq!(
            second.total_edits, 0,
            "{language:?}: {:?}",
            second.rule_counts
        );

        // Tier 2 findings survive cleaning untouched.
        let scan = scan_repo(&ws.after, &ScanScope::All).unwrap();
        let remaining: HashSet<&str> = scan
            .files
            .iter()
            .flat_map(|f| &f.findings)
            .map(|f| f.rule_id.as_str())
            .collect();
        for rule in [
            "docs/parroting-docstring",
            "expr/single-use-return-temp",
            "complexity/deep-nesting",
            "control/noop-try-catch",
        ] {
            assert!(
                remaining.contains(rule),
                "{language:?}: {rule} missing: {remaining:?}"
            );
        }
        assert_eq!(scan.safe_fixable, 0, "{language:?}");
    }

    if let Some(javac) = tool("javac", "-version") {
        let before = java_output(&java.before, &javac, "Harness");
        let after = java_output(&java.after, &javac, "Harness");
        assert_eq!(before.lines().count(), 13);
        assert_same_output("Java fixture", &before, &after);
    }
}

#[test]
fn reinvented_utils_match_across_java_and_kotlin() {
    let ws = Workspace::new("jvm-utils");
    ws.write(
        "src/utils/StringUtils.java",
        "public final class StringUtils {\n    public static String slugify(String s) {\n        return s.toLowerCase();\n    }\n    public String instanceOnly(String s) {\n        return s;\n    }\n}\n",
    );
    ws.write(
        "src/shared/Dates.kt",
        "package shared\n\nfun formatIsoDate(epochDay: Long): String = java.time.LocalDate.ofEpochDay(epochDay).toString()\n",
    );
    ws.write(
        "src/app/Report.kt",
        "package app\n\nprivate fun slugify(s: String): String = s.lowercase()\n\nfun instanceOnly(s: String): String = s\n\nfun title(s: String) = slugify(s)\n",
    );
    ws.write(
        "src/app/Exporter.java",
        "class Exporter {\n    private static String formatIsoDate(long epochDay) {\n        return java.time.LocalDate.ofEpochDay(epochDay).toString();\n    }\n    @Override\n    public String toString() {\n        return formatIsoDate(0);\n    }\n}\n",
    );

    let report = scan_repo(&ws.after, &ScanScope::Paths(vec![PathBuf::from("src/app")])).unwrap();
    let mut hits: Vec<(String, String)> = report
        .files
        .iter()
        .flat_map(|f| &f.findings)
        .filter(|f| f.rule_id == "duplication/reinvented-util")
        .map(|f| (f.file.clone(), f.message.clone()))
        .collect();
    hits.sort();
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert_eq!(hits[0].0, "src/app/Exporter.java");
    assert!(hits[0].1.contains("src/shared/Dates.kt"), "{hits:?}");
    assert_eq!(hits[1].0, "src/app/Report.kt");
    assert!(
        hits[1]
            .1
            .contains("`slugify` in `src/utils/StringUtils.java:2`"),
        "{hits:?}"
    );
}

//! Inline suppression comments (`codechisel-ignore`, `codechisel-ignore-next-line`) in every
//! supported language: directive forms, stacking, declaration-prefix bridging, Python
//! docstrings, multi-pass cleaning, and fail-closed handling of text that only looks like a
//! directive.
//!
//! Most checks render one template three ways: with blank lines where the directive goes, with
//! the directive, and with a defused copy (`codechisel-quiet...`) in the same spot. The
//! directive must remove exactly the expected findings and nothing else, and the defused copy
//! must keep them, which proves the suppression comes from the directive and not from a comment
//! merely sitting there (several rules bail out when a comment touches their node).

use codechisel_core::lang::parse_source;
use codechisel_core::model::{Finding, Language, Tier};
use codechisel_core::{analyze_source_snippet, clean_source_snippet};

const BOOL: &str = "expr/redundant-bool";
const DEEP: &str = "complexity/deep-nesting";
const NARRATION: &str = "comment/narration";
const DIVIDER: &str = "comment/divider-banner";
const EMOJI: &str = "comment/emoji-noise";
const EMPTY: &str = "syntax/empty-block";
const DOCS: &str = "docs/parroting-docstring";
const TIER1: &[&str] = &[BOOL, NARRATION, DIVIDER, EMOJI, EMPTY];

/// Template slots. Every slot not being filled renders as an empty string.
const SLOTS: &[&str] = &["ABOVE", "INLINE", "BODY", "TAIL", "NARRATION", "DIVIDER"];

type Key = (String, usize);

fn analyze(file: &str, src: &str, lang: Language) -> Vec<Finding> {
    // `analyze_source_snippet` returns no findings for unparsable input, which would look
    // exactly like a successful suppression, so every rendering must parse cleanly.
    let parsed = parse_source(src, lang).unwrap();
    assert_eq!(parsed.parse_errors, 0, "{file} must parse cleanly:\n{src}");
    analyze_source_snippet(file, src, lang).unwrap()
}

fn keys(file: &str, src: &str, lang: Language) -> Vec<Key> {
    let mut keys: Vec<Key> = analyze(file, src, lang)
        .into_iter()
        .map(|f| (f.rule_id, f.span.start_line))
        .collect();
    keys.sort();
    keys
}

fn fires(file: &str, src: &str, lang: Language, rule: &str, line: usize) -> bool {
    keys(file, src, lang)
        .iter()
        .any(|(r, l)| r == rule && *l == line)
}

fn render(tpl: &str, fills: &[(&str, &str)]) -> String {
    let mut out = tpl.to_string();
    for slot in SLOTS {
        let value = fills
            .iter()
            .find(|(s, _)| s == slot)
            .map_or("", |(_, v)| *v);
        out = out.replace(&format!("{{{slot}}}"), value);
    }
    out
}

fn slot_line(tpl: &str, slot: &str) -> usize {
    let marker = format!("{{{slot}}}");
    let idx = tpl
        .find(&marker)
        .unwrap_or_else(|| panic!("template has no {marker}:\n{tpl}"));
    tpl[..idx].matches('\n').count() + 1
}

fn line_of(src: &str, needle: &str) -> usize {
    src.lines()
        .position(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("`{needle}` not found in:\n{src}"))
        + 1
}

/// Same comment, same position, but no longer a directive.
fn defuse(directive: &str) -> String {
    const KEYWORD: &str = "codechisel-ignore";
    let lower = directive.to_ascii_lowercase();
    let mut out = String::new();
    let mut i = 0;
    while let Some(pos) = lower[i..].find(KEYWORD) {
        out.push_str(&directive[i..i + pos]);
        out.push_str("codechisel-quiet");
        i += pos + KEYWORD.len();
    }
    out.push_str(&directive[i..]);
    out
}

fn is_next_line(directive: &str) -> bool {
    directive
        .to_ascii_lowercase()
        .contains("codechisel-ignore-next-line")
}

/// Renders `tpl` with `directive` (one or more lines) in `slot`, on top of `fixed` fills, and
/// asserts it removes exactly `expected` (rule, line) findings compared to a rendering with the
/// same number of blank lines in the slot. A defused copy of the directive must keep every
/// expected finding, except narration and dividers, which any neighboring comment legitimately
/// turns into a paragraph or heading underline.
fn check_removes(
    file: &str,
    lang: Language,
    tpl: &str,
    slot: &str,
    directive: &str,
    fixed: &[(&str, &str)],
    expected: &[(&str, usize)],
) {
    let pad = "\n".repeat(directive.matches('\n').count());
    let fill = |value: &str| {
        let mut fills = fixed.to_vec();
        fills.push((slot, value));
        render(tpl, &fills)
    };
    let blank_src = fill(&pad);
    let with_src = fill(directive);
    let blank = keys(file, &blank_src, lang);
    let with = keys(file, &with_src, lang);

    let mut want = blank.clone();
    for (rule, line) in expected {
        let pos = want
            .iter()
            .position(|(r, l)| r == rule && l == line)
            .unwrap_or_else(|| {
                panic!(
                    "{file}: vacuous check, `{rule}` does not fire on line {line} without the directive.\nfindings: {blank:?}\n{blank_src}"
                )
            });
        want.remove(pos);
    }
    assert_eq!(
        with, want,
        "{file}: directive `{directive}` must remove exactly {expected:?}\n{with_src}"
    );

    if expected.is_empty() {
        return;
    }
    let neutral_src = fill(&defuse(directive));
    let neutral = keys(file, &neutral_src, lang);
    for (rule, line) in expected {
        if *rule == NARRATION || *rule == DIVIDER {
            continue;
        }
        assert!(
            neutral.iter().any(|(r, l)| r == rule && l == line),
            "{file}: a plain comment in place of `{directive}` already hides `{rule}` on line {line}, so the check proves nothing.\nfindings: {neutral:?}\n{neutral_src}"
        );
    }
}

/// [`check_removes`] for directives whose target is the line they sit on (same-line) or the
/// line right after the last directive line (next-line).
fn check_suppresses(
    file: &str,
    lang: Language,
    tpl: &str,
    slot: &str,
    directive: &str,
    fixed: &[(&str, &str)],
    rules: &[&str],
) {
    let last = directive.lines().last().unwrap_or_default();
    let target =
        slot_line(tpl, slot) + directive.matches('\n').count() + usize::from(is_next_line(last));
    let expected: Vec<(&str, usize)> = rules.iter().map(|r| (*r, target)).collect();
    check_removes(file, lang, tpl, slot, directive, fixed, &expected);
}

/// Asserts that `text` in `slot` hides nothing: every finding of the blank rendering survives.
/// Ordinary comments may add findings of their own (for example a doc comment), so this is a
/// subset check rather than equality.
fn check_keeps(
    file: &str,
    lang: Language,
    tpl: &str,
    slot: &str,
    text: &str,
    fixed: &[(&str, &str)],
) {
    let pad = "\n".repeat(text.matches('\n').count());
    let fill = |value: &str| {
        let mut fills = fixed.to_vec();
        fills.push((slot, value));
        render(tpl, &fills)
    };
    let blank = keys(file, &fill(&pad), lang);
    assert!(!blank.is_empty(), "{file}: vacuous check, nothing fires");
    let with_src = fill(text);
    let mut with = keys(file, &with_src, lang);
    for key in &blank {
        let pos = with
            .iter()
            .position(|k| k == key)
            .unwrap_or_else(|| panic!("{file}: `{text}` must not suppress {key:?}\n{with_src}"));
        with.remove(pos);
    }
}

/// Bodies that reach nesting depth 4, the default `complexity/deep-nesting` threshold.
const C_NEST: &str = "  if (a > 0) {
    if (a > 1) {
      if (a > 2) {
        if (a > 3) {
          return a;
        }
      }
    }
  }
  return 0;";

const KT_NEST: &str = "    if (a > 0) {
        if (a > 1) {
            if (a > 2) {
                if (a > 3) {
                    return a
                }
            }
        }
    }
    return 0";

const GO_NEST: &str = "    if a > 0 {
        if a > 1 {
            if a > 2 {
                if a > 3 {
                    return a
                }
            }
        }
    }
    return 0";

const RS_NEST: &str = "    if a > 0 {
        if a > 1 {
            if a > 2 {
                if a > 3 {
                    return a;
                }
            }
        }
    }
    0";

const PY_NEST: &str = "    if a > 0:
        if a > 1:
            if a > 2:
                if a > 3:
                    return a
    return 0";

fn nest(tpl: &str, body: &str) -> String {
    tpl.replace("{NEST}", body)
}

const TS_BOOL: &str = "export function isAdult(age: number): boolean {
  {ABOVE}
  {INLINE}if (age >= 18) {
    return true;
  } else {
    return false;
  }
}

export function isMinor(age: number): boolean {
  if (age < 18) {
    return true;
  } else {
    return false;
  }
}
";

const TS_DEEP: &str = "{ABOVE}
export function deep(a: number): number { {INLINE}
  if (a > 0) {
    if (a > 1) {
      if (a > 2) {
        if (a > 3) {
          {BODY}
          return a;
        }
      }
    }
  }
  return 0;
} {TAIL}

export function deeper(a: number): number {
{NEST}
}
";

const TS_COMMENTS: &str = "export function run(ready: boolean): void {
  {NARRATION}
  // Check if ready
  if (ready) {
    work();
  }
}

export function pad(): void {
  {DIVIDER}
  // ==========
  work();
}
";

const JS_BOOL: &str = "export function isAdult(age) {
  {ABOVE}
  if (age >= 18) { return true; } else { return false; } {INLINE}
}

export function isMinor(age) {
  if (age < 18) { return true; } else { return false; }
}
";

const JS_DEEP: &str = "{ABOVE}
export function deep(a) { {INLINE}
  if (a > 0) {
    if (a > 1) {
      if (a > 2) {
        if (a > 3) {
          {BODY}
          return a;
        }
      }
    }
  }
  return 0;
} {TAIL}

export function deeper(a) {
{NEST}
}
";

const JS_COMMENTS: &str = "export function run(ready) {
  {NARRATION}
  // Check if ready
  if (ready) {
    work();
  }
}

export function pad() {
  {DIVIDER}
  // ==========
  work();
}
";

const PY_BOOL: &str = "def is_none(x):
    {ABOVE}
    if x is None:
        return True
    else:
        return False


def is_set(x):
    if x is not None:
        return True
    else:
        return False
";

const PY_DEEP: &str = "{ABOVE}
def deep(a):  {INLINE}
    if a > 0:
        if a > 1:
            if a > 2:
                if a > 3:
                    {BODY}
                    return a
    return 0  {TAIL}


def deeper(a):
{NEST}
";

const PY_COMMENTS: &str = "def run(ready):
    {NARRATION}
    # Check if ready
    if ready:
        work()


def pad():
    {DIVIDER}
    # ==========
    work()
";

const GO_BOOL: &str = "package p

func IsAdult(age int) bool {
    {ABOVE}
    if age >= 18 { return true } else { return false } {INLINE}
}

func IsMinor(age int) bool {
    if age < 18 { return true } else { return false }
}
";

const GO_DEEP: &str = "package p

{ABOVE}
func Deep(a int) int { {INLINE}
    if a > 0 {
        if a > 1 {
            if a > 2 {
                if a > 3 {
                    {BODY}
                    return a
                }
            }
        }
    }
    return 0
} {TAIL}

func Deeper(a int) int {
{NEST}
}
";

const GO_COMMENTS: &str = "package p

func run(ready bool) {
    {NARRATION}
    // Check if ready
    if ready {
        work()
    }
}

func pad() {
    {DIVIDER}
    // ==========
    work()
}
";

const RS_BOOL: &str = "pub fn is_adult(age: u32) -> bool {
    {ABOVE}
    if age >= 18 { return true; } else { return false; } {INLINE}
}

pub fn is_minor(age: u32) -> bool {
    if age < 18 { return true; } else { return false; }
}
";

const RS_DEEP: &str = "{ABOVE}
pub fn deep(a: i32) -> i32 { {INLINE}
    if a > 0 {
        if a > 1 {
            if a > 2 {
                if a > 3 {
                    {BODY}
                    return a;
                }
            }
        }
    }
    0
} {TAIL}

pub fn deeper(a: i32) -> i32 {
{NEST}
}
";

const RS_COMMENTS: &str = "pub fn run(ready: bool) {
    {NARRATION}
    // Check if ready
    if ready {
        work();
    }
}

pub fn pad() {
    {DIVIDER}
    // ==========
    work();
}
";

const JAVA_BOOL: &str = "public class Ages {
    public static boolean isAdult(int age) {
        {ABOVE}
        if (age >= 18) { return true; } else { return false; } {INLINE}
    }

    public static boolean isMinor(int age) {
        if (age < 18) { return true; } else { return false; }
    }
}
";

const JAVA_DEEP: &str = "public class Deep {
    {ABOVE}
    public static int deep(int a) { {INLINE}
        if (a > 0) {
            if (a > 1) {
                if (a > 2) {
                    if (a > 3) {
                        {BODY}
                        return a;
                    }
                }
            }
        }
        return 0;
    } {TAIL}

    public static int deeper(int a) {
{NEST}
    }
}
";

const JAVA_COMMENTS: &str = "public class Run {
    public static void run(boolean ready) {
        {NARRATION}
        // Check if ready
        if (ready) {
            work();
        }
    }

    public static void pad() {
        {DIVIDER}
        // ==========
        work();
    }
}
";

const KT_BOOL: &str = "fun isAdult(age: Int): Boolean {
    {ABOVE}
    if (age >= 18) { return true } else { return false } {INLINE}
}

fun isMinor(age: Int): Boolean {
    if (age < 18) { return true } else { return false }
}
";

const KT_DEEP: &str = "{ABOVE}
fun deep(a: Int): Int { {INLINE}
    if (a > 0) {
        if (a > 1) {
            if (a > 2) {
                if (a > 3) {
                    {BODY}
                    return a
                }
            }
        }
    }
    return 0
} {TAIL}

fun deeper(a: Int): Int {
{NEST}
}
";

const KT_COMMENTS: &str = "fun run(ready: Boolean) {
    {NARRATION}
    // Check if ready
    if (ready) {
        work()
    }
}

fun pad() {
    {DIVIDER}
    // ==========
    work()
}
";

/// C and C++ share the brace-and-semicolon JavaScript templates once the signatures are typed.
fn c_family(js: &str) -> String {
    js.replace("export function isAdult(age)", "bool isAdult(int age)")
        .replace("export function isMinor(age)", "bool isMinor(int age)")
        .replace("export function run(ready)", "void run(bool ready)")
        .replace(
            "export function run(ready, x)",
            "void run(bool ready, int x)",
        )
        .replace("export function pad()", "void pad(void)")
        .replace("export function deep(a)", "int deep(int a)")
        .replace("export function deeper(a)", "int deeper(int a)")
}

/// The Java templates are valid C# apart from the name of the boolean type.
fn csharp(java: &str) -> String {
    java.replace("boolean", "bool")
}

struct Fixture {
    file: &'static str,
    lang: Language,
    line: &'static str,
    /// Supports `/* ... */` comments.
    block: bool,
    /// The TypeScript rules bail on any comment after an `if`, so the same-line slot of its
    /// `bool_src` is a leading block comment instead of a trailing line comment.
    bool_inline_leading: bool,
    /// Two redundant-bool functions; `{ABOVE}` and `{INLINE}` target the first.
    bool_src: String,
    /// Two deeply nested functions; `{ABOVE}`, `{INLINE}`, `{BODY}`, and `{TAIL}` sit in the first.
    deep_src: String,
    /// A narration comment below `{NARRATION}` and a divider banner below `{DIVIDER}`.
    comments_src: String,
}

impl Fixture {
    fn comment(&self, body: &str) -> String {
        format!("{} {body}", self.line)
    }

    /// Every comment spelling of `body`: with and without a space after the line prefix, and
    /// single-line block comments where the language has them.
    fn forms(&self, body: &str) -> Vec<String> {
        let mut forms = vec![self.comment(body), format!("{}{body}", self.line)];
        if self.block {
            forms.push(format!("/* {body} */"));
            forms.push(format!("/*{body}*/"));
        }
        forms
    }

    /// Spellings of `body` that fit the `{INLINE}` slot of `bool_src`, if it has one.
    fn bool_inline_forms(&self, body: &str) -> Vec<String> {
        if !self.bool_src.contains("{INLINE}") {
            return Vec::new();
        }
        if self.bool_inline_leading {
            return vec![format!("/* {body} */ "), format!("/*{body}*/ ")];
        }
        self.forms(body)
    }

    fn header_line(&self) -> usize {
        slot_line(&self.deep_src, "INLINE")
    }
}

fn fixtures() -> Vec<Fixture> {
    let fixture = |file,
                   lang,
                   line,
                   block,
                   leading,
                   bool_src: &str,
                   deep: &str,
                   nest_body,
                   comments: &str| Fixture {
        file,
        lang,
        line,
        block,
        bool_inline_leading: leading,
        bool_src: bool_src.to_string(),
        deep_src: nest(deep, nest_body),
        comments_src: comments.to_string(),
    };
    vec![
        fixture(
            "a.ts",
            Language::TypeScript,
            "//",
            true,
            true,
            TS_BOOL,
            TS_DEEP,
            C_NEST,
            TS_COMMENTS,
        ),
        fixture(
            "a.tsx",
            Language::Tsx,
            "//",
            true,
            true,
            TS_BOOL,
            TS_DEEP,
            C_NEST,
            TS_COMMENTS,
        ),
        fixture(
            "a.js",
            Language::JavaScript,
            "//",
            true,
            false,
            JS_BOOL,
            JS_DEEP,
            C_NEST,
            JS_COMMENTS,
        ),
        fixture(
            "a.jsx",
            Language::Jsx,
            "//",
            true,
            false,
            JS_BOOL,
            JS_DEEP,
            C_NEST,
            JS_COMMENTS,
        ),
        fixture(
            "a.py",
            Language::Python,
            "#",
            false,
            false,
            PY_BOOL,
            PY_DEEP,
            PY_NEST,
            PY_COMMENTS,
        ),
        fixture(
            "a.go",
            Language::Go,
            "//",
            true,
            false,
            GO_BOOL,
            GO_DEEP,
            GO_NEST,
            GO_COMMENTS,
        ),
        fixture(
            "a.rs",
            Language::Rust,
            "//",
            true,
            false,
            RS_BOOL,
            RS_DEEP,
            RS_NEST,
            RS_COMMENTS,
        ),
        fixture(
            "A.java",
            Language::Java,
            "//",
            true,
            false,
            JAVA_BOOL,
            JAVA_DEEP,
            C_NEST,
            JAVA_COMMENTS,
        ),
        fixture(
            "a.kt",
            Language::Kotlin,
            "//",
            true,
            false,
            KT_BOOL,
            KT_DEEP,
            KT_NEST,
            KT_COMMENTS,
        ),
        fixture(
            "a.c",
            Language::C,
            "//",
            true,
            false,
            &c_family(JS_BOOL),
            &c_family(JS_DEEP),
            C_NEST,
            &c_family(JS_COMMENTS),
        ),
        fixture(
            "a.cpp",
            Language::Cpp,
            "//",
            true,
            false,
            &c_family(JS_BOOL),
            &c_family(JS_DEEP),
            C_NEST,
            &c_family(JS_COMMENTS),
        ),
        fixture(
            "A.cs",
            Language::CSharp,
            "//",
            true,
            false,
            &csharp(JAVA_BOOL),
            &csharp(JAVA_DEEP),
            C_NEST,
            &csharp(JAVA_COMMENTS),
        ),
    ]
}

fn same_line_bodies(rule: &str) -> Vec<String> {
    vec![
        "codechisel-ignore".to_string(),
        "CODECHISEL-IGNORE".to_string(),
        "codechisel-ignore -- reviewed by hand".to_string(),
        format!("codechisel-ignore {rule}"),
        format!("codechisel-ignore: {rule}"),
        format!("codechisel-ignore:{rule} -- generated table mirrors the spec"),
        format!("codechisel-ignore expr/single-use-return-temp, {rule}"),
        format!("Codechisel-Ignore {rule}"),
    ]
}

fn next_line_bodies(rule: &str) -> Vec<String> {
    vec![
        "codechisel-ignore-next-line".to_string(),
        "Codechisel-Ignore-Next-Line".to_string(),
        "codechisel-ignore-next-line -- reviewed by hand".to_string(),
        "codechisel-ignore-next-line: -- reviewed by hand".to_string(),
        format!("codechisel-ignore-next-line {rule}"),
        format!("CODECHISEL-IGNORE-NEXT-LINE {rule}"),
        format!("codechisel-ignore-next-line comment/narration, {rule}"),
        format!("codechisel-ignore-next-line comment/narration {rule}"),
        format!("codechisel-ignore-next-line {rule},comment/narration"),
        format!("codechisel-ignore-next-line\t{rule}"),
        format!("codechisel-ignore-next-line: {rule}"),
        format!("codechisel-ignore-next-line:{rule}"),
        format!("codechisel-ignore-next-line {rule} -- generated table mirrors the spec"),
        format!("codechisel-ignore-next-line {rule} --keeps the explicit branches"),
    ]
}

#[test]
fn same_line_directives_suppress_tier1_and_tier2_findings() {
    for fx in fixtures() {
        for body in same_line_bodies(DEEP) {
            for directive in fx.forms(&body) {
                check_suppresses(
                    fx.file,
                    fx.lang,
                    &fx.deep_src,
                    "INLINE",
                    &directive,
                    &[],
                    &[DEEP],
                );
            }
        }
        for body in same_line_bodies(BOOL) {
            for directive in fx.bool_inline_forms(&body) {
                check_suppresses(
                    fx.file,
                    fx.lang,
                    &fx.bool_src,
                    "INLINE",
                    &directive,
                    &[],
                    &[BOOL],
                );
            }
        }
    }
}

#[test]
fn next_line_directives_suppress_the_following_line() {
    for fx in fixtures() {
        for body in next_line_bodies(BOOL) {
            for directive in fx.forms(&body) {
                check_suppresses(
                    fx.file,
                    fx.lang,
                    &fx.bool_src,
                    "ABOVE",
                    &directive,
                    &[],
                    &[BOOL],
                );
            }
        }
        for body in next_line_bodies(DEEP) {
            for directive in fx.forms(&body) {
                check_suppresses(
                    fx.file,
                    fx.lang,
                    &fx.deep_src,
                    "ABOVE",
                    &directive,
                    &[],
                    &[DEEP],
                );
            }
        }
    }
}

#[test]
fn directives_only_reach_their_own_line_and_listed_rules() {
    for fx in fixtures() {
        let deep = &fx.deep_src;
        let none: &[(&str, usize)] = &[];
        // Scoped to a rule that does not fire on the target line.
        check_removes(
            fx.file,
            fx.lang,
            deep,
            "INLINE",
            &fx.comment("codechisel-ignore expr/redundant-bool"),
            &[],
            none,
        );
        check_removes(
            fx.file,
            fx.lang,
            deep,
            "ABOVE",
            &fx.comment("codechisel-ignore-next-line expr/redundant-bool"),
            &[],
            none,
        );
        // A same-line directive on its own line covers only that line, never the next one.
        check_removes(
            fx.file,
            fx.lang,
            deep,
            "ABOVE",
            &fx.comment("codechisel-ignore"),
            &[],
            none,
        );
        check_removes(
            fx.file,
            fx.lang,
            deep,
            "ABOVE",
            &fx.comment("codechisel-ignore complexity/deep-nesting"),
            &[],
            none,
        );
        // A next-line directive never covers the line it sits on.
        check_removes(
            fx.file,
            fx.lang,
            deep,
            "INLINE",
            &fx.comment("codechisel-ignore-next-line"),
            &[],
            none,
        );
        check_removes(
            fx.file,
            fx.lang,
            deep,
            "INLINE",
            &fx.comment("codechisel-ignore-next-line complexity/deep-nesting"),
            &[],
            none,
        );
        // Rule IDs after the `--` rationale marker are prose, not scope.
        check_removes(
            fx.file,
            fx.lang,
            &fx.bool_src,
            "ABOVE",
            &fx.comment("codechisel-ignore-next-line comment/narration -- expr/redundant-bool stays explicit"),
            &[],
            none,
        );
        // A blank line between the directive and the code breaks the link.
        check_removes(
            fx.file,
            fx.lang,
            &fx.bool_src,
            "ABOVE",
            &format!(
                "{}\n",
                fx.comment("codechisel-ignore-next-line expr/redundant-bool")
            ),
            &[],
            none,
        );
    }
}

#[test]
fn stacked_next_line_directives_all_apply_to_the_same_declaration() {
    for fx in fixtures() {
        // The header line carries two findings: deep nesting and a trailing emoji comment.
        let emoji = fx.comment("🚀 Fetch the user profile");
        let fixed = [("INLINE", emoji.as_str())];
        let deep = fx.comment("codechisel-ignore-next-line complexity/deep-nesting");
        let noise = fx
            .comment("codechisel-ignore-next-line comment/emoji-noise -- banner kept for the demo");
        let unknown = fx.comment("codechisel-ignore-next-line comment/does-not-exist");
        let stacks = [
            (format!("{deep}\n{noise}"), vec![DEEP, EMOJI]),
            (format!("{noise}\n{deep}"), vec![DEEP, EMOJI]),
            (format!("{deep}\n{unknown}\n{noise}"), vec![DEEP, EMOJI]),
            (format!("{deep}\n{deep}"), vec![DEEP]),
            (deep.clone(), vec![DEEP]),
            (noise.clone(), vec![EMOJI]),
        ];
        for (directive, rules) in stacks {
            check_suppresses(
                fx.file,
                fx.lang,
                &fx.deep_src,
                "ABOVE",
                &directive,
                &fixed,
                &rules,
            );
        }
        if fx.block {
            let mixed =
                format!("/* codechisel-ignore-next-line complexity/deep-nesting */\n{noise}");
            check_suppresses(
                fx.file,
                fx.lang,
                &fx.deep_src,
                "ABOVE",
                &mixed,
                &fixed,
                &[DEEP, EMOJI],
            );
        }
    }
}

/// A next-line directive written after code (`foo(); // codechisel-ignore-next-line x`) must not
/// count as a standalone directive line in a stack, or the directive above it skips the code
/// line it was written for.
#[test]
fn trailing_next_line_directive_does_not_hijack_the_directive_above() {
    for fx in fixtures() {
        let trailing = fx.comment("codechisel-ignore-next-line comment/narration");
        let fixed = [("INLINE", trailing.as_str())];
        let directive = fx.comment("codechisel-ignore-next-line complexity/deep-nesting");
        check_removes(
            fx.file,
            fx.lang,
            &fx.deep_src,
            "ABOVE",
            &directive,
            &fixed,
            &[(DEEP, fx.header_line())],
        );
    }
}

/// Asserts `directive` in `{ABOVE}` suppresses the first `complexity/deep-nesting` finding of
/// `tpl` (the declaration right after the attribute, decorator, annotation, or compiler
/// directive block) and nothing else.
fn check_bridges(file: &str, lang: Language, tpl: &str, directive: &str) {
    let first = keys(file, &render(tpl, &[]), lang)
        .into_iter()
        .find(|(r, _)| r == DEEP)
        .unwrap_or_else(|| panic!("{file}: vacuous check, nothing nests deeply:\n{tpl}"));
    check_removes(file, lang, tpl, "ABOVE", directive, &[], &[(DEEP, first.1)]);
}

#[test]
fn next_line_directives_bridge_rust_attributes() {
    let directive = "// codechisel-ignore-next-line complexity/deep-nesting";
    let deeper = "\n#[inline]\npub fn deeper(a: i32) -> i32 {\n{NEST}\n}\n";
    for prefix in [
        "#[inline]\n#[allow(clippy::all)]",
        "#[allow(clippy::all)]",
        "#[cfg_attr(\n    test,\n    deprecated(note = \"use deeper() [soon] )\")\n)]\n#[inline]",
        "#[rustfmt::skip]\n#[must_use = \"returns ] the depth\"]",
    ] {
        let tpl = nest(
            &format!("{{ABOVE}}\n{prefix}\npub fn deep(a: i32) -> i32 {{\n{{NEST}}\n}}\n{deeper}"),
            RS_NEST,
        );
        check_bridges("a.rs", Language::Rust, &tpl, directive);
        check_bridges(
            "a.rs",
            Language::Rust,
            &tpl,
            "/* codechisel-ignore-next-line complexity/deep-nesting */",
        );
    }
    let method = nest(
        "pub struct S;\n\nimpl S {\n    {ABOVE}\n    #[must_use]\n    pub fn deep(&self, a: i32) -> i32 {\n{NEST}\n    }\n}\n",
        RS_NEST,
    );
    check_bridges("a.rs", Language::Rust, &method, directive);
}

#[test]
fn next_line_directives_bridge_python_decorators() {
    let directive = "# codechisel-ignore-next-line complexity/deep-nesting";
    let deeper = "\n\n@cache\ndef deeper(a):\n{NEST}\n";
    for prefix in [
        "@cache",
        "@cache\n@login_required",
        "@retry(\n    times=3,\n)",
        "@route(\n    \"/users/(id\",\n    methods=[\"GET\", \"POST\"],\n)\n@login_required",
        "@app.get('/items/[id]')",
    ] {
        let tpl = nest(
            &format!("{{ABOVE}}\n{prefix}\ndef deep(a):\n{{NEST}}\n{deeper}"),
            PY_NEST,
        );
        check_bridges("a.py", Language::Python, &tpl, directive);
        check_bridges(
            "a.py",
            Language::Python,
            &tpl,
            "# codechisel-ignore-next-line",
        );
    }
}

#[test]
fn next_line_directives_bridge_go_compiler_directives() {
    let deeper = "\n//go:noinline\nfunc Deeper(a int) int {\n{NEST}\n}\n";
    for prefix in ["//go:noinline", "//go:noinline\n//go:nosplit"] {
        let tpl = nest(
            &format!(
                "package p\n\n{{ABOVE}}\n{prefix}\nfunc Deep(a int) int {{\n{{NEST}}\n}}\n{deeper}"
            ),
            GO_NEST,
        );
        check_bridges(
            "a.go",
            Language::Go,
            &tpl,
            "// codechisel-ignore-next-line complexity/deep-nesting",
        );
        check_bridges(
            "a.go",
            Language::Go,
            &tpl,
            "/* codechisel-ignore-next-line complexity/deep-nesting */",
        );
    }
}

#[test]
fn next_line_directives_bridge_c_family_attributes_and_templates() {
    for (file, lang, prefix) in [
        ("a.c", Language::C, "__attribute__((noinline))"),
        ("a.c", Language::C, "static"),
        ("a.cpp", Language::Cpp, "[[nodiscard]]"),
        ("a.cpp", Language::Cpp, "template <typename T>"),
        (
            "a.cpp",
            Language::Cpp,
            "template <typename T>\n[[nodiscard]]",
        ),
    ] {
        let tpl = nest(
            &format!(
                "{{ABOVE}}\n{prefix}\nint deep(int a) {{\n{{NEST}}\n}}\n\n{prefix}\nint deeper(int a) {{\n{{NEST}}\n}}\n"
            ),
            C_NEST,
        );
        for directive in [
            "// codechisel-ignore-next-line complexity/deep-nesting",
            "/* codechisel-ignore-next-line complexity/deep-nesting */",
        ] {
            check_bridges(file, lang, &tpl, directive);
        }
    }
    for prefix in ["[Obsolete]", "[Obsolete]\n    [Fact(Skip = \"slow\")]"] {
        let tpl = nest(
            &format!(
                "public class Deep {{\n    {{ABOVE}}\n    {prefix}\n    public static int deep(int a) {{\n{{NEST}}\n    }}\n\n    {prefix}\n    public static int deeper(int a) {{\n{{NEST}}\n    }}\n}}\n"
            ),
            C_NEST,
        );
        check_bridges(
            "A.cs",
            Language::CSharp,
            &tpl,
            "// codechisel-ignore-next-line complexity/deep-nesting",
        );
    }
}

#[test]
fn next_line_directives_bridge_jvm_annotations_and_ts_decorators() {
    let java_deeper = "\n    @SuppressWarnings(\"unchecked\")\n    public static int deeper(int a) {\n{NEST}\n    }\n}\n";
    for prefix in [
        "@SuppressWarnings(\"unchecked\")",
        "@Override\n    @SuppressWarnings(\"unchecked\")",
        "@SuppressWarnings({\n        \"unchecked\",\n        \"rawtypes\",\n    })\n    @Deprecated",
    ] {
        let tpl = nest(
            &format!(
                "public class Deep {{\n    {{ABOVE}}\n    {prefix}\n    public static int deep(int a) {{\n{{NEST}}\n    }}\n{java_deeper}"
            ),
            C_NEST,
        );
        check_bridges(
            "A.java",
            Language::Java,
            &tpl,
            "// codechisel-ignore-next-line complexity/deep-nesting",
        );
        check_bridges(
            "A.java",
            Language::Java,
            &tpl,
            "/* codechisel-ignore-next-line complexity/deep-nesting */",
        );
    }

    let kt_deeper = "\n@Composable\nfun deeper(a: Int): Int {\n{NEST}\n}\n";
    for prefix in [
        "@Composable",
        "@Suppress(\"UNCHECKED_CAST\")\n@Composable",
        "@Preview(\n    name = \"dark (mode)\",\n)\n@Composable",
    ] {
        let tpl = nest(
            &format!("{{ABOVE}}\n{prefix}\nfun deep(a: Int): Int {{\n{{NEST}}\n}}\n{kt_deeper}"),
            KT_NEST,
        );
        check_bridges(
            "a.kt",
            Language::Kotlin,
            &tpl,
            "// codechisel-ignore-next-line complexity/deep-nesting",
        );
        check_bridges(
            "a.kt",
            Language::Kotlin,
            &tpl,
            "// codechisel-ignore-next-line",
        );
    }

    let ts_deeper = "\n  @memo()\n  deeper(a: number): number {\n{NEST}\n  }\n}\n";
    for prefix in [
        "@memo()",
        "@memo()\n  @trace",
        "@Input({\n    alias: 'x(y',\n  })",
    ] {
        let tpl = nest(
            &format!(
                "export class Deep {{\n  {{ABOVE}}\n  {prefix}\n  deep(a: number): number {{\n{{NEST}}\n  }}\n{ts_deeper}"
            ),
            C_NEST,
        );
        for (file, lang) in [("a.ts", Language::TypeScript), ("a.tsx", Language::Tsx)] {
            check_bridges(
                file,
                lang,
                &tpl,
                "// codechisel-ignore-next-line complexity/deep-nesting",
            );
            check_bridges(
                file,
                lang,
                &tpl,
                "/* codechisel-ignore-next-line complexity/deep-nesting */",
            );
        }
    }
}

#[test]
fn bridging_stops_at_blank_lines_and_at_the_first_declaration() {
    let none: &[(&str, usize)] = &[];
    let cases = [
        (
            "a.rs",
            Language::Rust,
            nest(
                "{ABOVE}\n#[inline]\n\npub fn deep(a: i32) -> i32 {\n{NEST}\n}\n",
                RS_NEST,
            ),
        ),
        (
            "a.rs",
            Language::Rust,
            nest(
                "{ABOVE}\n#[inline]\npub fn shallow() {}\npub fn deep(a: i32) -> i32 {\n{NEST}\n}\n",
                RS_NEST,
            ),
        ),
        (
            "a.py",
            Language::Python,
            nest("{ABOVE}\n@cache\n\ndef deep(a):\n{NEST}\n", PY_NEST),
        ),
        (
            "a.py",
            Language::Python,
            nest(
                "{ABOVE}\n@cache\ndef shallow():\n    return 0\ndef deep(a):\n{NEST}\n",
                PY_NEST,
            ),
        ),
        (
            "a.go",
            Language::Go,
            nest(
                "package p\n\n{ABOVE}\n//go:noinline\n\nfunc Deep(a int) int {\n{NEST}\n}\n",
                GO_NEST,
            ),
        ),
        (
            "a.kt",
            Language::Kotlin,
            nest(
                "{ABOVE}\n@Composable\n\nfun shallow() {}\nfun deep(a: Int): Int {\n{NEST}\n}\n",
                KT_NEST,
            ),
        ),
    ];
    for (file, lang, tpl) in cases {
        let line = if lang == Language::Python { "#" } else { "//" };
        let directive = format!("{line} codechisel-ignore-next-line complexity/deep-nesting");
        check_removes(file, lang, &tpl, "ABOVE", &directive, &[], none);
    }
}

const PY_DOCS: &str = "{ABOVE}
def get_user(user_id):  {INLINE}
    {BODY}
    \"\"\"Get the user.\"\"\"  {TAIL}
    return db.find(user_id)


def get_order(order_id):
    \"\"\"Get the order.\"\"\"
    return db.find(order_id)
";

#[test]
fn python_docstring_suppression_reaches_the_docstring_from_the_def_line() {
    let doc_line = line_of(&render(PY_DOCS, &[]), "Get the user.");
    let expected = [(DOCS, doc_line)];
    for (slot, directive) in [
        (
            "ABOVE",
            "# codechisel-ignore-next-line docs/parroting-docstring",
        ),
        ("ABOVE", "# codechisel-ignore-next-line"),
        (
            "ABOVE",
            "# codechisel-ignore-next-line: docs/parroting-docstring -- generated client",
        ),
        ("INLINE", "# codechisel-ignore docs/parroting-docstring"),
        ("INLINE", "# codechisel-ignore"),
        (
            "BODY",
            "# codechisel-ignore-next-line docs/parroting-docstring",
        ),
        ("TAIL", "# codechisel-ignore docs/parroting-docstring"),
    ] {
        check_removes(
            "a.py",
            Language::Python,
            PY_DOCS,
            slot,
            directive,
            &[],
            &expected,
        );
    }
    for (slot, directive) in [
        (
            "ABOVE",
            "# codechisel-ignore-next-line complexity/deep-nesting",
        ),
        ("ABOVE", "# codechisel-ignore-next-line docs/does-not-exist"),
        ("ABOVE", "# codechisel-ignore docs/parroting-docstring"),
        (
            "ABOVE",
            "# codechisel-ignore-next-line docs/parroting-docstring\n",
        ),
        (
            "INLINE",
            "# codechisel-ignore-next-line docs/parroting-docstring",
        ),
        ("BODY", "# codechisel-ignore docs/parroting-docstring"),
    ] {
        check_removes("a.py", Language::Python, PY_DOCS, slot, directive, &[], &[]);
    }
}

#[test]
fn python_docstring_suppression_handles_decorators_methods_and_nesting() {
    let directive = "# codechisel-ignore-next-line docs/parroting-docstring";
    let first_doc = |tpl: &str| {
        let line = keys("a.py", &render(tpl, &[]), Language::Python)
            .into_iter()
            .find(|(r, _)| r == DOCS)
            .unwrap_or_else(|| panic!("vacuous check, no parroting docstring:\n{tpl}"))
            .1;
        [(DOCS, line)]
    };
    for tpl in [
        "{ABOVE}\n@cache\n@retry(\n    times=3,\n)\ndef get_user(user_id):\n    \"\"\"Get the user.\"\"\"\n    return db.find(user_id)\n",
        "{ABOVE}\ndef get_user(user_id):\n    \"\"\"\n    Get the user.\n    \"\"\"\n    return db.find(user_id)\n",
        "{ABOVE}\ndef get_user(user_id):\n    # Primary lookup path.\n    \"\"\"Get the user.\"\"\"\n    return db.find(user_id)\n",
        "class Repo:\n    {ABOVE}\n    def get_user(self, user_id):\n        \"\"\"Get the user.\"\"\"\n        return self.db.find(user_id)\n",
        // Only the outer docstring belongs to the targeted `def`.
        "{ABOVE}\ndef get_user(user_id):\n    \"\"\"Get the user.\"\"\"\n    def find_user(user_id):\n        \"\"\"Find the user.\"\"\"\n        return db.find(user_id)\n    return find_user(user_id)\n",
    ] {
        check_removes(
            "a.py",
            Language::Python,
            tpl,
            "ABOVE",
            directive,
            &[],
            &first_doc(tpl),
        );
    }
}

#[test]
fn python_stacked_directives_cover_deep_nesting_and_the_docstring() {
    let tpl = "{ABOVE}\ndef get_user(a):\n    \"\"\"Get the user.\"\"\"\n{NEST}\n";
    let tpl = nest(tpl, PY_NEST);
    let stack = "# codechisel-ignore-next-line complexity/deep-nesting\n# codechisel-ignore-next-line docs/parroting-docstring";
    let blank = render(&tpl, &[("ABOVE", "\n")]);
    let expected = [
        (DEEP, line_of(&blank, "def get_user")),
        (DOCS, line_of(&blank, "Get the user.")),
    ];
    check_removes(
        "a.py",
        Language::Python,
        &tpl,
        "ABOVE",
        stack,
        &[],
        &expected,
    );
}

/// One cleanable file per language: each Tier 1 rule fires twice (or three times for empty
/// blocks), and every instance but one is suppressed.
struct Kit {
    file: &'static str,
    lang: Language,
    src: &'static str,
    /// Occurrences of each needle left after cleaning.
    after: &'static [(&'static str, usize)],
}

const TS_KIT: &str = "export function isAdult(age: number): boolean {
  // codechisel-ignore-next-line expr/redundant-bool -- mirrors the spec table
  if (age >= 18) {
    return true;
  } else {
    return false;
  }
}

export function isMinor(age: number): boolean {
  if (age < 18) {
    return true;
  } else {
    return false;
  }
}

export function run(ready: boolean, x: number): void {
  // codechisel-ignore-next-line comment/narration
  // Check if ready
  if (ready) {
    work();
  }

  // Check if ready
  if (ready) {
    work();
  }

  // codechisel-ignore-next-line comment/divider-banner
  // ==========
  work();

  // ==========
  work();

  // codechisel-ignore-next-line comment/emoji-noise
  // 🚀 Fetch the user profile
  work();

  // 🚀 Fetch the user profile
  work();

  // codechisel-ignore-next-line syntax/empty-block
  if (x > 0) { work(); } else {}
  /* codechisel-ignore syntax/empty-block */ if (x > 1) { work(); } else {}
  if (x > 2) { work(); } else {}
  work();
}
";

const C_KIT_AFTER: &[(&str, usize)] = &[
    ("// Check if ready", 1),
    ("// ==========", 1),
    ("🚀", 1),
    ("Fetch the user profile", 2),
    ("return true", 1),
    ("else {}", 2),
];

const JS_KIT: &str = "export function isAdult(age) {
  // codechisel-ignore-next-line expr/redundant-bool -- mirrors the spec table
  if (age >= 18) {
    return true;
  } else {
    return false;
  }
}

export function isMinor(age) {
  if (age < 18) {
    return true;
  } else {
    return false;
  }
}

export function run(ready, x) {
  // codechisel-ignore-next-line comment/narration
  // Check if ready
  if (ready) {
    work();
  }

  // Check if ready
  if (ready) {
    work();
  }

  // codechisel-ignore-next-line comment/divider-banner
  // ==========
  work();

  // ==========
  work();

  // codechisel-ignore-next-line comment/emoji-noise
  // 🚀 Fetch the user profile
  work();

  // 🚀 Fetch the user profile
  work();

  // codechisel-ignore-next-line syntax/empty-block
  if (x > 0) { work(); } else {}
  if (x > 2) { work(); } else {}
  if (x > 1) {
    work();
  } else {} // codechisel-ignore syntax/empty-block
}
";

const PY_KIT: &str = "def is_none(x):
    # codechisel-ignore-next-line expr/redundant-bool -- mirrors the spec table
    if x is None:
        return True
    else:
        return False


def is_set(x):
    if x is not None:
        return True
    else:
        return False


def run(ready, x):
    # codechisel-ignore-next-line comment/narration
    # Check if ready
    if ready:
        work()

    # Check if ready
    if ready:
        work()

    # codechisel-ignore-next-line comment/divider-banner
    # ==========
    work()

    # ==========
    work()

    # codechisel-ignore-next-line comment/emoji-noise
    # 🚀 Fetch the user profile
    work()

    # 🚀 Fetch the user profile
    work()

    if x > 0:
        work()
    # codechisel-ignore-next-line syntax/empty-block
    else:
        pass
    if x > 1:
        work()
    else:
        pass
    work()
";

const PY_KIT_AFTER: &[(&str, usize)] = &[
    ("# Check if ready", 1),
    ("# ==========", 1),
    ("🚀", 1),
    ("Fetch the user profile", 2),
    ("return True", 1),
    ("pass", 1),
    ("return x is not None", 1),
];

const GO_KIT: &str = "package p

func IsAdult(age int) bool {
    // codechisel-ignore-next-line expr/redundant-bool -- mirrors the spec table
    if age >= 18 { return true } else { return false }
}

func IsMinor(age int) bool {
    if age < 18 { return true } else { return false }
}

func run(ready bool, x int) {
    // codechisel-ignore-next-line comment/narration
    // Check if ready
    if ready {
        work()
    }

    // Check if ready
    if ready {
        work()
    }

    // codechisel-ignore-next-line comment/divider-banner
    // ==========
    work()

    // ==========
    work()

    // codechisel-ignore-next-line comment/emoji-noise
    // 🚀 Fetch the user profile
    work()

    // 🚀 Fetch the user profile
    work()

    // codechisel-ignore-next-line syntax/empty-block
    if x > 0 { work() } else {}
    if x > 2 { work() } else {}
    if x > 1 {
        work()
    } else {} // codechisel-ignore syntax/empty-block
}
";

const RS_KIT: &str = "pub fn is_adult(age: u32) -> bool {
    // codechisel-ignore-next-line expr/redundant-bool -- mirrors the spec table
    if age >= 18 { return true; } else { return false; }
}

pub fn is_minor(age: u32) -> bool {
    if age < 18 { return true; } else { return false; }
}

pub fn run(ready: bool, x: i32) {
    // codechisel-ignore-next-line comment/narration
    // Check if ready
    if ready {
        work();
    }

    // Check if ready
    if ready {
        work();
    }

    // codechisel-ignore-next-line comment/divider-banner
    // ==========
    work();

    // ==========
    work();

    // codechisel-ignore-next-line comment/emoji-noise
    // 🚀 Fetch the user profile
    work();

    // 🚀 Fetch the user profile
    work();

    // codechisel-ignore-next-line syntax/empty-block
    if x > 0 { work(); } else {}
    if x > 2 { work(); } else {}
    if x > 1 {
        work();
    } else {} // codechisel-ignore syntax/empty-block
}
";

const JAVA_KIT: &str = "public class Kit {
    public static boolean isAdult(int age) {
        // codechisel-ignore-next-line expr/redundant-bool -- mirrors the spec table
        if (age >= 18) { return true; } else { return false; }
    }

    public static boolean isMinor(int age) {
        if (age < 18) { return true; } else { return false; }
    }

    public static void run(boolean ready, int x) {
        // codechisel-ignore-next-line comment/narration
        // Check if ready
        if (ready) {
            work();
        }

        // Check if ready
        if (ready) {
            work();
        }

        // codechisel-ignore-next-line comment/divider-banner
        // ==========
        work();

        // ==========
        work();

        // codechisel-ignore-next-line comment/emoji-noise
        // 🚀 Fetch the user profile
        work();

        // 🚀 Fetch the user profile
        work();

        // codechisel-ignore-next-line syntax/empty-block
        if (x > 0) { work(); } else {}
        if (x > 2) { work(); } else {}
        if (x > 1) {
            work();
        } else {} // codechisel-ignore syntax/empty-block
    }
}
";

const KT_KIT: &str = "fun isAdult(age: Int): Boolean {
    // codechisel-ignore-next-line expr/redundant-bool -- mirrors the spec table
    if (age >= 18) { return true } else { return false }
}

fun isMinor(age: Int): Boolean {
    if (age < 18) { return true } else { return false }
}

fun run(ready: Boolean, x: Int) {
    // codechisel-ignore-next-line comment/narration
    // Check if ready
    if (ready) {
        work()
    }

    // Check if ready
    if (ready) {
        work()
    }

    // codechisel-ignore-next-line comment/divider-banner
    // ==========
    work()

    // ==========
    work()

    // codechisel-ignore-next-line comment/emoji-noise
    // 🚀 Fetch the user profile
    work()

    // 🚀 Fetch the user profile
    work()

    // codechisel-ignore-next-line syntax/empty-block
    if (x > 0) { work() } else {}
    if (x > 2) { work() } else {}
    if (x > 1) {
        work()
    } else {} // codechisel-ignore syntax/empty-block
}
";

fn kits() -> Vec<Kit> {
    vec![
        Kit {
            file: "kit.ts",
            lang: Language::TypeScript,
            src: TS_KIT,
            after: C_KIT_AFTER,
        },
        Kit {
            file: "kit.tsx",
            lang: Language::Tsx,
            src: TS_KIT,
            after: C_KIT_AFTER,
        },
        Kit {
            file: "kit.js",
            lang: Language::JavaScript,
            src: JS_KIT,
            after: C_KIT_AFTER,
        },
        Kit {
            file: "kit.jsx",
            lang: Language::Jsx,
            src: JS_KIT,
            after: C_KIT_AFTER,
        },
        Kit {
            file: "kit.py",
            lang: Language::Python,
            src: PY_KIT,
            after: PY_KIT_AFTER,
        },
        Kit {
            file: "kit.go",
            lang: Language::Go,
            src: GO_KIT,
            after: C_KIT_AFTER,
        },
        Kit {
            file: "kit.rs",
            lang: Language::Rust,
            src: RS_KIT,
            after: C_KIT_AFTER,
        },
        Kit {
            file: "Kit.java",
            lang: Language::Java,
            src: JAVA_KIT,
            after: C_KIT_AFTER,
        },
        Kit {
            file: "kit.kt",
            lang: Language::Kotlin,
            src: KT_KIT,
            after: C_KIT_AFTER,
        },
        Kit {
            file: "kit.c",
            lang: Language::C,
            src: c_family(JS_KIT).leak(),
            after: C_KIT_AFTER,
        },
        Kit {
            file: "kit.cpp",
            lang: Language::Cpp,
            src: c_family(JS_KIT).leak(),
            after: C_KIT_AFTER,
        },
        Kit {
            file: "Kit.cs",
            lang: Language::CSharp,
            src: csharp(JAVA_KIT).leak(),
            after: C_KIT_AFTER,
        },
    ]
}

fn directive_lines(src: &str) -> Vec<&str> {
    src.lines()
        .filter(|l| l.contains("codechisel-ignore"))
        .collect()
}

/// Cleans `kit` to a fixed point and checks that only the unsuppressed instances changed.
fn clean_kit(kit: &Kit) -> String {
    let first = clean_source_snippet(kit.file, kit.src, kit.lang).unwrap();
    let file = kit.file;
    let cleaned = &first.cleaned;
    assert!(
        first.file.skipped_reason.is_none(),
        "{file}: {:?}",
        first.file.skipped_reason
    );
    let safe: Vec<&str> = first
        .findings
        .iter()
        .filter(|f| f.tier == Tier::Safe)
        .map(|f| f.rule_id.as_str())
        .collect();
    let mut sorted = safe.clone();
    sorted.sort_unstable();
    let mut want = TIER1.to_vec();
    want.sort_unstable();
    assert_eq!(
        sorted, want,
        "{file}: one unsuppressed finding per Tier 1 rule"
    );
    for rule in TIER1 {
        assert_eq!(
            first.file.rule_counts.get(*rule),
            Some(&1),
            "{file}: {rule} edits\n{cleaned}"
        );
    }
    assert_eq!(
        first.file.rule_counts.len(),
        TIER1.len(),
        "{file}: {:?}",
        first.file.rule_counts
    );
    assert_eq!(
        directive_lines(cleaned),
        directive_lines(kit.src),
        "{file}: directives must survive byte for byte\n{cleaned}"
    );
    for (needle, count) in kit.after {
        assert_eq!(
            cleaned.matches(needle).count(),
            *count,
            "{file}: `{needle}` after cleaning\n{cleaned}"
        );
    }

    let again = clean_source_snippet(file, cleaned, kit.lang).unwrap();
    assert_eq!(
        again.file.edits_applied, 0,
        "{file}: second clean must be a no-op\n{}",
        again.cleaned
    );
    assert_eq!(&again.cleaned, cleaned);
    assert!(
        again.findings.iter().all(|f| f.tier != Tier::Safe),
        "{file}: suppressed findings must stay suppressed after cleaning: {:?}",
        again.findings
    );
    first.cleaned
}

#[test]
fn multi_pass_clean_keeps_suppressed_tier1_findings_and_their_directives() {
    for kit in kits() {
        clean_kit(&kit);
    }
}

/// Removes every directive comment, dropping lines that held nothing else.
fn strip_directives(src: &str) -> String {
    let mut out = String::new();
    for line in src.lines() {
        let mut line = line.to_string();
        if let Some(pos) = line.find("codechisel-ignore") {
            let head = &line[..pos];
            let start = ["//", "#", "/*"]
                .iter()
                .filter_map(|p| head.rfind(p))
                .max()
                .unwrap();
            line = if line[start..].starts_with("/*") {
                let end = line.find("*/").unwrap() + 2;
                format!("{}{}", &line[..start], line[end..].trim_start())
            } else {
                line[..start].trim_end().to_string()
            };
            if line.trim().is_empty() {
                continue;
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

#[test]
fn kit_findings_fire_without_their_directives() {
    for kit in kits() {
        let empties = if kit.lang == Language::Python { 2 } else { 3 };
        let expected = |rule: &str| if rule == EMPTY { empties } else { 2 };
        let bare = strip_directives(kit.src);
        assert!(!bare.contains("codechisel"), "{}:\n{bare}", kit.file);
        let result = clean_source_snippet(kit.file, &bare, kit.lang).unwrap();
        for rule in TIER1 {
            assert_eq!(
                result.file.rule_counts.get(*rule),
                Some(&expected(rule)),
                "{}: {rule} without directives\n{}",
                kit.file,
                result.cleaned
            );
        }
        // Defused directives keep the comment layout. Narration and dividers next to any
        // comment read as paragraphs and headings, so only the other rules are counted.
        let defused = defuse(kit.src);
        let result = clean_source_snippet(kit.file, &defused, kit.lang).unwrap();
        for rule in [BOOL, EMOJI, EMPTY] {
            assert_eq!(
                result.file.rule_counts.get(rule),
                Some(&expected(rule)),
                "{}: {rule} with defused directives\n{}",
                kit.file,
                result.cleaned
            );
        }
    }
}

#[cfg(feature = "native")]
#[test]
fn clean_repo_matches_snippet_clean_and_is_idempotent_on_suppressed_files() {
    use codechisel_core::model::ScanScope;
    use codechisel_core::{clean_repo, scan_repo};
    use std::fs;

    let dir = std::env::temp_dir().join(format!("codechisel-suppressions-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let kits = kits();
    for kit in &kits {
        fs::write(dir.join(kit.file), kit.src).unwrap();
    }

    let scan = scan_repo(&dir, &ScanScope::All).unwrap();
    for file in &scan.files {
        let safe = file
            .findings
            .iter()
            .filter(|f| f.tier == Tier::Safe)
            .count();
        assert_eq!(safe, TIER1.len(), "{}: {:?}", file.path, file.findings);
    }

    let report = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
    assert_eq!(report.files_modified, kits.len(), "{report:?}");
    for kit in &kits {
        let on_disk = fs::read_to_string(dir.join(kit.file)).unwrap();
        assert_eq!(
            on_disk,
            clean_kit(kit),
            "{}: clean_repo and clean_source_snippet disagree",
            kit.file
        );
        let file = report.files.iter().find(|f| f.path == kit.file).unwrap();
        assert_eq!(
            file.edits_applied,
            TIER1.len(),
            "{}: {:?}",
            kit.file,
            file.rule_counts
        );
    }

    let again = clean_repo(&dir, &ScanScope::All, true, None).unwrap();
    assert_eq!(again.files_modified, 0, "{again:?}");
    assert_eq!(again.total_edits, 0, "{again:?}");
    let rescan = scan_repo(&dir, &ScanScope::All).unwrap();
    for file in &rescan.files {
        assert!(
            file.findings.iter().all(|f| f.tier != Tier::Safe),
            "{}: {:?}",
            file.path,
            file.findings
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unknown_or_malformed_rule_scopes_fail_closed() {
    let bodies = [
        "comment/does-not-exist",
        "because legacy",
        "legacy",
        "COMPLEXITY/DEEP-NESTING",
        "complexity",
        "complexity/*",
        "complexity/deep-nesting--legacy",
        "complexity/deep-nesting— legacy",
        "complexity/deep_nesting",
        "*",
        "all",
    ];
    let none: &[(&str, usize)] = &[];
    for fx in fixtures() {
        for scope in bodies {
            let same = fx.comment(&format!("codechisel-ignore {scope}"));
            check_removes(fx.file, fx.lang, &fx.deep_src, "INLINE", &same, &[], none);
            let next = fx.comment(&format!("codechisel-ignore-next-line {scope}"));
            check_removes(fx.file, fx.lang, &fx.deep_src, "ABOVE", &next, &[], none);
            check_removes(
                fx.file,
                fx.lang,
                &fx.bool_src,
                "ABOVE",
                &fx.comment(&format!("codechisel-ignore-next-line: {scope}")),
                &[],
                none,
            );
        }
        // A known rule next to an unknown one still applies, and only to itself.
        let emoji = fx.comment("🚀 Fetch the user profile");
        let mixed = fx
            .comment("codechisel-ignore-next-line complexity/deep-nesting, comment/does-not-exist");
        check_suppresses(
            fx.file,
            fx.lang,
            &fx.deep_src,
            "ABOVE",
            &mixed,
            &[("INLINE", emoji.as_str())],
            &[DEEP],
        );
    }
}

#[test]
fn lookalike_prefixes_are_not_directives() {
    let above = [
        "codechisel-ignore-foo",
        "codechisel-ignored",
        "codechisel-ignores complexity/deep-nesting",
        "codechisel-ignore-next-lines",
        "codechisel-ignore-next-line-foo complexity/deep-nesting",
        "codechisel-ignore-nextline",
        "codechisel-ignore_next_line",
        "codechisel-ignore-next",
        "codechisel ignore-next-line",
        "see codechisel-ignore-next-line",
        "- codechisel-ignore-next-line",
        "`codechisel-ignore-next-line`",
    ];
    let inline = [
        "codechisel-ignorefoo",
        "codechisel-ignore-foo",
        "codechisel-ignore/complexity",
        "see codechisel-ignore",
        "nocodechisel-ignore",
    ];
    for fx in fixtures() {
        for text in above {
            for comment in fx.forms(text) {
                check_keeps(fx.file, fx.lang, &fx.deep_src, "ABOVE", &comment, &[]);
                check_keeps(fx.file, fx.lang, &fx.bool_src, "ABOVE", &comment, &[]);
            }
        }
        for text in inline {
            for comment in fx.forms(text) {
                check_keeps(fx.file, fx.lang, &fx.deep_src, "INLINE", &comment, &[]);
            }
        }
    }
}

/// Code placed right above the deep function header whose string literals hold directive text.
fn string_lines_above(lang: Language) -> Vec<&'static str> {
    match lang {
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx => vec![
            "const note = \"// codechisel-ignore-next-line\";",
            "const note = '/* codechisel-ignore-next-line */';",
            "const note = `// codechisel-ignore-next-line`;",
            "const note = `\n// codechisel-ignore-next-line`;",
            "const note = `${1} // codechisel-ignore-next-line`;",
            "const re = /\\/\\/ codechisel-ignore-next-line/;",
        ],
        Language::Python => vec![
            "NOTE = \"# codechisel-ignore-next-line\"",
            "NOTE = '# codechisel-ignore-next-line'",
            "NOTE = '''# codechisel-ignore-next-line'''",
            "NOTE = \"\"\"\n# codechisel-ignore-next-line\"\"\"",
            "\"\"\"# codechisel-ignore-next-line\"\"\"",
            "NOTE = r\"# codechisel-ignore-next-line\"",
            "NOTE = f\"# codechisel-ignore-next-line {1}\"",
            "NOTE = b\"# codechisel-ignore-next-line\"",
        ],
        Language::Go => vec![
            "var note = \"// codechisel-ignore-next-line\"",
            "var note = `// codechisel-ignore-next-line`",
            "var note = `\n// codechisel-ignore-next-line`",
            "var note = \"/* codechisel-ignore-next-line */\"",
        ],
        Language::Rust => vec![
            "const NOTE: &str = \"// codechisel-ignore-next-line\";",
            "const NOTE: &str = r#\"// codechisel-ignore-next-line\"#;",
            "const NOTE: &str = r#\"\n// codechisel-ignore-next-line\"#;",
            "const NOTE: &str = \"/* codechisel-ignore-next-line */\";",
            "const NOTE: &[u8] = b\"// codechisel-ignore-next-line\";",
        ],
        Language::Java => vec![
            "static String note = \"// codechisel-ignore-next-line\";",
            "static String note = \"/* codechisel-ignore-next-line */\";",
            "static String note = \"a\" +\n        \"// codechisel-ignore-next-line\";",
        ],
        Language::Kotlin => vec![
            "val note = \"// codechisel-ignore-next-line\"",
            "val note = \"\"\"// codechisel-ignore-next-line\"\"\"",
            "val note = \"\"\"\n// codechisel-ignore-next-line\"\"\"",
            "val note = \"${1} /* codechisel-ignore-next-line */\"",
        ],
        Language::C => vec![
            "const char *note = \"// codechisel-ignore-next-line\";",
            "const char *note = \"/* codechisel-ignore-next-line */\";",
            "const char *note = \"a\"\n    \"// codechisel-ignore-next-line\";",
        ],
        Language::Cpp => vec![
            "const char *note = \"// codechisel-ignore-next-line\";",
            "const char *note = R\"(// codechisel-ignore-next-line)\";",
            "const char *note = R\"x(\n// codechisel-ignore-next-line)x\";",
        ],
        Language::CSharp => vec![
            "static string note = \"// codechisel-ignore-next-line\";",
            "static string note = @\"\n// codechisel-ignore-next-line\";",
            "static string note = $\"{1} /* codechisel-ignore-next-line */\";",
            "static string note = \"\"\"// codechisel-ignore-next-line\"\"\";",
        ],
    }
}

/// A statement right after the deep function's `{` whose string holds same-line directive text.
fn string_on_header(lang: Language) -> Vec<&'static str> {
    match lang {
        Language::TypeScript | Language::Tsx => vec![
            "const s: string = \"// codechisel-ignore\";",
            "const s = `/* codechisel-ignore */`;",
        ],
        Language::JavaScript | Language::Jsx => vec![
            "const s = '// codechisel-ignore';",
            "const s = `/* codechisel-ignore */`;",
        ],
        Language::Python => Vec::new(),
        Language::Go => vec![
            "_ = \"// codechisel-ignore\"",
            "_ = `/* codechisel-ignore */`",
        ],
        Language::Rust => vec![
            "let _s = r#\"// codechisel-ignore\"#;",
            "let _s = \"/* codechisel-ignore */\";",
        ],
        Language::Java => vec![
            "String s = \"// codechisel-ignore\";",
            "String s = \"/* codechisel-ignore */\";",
        ],
        Language::Kotlin => vec![
            "val s = \"\"\"// codechisel-ignore\"\"\"",
            "val s = \"/* codechisel-ignore */\"",
        ],
        Language::C => vec![
            "const char *s = \"// codechisel-ignore\";",
            "const char *s = \"/* codechisel-ignore */\";",
        ],
        Language::Cpp => vec![
            "auto s = R\"(// codechisel-ignore)\";",
            "auto s = \"/* codechisel-ignore */\";",
        ],
        Language::CSharp => vec![
            "var s = @\"// codechisel-ignore\";",
            "var s = \"/* codechisel-ignore */\";",
        ],
    }
}

#[test]
fn directive_text_inside_strings_never_suppresses() {
    for fx in fixtures() {
        for text in string_lines_above(fx.lang) {
            check_keeps(fx.file, fx.lang, &fx.deep_src, "ABOVE", text, &[]);
        }
        for text in string_on_header(fx.lang) {
            check_keeps(fx.file, fx.lang, &fx.deep_src, "INLINE", text, &[]);
        }
    }
    // Default parameter values sit on the header line itself.
    for (file, lang, header) in [
        (
            "a.ts",
            Language::TypeScript,
            "export function deep(a: number, s = \"// codechisel-ignore\"): number {",
        ),
        (
            "a.js",
            Language::JavaScript,
            "export function deep(a, s = `/* codechisel-ignore */`) {",
        ),
        (
            "a.kt",
            Language::Kotlin,
            "fun deep(a: Int, s: String = \"// codechisel-ignore\"): Int {",
        ),
    ] {
        let nest_body = if lang == Language::Kotlin {
            KT_NEST
        } else {
            C_NEST
        };
        let src = format!("{header}\n{nest_body}\n}}\n");
        assert!(fires(file, &src, lang, DEEP, 1), "{file}:\n{src}");
    }
    for header in [
        "def deep(a, s=\"# codechisel-ignore\"):",
        "def deep(a, s='''# codechisel-ignore'''):",
    ] {
        let src = format!("{header}\n{PY_NEST}\n");
        assert!(fires("a.py", &src, Language::Python, DEEP, 1), "{src}");
    }
}

#[test]
fn doc_comments_shebangs_and_multi_line_blocks_never_suppress() {
    let rule = "complexity/deep-nesting";
    for fx in fixtures() {
        let mut above: Vec<String> = match fx.lang {
            Language::Rust => vec![
                format!("/// codechisel-ignore-next-line {rule}"),
                format!("//! codechisel-ignore-next-line {rule}"),
                format!("/** codechisel-ignore-next-line {rule} */"),
                format!("/*! codechisel-ignore-next-line {rule} */"),
                format!("//// codechisel-ignore-next-line {rule}"),
            ],
            Language::Go => vec![
                format!("/// codechisel-ignore-next-line {rule}"),
                format!("/** codechisel-ignore-next-line {rule} */"),
            ],
            Language::Python => vec![
                format!("#! codechisel-ignore-next-line {rule}"),
                "#!codechisel-ignore-next-line".to_string(),
                format!("## codechisel-ignore-next-line {rule}"),
            ],
            _ => vec![
                format!("/** codechisel-ignore-next-line {rule} */"),
                "/**codechisel-ignore-next-line*/".to_string(),
            ],
        };
        let mut inline = Vec::new();
        if fx.block {
            above.push(format!("/*\n codechisel-ignore-next-line {rule}\n*/"));
            // Ends on the line right above the header.
            above.push(format!("/* codechisel-ignore-next-line {rule}\n */"));
            above.push(format!("/*\ncodechisel-ignore-next-line {rule} */"));
            // Starts on the header line itself.
            inline.push(format!("/* codechisel-ignore {rule}\n */"));
            inline.push("/*\n codechisel-ignore */".to_string());
        }
        for text in &above {
            check_keeps(fx.file, fx.lang, &fx.deep_src, "ABOVE", text, &[]);
        }
        for text in &inline {
            check_keeps(fx.file, fx.lang, &fx.deep_src, "INLINE", text, &[]);
        }
    }
}

#[test]
fn emoji_prefixed_directives_are_neither_stripped_nor_honored() {
    for fx in fixtures() {
        let cases = [
            (
                &fx.deep_src,
                "INLINE",
                "🚀 codechisel-ignore complexity/deep-nesting",
            ),
            (&fx.deep_src, "INLINE", "🚀 codechisel-ignore"),
            (&fx.deep_src, "INLINE", "🚀codechisel-ignore"),
            (
                &fx.bool_src,
                "ABOVE",
                "🚀 codechisel-ignore-next-line expr/redundant-bool",
            ),
            (&fx.bool_src, "ABOVE", "✨ CODECHISEL-IGNORE-NEXT-LINE"),
        ];
        let trailing_bool = (!fx.bool_inline_leading && fx.bool_src.contains("{INLINE}"))
            .then_some((
                &fx.bool_src,
                "INLINE",
                "🚀 codechisel-ignore expr/redundant-bool",
            ));
        for (tpl, slot, body) in cases.into_iter().chain(trailing_bool) {
            let line = slot_line(tpl, slot);
            let directive = fx.comment(body);
            check_keeps(fx.file, fx.lang, tpl, slot, &directive, &[]);
            let src = render(tpl, &[(slot, &directive)]);
            assert!(
                !fires(fx.file, &src, fx.lang, EMOJI, line),
                "{}: stripping the emoji would uncover a live directive:\n{src}",
                fx.file
            );
            let cleaned = clean_source_snippet(fx.file, &src, fx.lang)
                .unwrap()
                .cleaned;
            assert!(
                cleaned.lines().any(|l| l.contains(&directive)),
                "{}: `{directive}` must survive cleaning:\n{cleaned}",
                fx.file
            );
            // The same comment without the directive keyword is ordinary emoji noise.
            let control = render(tpl, &[(slot, &defuse(&directive))]);
            assert!(
                fires(fx.file, &control, fx.lang, EMOJI, line),
                "{}: vacuous check:\n{control}",
                fx.file
            );
        }
    }
}

#[test]
fn unrelated_directives_do_not_turn_narration_into_a_paragraph_or_dividers_into_headings() {
    let none: &[(&str, usize)] = &[];
    for fx in fixtures() {
        let src = &fx.comments_src;
        let narration_line = slot_line(src, "NARRATION") + 1;
        let divider_line = slot_line(src, "DIVIDER") + 1;
        let blank = render(src, &[]);
        assert!(
            fires(fx.file, &blank, fx.lang, NARRATION, narration_line),
            "{}:\n{blank}",
            fx.file
        );
        assert!(
            fires(fx.file, &blank, fx.lang, DIVIDER, divider_line),
            "{}:\n{blank}",
            fx.file
        );

        let mut unrelated = Vec::new();
        for body in [
            "codechisel-ignore-next-line expr/redundant-bool",
            "codechisel-ignore-next-line comment/does-not-exist",
            "codechisel-ignore expr/redundant-bool",
            "codechisel-ignore",
            "CODECHISEL-IGNORE-NEXT-LINE syntax/empty-block -- unrelated",
        ] {
            unrelated.extend(fx.forms(body));
        }
        for directive in &unrelated {
            check_removes(fx.file, fx.lang, src, "NARRATION", directive, &[], none);
            check_removes(fx.file, fx.lang, src, "DIVIDER", directive, &[], none);
        }
        let stack = format!(
            "{}\n{}",
            fx.comment("codechisel-ignore-next-line expr/redundant-bool"),
            fx.comment("codechisel-ignore-next-line syntax/empty-block")
        );
        check_removes(fx.file, fx.lang, src, "NARRATION", &stack, &[], none);
        check_removes(fx.file, fx.lang, src, "DIVIDER", &stack, &[], none);

        for directive in fx.forms("codechisel-ignore-next-line comment/narration") {
            check_suppresses(
                fx.file,
                fx.lang,
                src,
                "NARRATION",
                &directive,
                &[],
                &[NARRATION],
            );
        }
        for directive in fx.forms("codechisel-ignore-next-line comment/divider-banner") {
            check_suppresses(
                fx.file,
                fx.lang,
                src,
                "DIVIDER",
                &directive,
                &[],
                &[DIVIDER],
            );
        }
        for directive in fx.forms("codechisel-ignore-next-line") {
            check_suppresses(
                fx.file,
                fx.lang,
                src,
                "NARRATION",
                &directive,
                &[],
                &[NARRATION],
            );
            check_suppresses(
                fx.file,
                fx.lang,
                src,
                "DIVIDER",
                &directive,
                &[],
                &[DIVIDER],
            );
        }
    }
}

#[test]
fn directives_inside_a_body_or_on_its_last_line_leave_the_header_alone() {
    let none: &[(&str, usize)] = &[];
    for fx in fixtures() {
        for body in [
            "codechisel-ignore",
            "codechisel-ignore complexity/deep-nesting",
            "codechisel-ignore-next-line",
            "codechisel-ignore-next-line complexity/deep-nesting",
        ] {
            for directive in fx.forms(body) {
                check_removes(
                    fx.file,
                    fx.lang,
                    &fx.deep_src,
                    "BODY",
                    &directive,
                    &[],
                    none,
                );
            }
        }
        for body in [
            "codechisel-ignore",
            "codechisel-ignore complexity/deep-nesting",
        ] {
            for directive in fx.forms(body) {
                check_removes(
                    fx.file,
                    fx.lang,
                    &fx.deep_src,
                    "TAIL",
                    &directive,
                    &[],
                    none,
                );
            }
        }
        assert!(fires(
            fx.file,
            &render(&fx.deep_src, &[]),
            fx.lang,
            DEEP,
            fx.header_line()
        ));
    }
}

#[test]
fn crlf_sources_honor_directives() {
    for fx in fixtures() {
        let bool_src = fx.bool_src.replace('\n', "\r\n");
        let deep_src = fx.deep_src.replace('\n', "\r\n");
        for directive in fx.forms("codechisel-ignore-next-line expr/redundant-bool -- legacy") {
            check_suppresses(
                fx.file,
                fx.lang,
                &bool_src,
                "ABOVE",
                &directive,
                &[],
                &[BOOL],
            );
        }
        for directive in fx.forms("codechisel-ignore complexity/deep-nesting") {
            check_suppresses(
                fx.file,
                fx.lang,
                &deep_src,
                "INLINE",
                &directive,
                &[],
                &[DEEP],
            );
        }
        let stack = format!(
            "{}\r\n{}",
            fx.comment("codechisel-ignore-next-line comment/emoji-noise"),
            fx.comment("codechisel-ignore-next-line complexity/deep-nesting")
        );
        let emoji = fx.comment("🚀 Fetch the user profile");
        check_suppresses(
            fx.file,
            fx.lang,
            &deep_src,
            "ABOVE",
            &stack,
            &[("INLINE", emoji.as_str())],
            &[DEEP, EMOJI],
        );
    }
}

#[test]
fn next_line_directive_at_end_of_file_is_harmless() {
    for fx in fixtures() {
        let src = render(&fx.bool_src, &[]);
        let before = keys(fx.file, &src, fx.lang);
        for tail in fx.forms("codechisel-ignore-next-line") {
            for with in [
                format!("{src}{tail}"),
                format!("{src}{tail}\n"),
                format!("{src}\n{tail}"),
            ] {
                assert_eq!(
                    keys(fx.file, &with, fx.lang),
                    before,
                    "{}:\n{with}",
                    fx.file
                );
            }
        }
    }
}

#[test]
fn jsx_text_and_tsx_expression_comments_behave_accurately() {
    for (file, lang) in [("App.jsx", Language::Jsx), ("App.tsx", Language::Tsx)] {
        // Directive-like prose inside JSX element text is not a JS comment and must never suppress.
        let src = "\
export function Card() {
  return (
    <div>
      // codechisel-ignore-next-line expr/redundant-bool
      {(() => {
        if (1 < 2) { return true; } else { return false; }
      })()}
    </div>
  );
}
";
        let found = keys(file, src, lang);
        assert!(
            found.iter().any(|(r, _)| r == BOOL),
            "{file}: JSX text must not suppress findings: {found:?}"
        );

        // Real comment inside a JSX expression container suppresses its target line.
        let suppressed = "\
export function Card() {
  return (
    <div>
      {(() => {
        // codechisel-ignore-next-line expr/redundant-bool
        if (1 < 2) { return true; } else { return false; }
      })()}
    </div>
  );
}
";
        let after = keys(file, suppressed, lang);
        assert!(
            after.iter().all(|(r, _)| r != BOOL),
            "{file}: real comment inside JSX expression should suppress: {after:?}"
        );
    }
}

/// Regression tests for review findings H3, M1, M2, M3 (em-dash), L1, and O(N) stacking.
#[test]
fn single_line_annotated_declarations_and_decorated_fields_never_leak_suppression() {
    // H3: Single-line `@Override public boolean ...` must NOT leak into the method body.
    let java = "\
public class A {
    // codechisel-ignore-next-line
    @Override public boolean isBig(int a) {
        if (a > 3) return true; else return false;
    }
}
";
    assert!(
        keys("A.java", java, Language::Java)
            .iter()
            .any(|(r, _)| r == BOOL),
        "Java single-line annotated method leaked suppression into body"
    );

    let kotlin = "\
class A {
    // codechisel-ignore-next-line
    @Composable fun isBig(a: Int): Boolean {
        if (a > 3) return true else return false
    }
}
";
    assert!(
        keys("A.kt", kotlin, Language::Kotlin)
            .iter()
            .any(|(r, _)| r == BOOL),
        "Kotlin single-line annotated fun leaked suppression into body"
    );

    let rust = "\
// codechisel-ignore-next-line
#[inline] pub fn is_big(a: i32) -> bool {
    if a > 3 { return true; } else { return false; }
}
";
    assert!(
        keys("a.rs", rust, Language::Rust)
            .iter()
            .any(|(r, _)| r == BOOL),
        "Rust single-line attributed fn leaked suppression into body"
    );

    // H3: Decorated fields must NOT bridge to the following method.
    let ts_fields = nest(
        "\
export class Widget {
  // codechisel-ignore-next-line complexity/deep-nesting
  @Input() a: string = '';
  @Input() b: string = '';
  deep(a: number): number {
{NEST}
  }
}
",
        C_NEST,
    );
    assert!(
        keys("a.ts", &ts_fields, Language::TypeScript)
            .iter()
            .any(|(r, _)| r == DEEP),
        "TS decorated fields wrongly bridged to following method"
    );
}

#[test]
fn ast_bridging_handles_complex_decorators_raw_strings_tool_directives_and_jvm_headers() {
    // M1: Python multi-line triple-quoted args, `# )` comments, blank line inside args,
    // and comment between decorators all bridge via AST.
    let py = nest(
        "\
# codechisel-ignore-next-line complexity/deep-nesting
@route(
    \"\"\"
    /users/(id
    \"\"\",

    # smile :)
    methods=[\"GET\"],
)
# between decorators
@login_required
def deep(a):
{NEST}
",
        PY_NEST,
    );
    assert!(
        keys("a.py", &py, Language::Python)
            .iter()
            .all(|(r, _)| r != DEEP),
        "Python complex decorator failed to bridge"
    );

    // M1: Rust raw strings inside attributes (`r"C:\tmp\"` and multi-line `r#"("#`).
    let rust = nest(
        "\
// codechisel-ignore-next-line complexity/deep-nesting
#[doc = r\"C:\\tmp\\\"]
#[doc = r#\"unbalanced ( [
still inside raw string\"#]
pub fn deep(a: i32) -> i32 {
{NEST}
}
",
        RS_NEST,
    );
    assert!(
        keys("a.rs", &rust, Language::Rust)
            .iter()
            .all(|(r, _)| r != DEEP),
        "Rust raw-string attribute failed to bridge"
    );

    // M1: Go empty `//` separator before `//go:noinline` bridges cleanly.
    let go = nest(
        "\
package p

// codechisel-ignore-next-line complexity/deep-nesting
//
//go:noinline
func Deep(a int) int {
{NEST}
}
",
        GO_NEST,
    );
    assert!(
        keys("a.go", &go, Language::Go)
            .iter()
            .all(|(r, _)| r != DEEP),
        "Go empty `//` + `//go:noinline` failed to bridge"
    );

    // M1: Intervening standalone tool directive (`eslint-disable-next-line`).
    let ts_eslint = "\
export function check(age: number): boolean {
  // codechisel-ignore-next-line expr/redundant-bool
  // eslint-disable-next-line no-constant-condition
  if (age >= 18) { return true; } else { return false; }
}
";
    assert!(
        keys("a.ts", ts_eslint, Language::TypeScript)
            .iter()
            .all(|(r, _)| r != BOOL),
        "Directive above eslint-disable-next-line failed to reach target"
    );

    // M2: Java & Kotlin annotated methods allow same-line or between-annotation suppression on the header line.
    let java_same = nest(
        "\
public class A {
    @Override
    public int deep(int a) { // codechisel-ignore complexity/deep-nesting
{NEST}
    }
}
",
        C_NEST,
    );
    assert!(
        keys("A.java", &java_same, Language::Java)
            .iter()
            .all(|(r, _)| r != DEEP),
        "Java same-line suppression on annotated method header failed"
    );

    let kt_between = nest(
        "\
class A {
    @Composable
    // codechisel-ignore-next-line complexity/deep-nesting
    fun deep(a: Int): Int {
{NEST}
    }
}
",
        KT_NEST,
    );
    assert!(
        keys("A.kt", &kt_between, Language::Kotlin)
            .iter()
            .all(|(r, _)| r != DEEP),
        "Kotlin next-line suppression between annotation and fun header failed"
    );

    // M3: Em-dash (`—`) rationale separator works just like `--`.
    let ts_emdash = "\
export function isAdult(age: number): boolean {
  // codechisel-ignore-next-line expr/redundant-bool — explicit for readability
  if (age >= 18) { return true; } else { return false; }
}
";
    assert!(
        keys("a.ts", ts_emdash, Language::TypeScript)
            .iter()
            .all(|(r, _)| r != BOOL),
        "Em-dash rationale separator failed"
    );

    // GoDoc suppression works both above the GoDoc and between the GoDoc and `func`, while
    // an unknown rule ID between GoDoc and `func` still fails closed.
    let go_doc_between = "\
package p

// FormatUser formats the user.
// codechisel-ignore-next-line docs/parroting-docstring
func FormatUser(user string) string {
\treturn user
}
";
    assert!(
        keys("a.go", go_doc_between, Language::Go)
            .iter()
            .all(|(r, _)| r != DOCS),
        "GoDoc suppression between doc and func failed"
    );

    let go_doc_unknown = "\
package p

// FormatUser formats the user.
// codechisel-ignore-next-line typo/rule
func FormatUser(user string) string {
\treturn user
}
";
    assert!(
        keys("a.go", go_doc_unknown, Language::Go)
            .iter()
            .any(|(r, _)| r == DOCS),
        "Unknown rule between GoDoc and func must not hide docs/parroting-docstring"
    );

    // GoDoc immediately following a line with a trailing comment still links to the GoDoc's
    // own first line (not the trailing comment line).
    let go_trailing_before_doc = "\
package p

var x = 1 // note
// FormatUser formats the user.
// codechisel-ignore-next-line docs/parroting-docstring
func FormatUser(user string) string {
\treturn user
}
";
    assert!(
        keys("a.go", go_trailing_before_doc, Language::Go)
            .iter()
            .all(|(r, _)| r != DOCS),
        "Trailing comment on previous line broke GoDoc suppression link"
    );

    // Go directive stacked above `//go:noinline` + `//nolint:gocyclo` still reaches `func`.
    let go_stacked_directives = nest(
        "\
package p

// codechisel-ignore-next-line complexity/deep-nesting
//go:noinline
//nolint:gocyclo
func Deep(a int) int {
{NEST}
}
",
        GO_NEST,
    );
    assert!(
        keys("a.go", &go_stacked_directives, Language::Go)
            .iter()
            .all(|(r, _)| r != DEEP),
        "Go directive above //go:noinline + //nolint failed to reach func"
    );
}

#[test]
fn suppression_inside_license_box_or_go_output_preserves_block_protection() {
    // L1: A suppression comment inside a tall license box must not expose its top border.
    let license = "\
// ==========================================
// Project Foo
// Line 2
// Line 3
// codechisel-ignore-next-line comment/narration
// Line 4
// Copyright 2026 Example Corp
// ==========================================
export const x = 1;
";
    assert!(
        keys("a.ts", license, Language::TypeScript).is_empty(),
        "Suppression inside license box exposed divider: {:?}",
        keys("a.ts", license, Language::TypeScript)
    );

    // L1: A suppression comment inside a Go `// Output:` block must not break verbatim protection.
    let go_output = "\
package p

func ExampleF() {
\t// Output:
\t// codechisel-ignore comment/narration
\t// 🚀 hello
}
";
    assert!(
        keys("a_test.go", go_output, Language::Go).is_empty(),
        "Suppression inside Go Output block exposed verbatim emoji: {:?}",
        keys("a_test.go", go_output, Language::Go)
    );
}

#[test]
fn many_stacked_directives_resolve_linearly() {
    let mut src = String::new();
    for _ in 0..4_000 {
        src.push_str("// codechisel-ignore-next-line comment/narration\n");
    }
    src.push_str("// codechisel-ignore-next-line expr/redundant-bool\n");
    src.push_str(
        "export function f(a: number) {\n  if (a > 0) { return true; } else { return false; }\n}\n",
    );
    // Stack lands on `export function f`, not the `if`, so `BOOL` still fires quickly.
    let start = std::time::Instant::now();
    let found = keys("stack.ts", &src, Language::TypeScript);
    assert!(found.iter().any(|(r, _)| r == BOOL));
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "4,000 stacked directives took {:?}",
        start.elapsed()
    );
}

#[test]
fn invalid_suppression_directives_emit_warnings_while_failing_closed() {
    use codechisel_core::lang::parse_source;
    use codechisel_core::rules::collect_suppression_warnings;

    let src = "\
export function ok(a: number): boolean {
  // codechisel-ignore-next-line expr/redundant-bool -- valid rationale
  if (a > 0) { return true; } else { return false; }
}

export function badId(a: number): boolean {
  // codechisel-ignore-next-line typo/rule
  if (a > 0) { return true; } else { return false; }
}

export function mixed(a: number): boolean {
  // CODECHISEL-IGNORE-NEXT-LINE expr/redundant-bool, unknown/id -- mixed
  if (a > 0) { return true; } else { return false; }
}

// codechisel-ignore-next-line missing dash rationale
export const s = \"// codechisel-ignore-next-line string/not-a-comment\";
/**
 * codechisel-ignore-next-line doc/not-a-directive
 */
export function docOk() { return 1; }
";
    let parsed = parse_source(src, Language::TypeScript).unwrap();
    assert_eq!(parsed.parse_errors, 0);
    let warnings = collect_suppression_warnings(src, parsed.tree.root_node(), Language::TypeScript);
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert_eq!(warnings[0].span.start_line, 7);
    assert_eq!(warnings[0].unknown_tokens, vec!["typo/rule"]);
    assert_eq!(warnings[1].span.start_line, 12);
    assert_eq!(warnings[1].unknown_tokens, vec!["unknown/id"]);
    assert_eq!(warnings[2].span.start_line, 16);
    assert_eq!(
        warnings[2].unknown_tokens,
        vec!["missing", "dash", "rationale"]
    );

    // Valid & mixed valid rule IDs still suppress; unknown-only directives fail closed.
    let found = keys("warn.ts", src, Language::TypeScript);
    assert_eq!(found, vec![(BOOL.to_string(), 8)]);
}

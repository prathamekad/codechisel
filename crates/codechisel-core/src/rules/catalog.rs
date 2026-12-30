//! Canonical catalog of every rule ID the engine can emit, with descriptions,
//! supported languages, safety guarantees, and before/after examples for
//! `.codechisel.toml` validation, SARIF descriptors, and `codechisel explain`.

use crate::model::{Severity, Tier};
use serde::Serialize;

const ALL_LANGUAGES: &[&str] = &[
    "typescript",
    "javascript",
    "python",
    "go",
    "rust",
    "java",
    "kotlin",
];

const WRAPPER_LANGUAGES: &[&str] = &["typescript", "javascript", "python", "go", "rust"];

const TRY_CATCH_LANGUAGES: &[&str] = &["typescript", "javascript", "python", "java", "kotlin"];

/// Canonical registry entry for a rule ID the engine can emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct KnownRule {
    pub id: &'static str,
    /// The tier the rule is built for. Configuration may lower it, never raise it.
    pub tier: Tier,
    pub default_severity: Severity,
    pub languages: &'static [&'static str],
    pub summary: &'static str,
    pub help: &'static str,
    pub why: &'static str,
    pub safety_guards: &'static str,
    pub example_before: &'static str,
    pub example_after: &'static str,
}

pub const KNOWN_RULES: &[KnownRule] = &[
    KnownRule {
        id: "abstraction/single-use-wrapper",
        tier: Tier::Diagnostic,
        default_severity: Severity::Low,
        languages: WRAPPER_LANGUAGES,
        summary: "Private helper only forwards to a single call and is called once.",
        help: "Inline the wrapper at its only call site unless the name documents a domain concept.",
        why: "AI agents frequently introduce thin one-line pass-through helpers that add indirection without encapsulating logic, state, or reuse.",
        safety_guards: "Tier 2 diagnostic only (never auto-rewritten). Skips exported/public functions (TS/JS `export function`, capitalized Go names, any Rust visibility, Python names without a leading `_`), Go `main`/`init`, Rust `main` and `#[...]` attributed functions, Python `@decorator` functions, class and receiver methods, closure-returning helpers, bodies that return an `await` or `?` expression, forwards that pass closures, and multi-call chains.",
        example_before: "function normalizeCode(code: string) {\n  return code.trim();\n}\nexport const clean = normalizeCode(raw);",
        example_after: "export const clean = raw.trim();",
    },
    KnownRule {
        id: "comment/divider-banner",
        tier: Tier::Safe,
        default_severity: Severity::Low,
        languages: ALL_LANGUAGES,
        summary: "Decorative divider banner comment.",
        help: "Safe auto-fix: `codechisel clean --apply` deletes the banner line.",
        why: "Repeated ASCII divider lines (`// ======`, `# ------`) add visual noise without conveying domain information or structure.",
        safety_guards: "Preserves license-header boxes of any height, RST/Markdown heading underlines, ASCII tables with internal spaces, Sphinx-Gallery `####` cells, doc comments, and Go example `// Output:` verbatim blocks.",
        example_before: "// ==========================================\n// Helpers\n// ==========================================",
        example_after: "// Helpers",
    },
    KnownRule {
        id: "comment/emoji-noise",
        tier: Tier::Safe,
        default_severity: Severity::Low,
        languages: ALL_LANGUAGES,
        summary: "Decorative emoji prefix in a comment.",
        help: "Safe auto-fix: `codechisel clean --apply` strips the emoji and keeps the comment text.",
        why: "Leading decorative emojis in comments are common AI formatting noise that hurt grepability and diverge from human repository style.",
        safety_guards: "Never edits doc comments (`///`, `/**`, GoDoc on exported APIs), block comments, shebangs, paired `✅`/`❌` comparisons, or any comment where stripping the emoji would uncover a tool directive, suppression comment, shebang, or doc prefix.",
        example_before: "// 🚀 Fetch user profile from cache",
        example_after: "// Fetch user profile from cache",
    },
    KnownRule {
        id: "comment/narration",
        tier: Tier::Safe,
        default_severity: Severity::Low,
        languages: ALL_LANGUAGES,
        summary: "Comment narrates what the next line does.",
        help: "Safe auto-fix: `codechisel clean --apply` deletes the comment. Keep comments that explain why.",
        why: "Standalone single-line comments that mechanically restate the immediately following statement add clutter and go stale without explaining intent.",
        safety_guards: "Requires strict corroboration with the next code line. Preserves multi-line comment paragraphs, rationale/domain words (`because`, `workaround`, `invariant`, etc.), punctuation or code syntax, `TODO`/`FIXME`/license tags, URLs, doc comments, and tool directives.",
        example_before: "// Check if age is at least 18\nif (age >= 18) {\n  allow();\n}",
        example_after: "if (age >= 18) {\n  allow();\n}",
    },
    KnownRule {
        id: "complexity/deep-nesting",
        tier: Tier::Diagnostic,
        default_severity: Severity::Medium,
        languages: ALL_LANGUAGES,
        summary: "Function exceeds the control-flow nesting threshold.",
        help: "Flatten nested branches with guard clauses or early returns.",
        why: "Deeply nested conditionals and loops increase cognitive load and often result from AI code layering checks instead of using early returns.",
        safety_guards: "Tier 2 diagnostic only (never auto-rewritten). Treats `else if` / `elif` chains as flat rather than increasing depth, and measures nested functions independently. Threshold is configurable via `[thresholds] deep_nesting` (default: 4, range: 2..=12).",
        example_before: "export function renderVisible(user: User | null) {\n  if (user) {\n    if (user.active) {\n      if (hasAccess(user)) {\n        if (isVisible(user)) {\n          return render(user);\n        }\n      }\n    }\n  }\n}",
        example_after: "export function renderVisible(user: User | null) {\n  if (!user || !user.active || !hasAccess(user) || !isVisible(user)) return;\n  return render(user);\n}",
    },
    KnownRule {
        id: "control/empty-catch",
        tier: Tier::Diagnostic,
        default_severity: Severity::Medium,
        languages: TRY_CATCH_LANGUAGES,
        summary: "catch/except block silently swallows errors with no body or comment.",
        help: "Handle, log, or rethrow the error, or add a comment explaining why ignoring it is intentional.",
        why: "AI-generated error handling often wraps calls in empty `catch (e) {}` or `except Exception: pass` blocks that silently hide real failures.",
        safety_guards: "Tier 2 diagnostic only (never auto-rewritten). Skips any handler containing a comment (including trailing same-line comments and indented comments after Python `except:`), skips `try { ... fail(...) }` expected-exception test blocks, skips `finally` blocks, and never flags handlers with statements other than Python `pass`/`...`.",
        example_before: "export function parseSafe(raw: string) {\n  try {\n    return JSON.parse(raw);\n  } catch (err) {\n  }\n  return null;\n}",
        example_after: "export function parseSafe(raw: string) {\n  try {\n    return JSON.parse(raw);\n  } catch {\n    // Malformed user input falls back to null.\n  }\n  return null;\n}",
    },
    KnownRule {
        id: "control/noop-try-catch",
        tier: Tier::Diagnostic,
        default_severity: Severity::Medium,
        languages: TRY_CATCH_LANGUAGES,
        summary: "try/catch only rethrows the caught error unchanged.",
        help: "Remove the try/catch by hand after checking scoping and surrounding control flow.",
        why: "A `try/catch` or `try/except` whose sole handler rethrows the exact caught exception adds indentation without handling or enriching errors.",
        safety_guards: "Tier 2 diagnostic only (never auto-rewritten) because unwrapping can affect JS block scoping/ASI, Python multiline string indentation or tracebacks, Java checked-exception signatures, or Kotlin expression values. Skips blocks with `finally`, Python `else`/`except*`, multiple catches, or comments inside the handler.",
        example_before: "export function readConfig(raw: string) {\n  try {\n    return parse(raw);\n  } catch (err) {\n    throw err;\n  }\n}",
        example_after: "export function readConfig(raw: string) {\n  return parse(raw);\n}",
    },
    KnownRule {
        id: "control/redundant-else",
        tier: Tier::Diagnostic,
        default_severity: Severity::Low,
        languages: ALL_LANGUAGES,
        summary: "Unnecessary else block after an if branch that unconditionally exits.",
        help: "Drop the else wrapper and unindent its body to keep control flow flat.",
        why: "Wrapping multi-statement or nested logic inside an `else` after an early `return`, `throw`, `break`, or `continue` increases indentation without changing execution.",
        safety_guards: "Tier 2 diagnostic only (never auto-rewritten). Requires a braced `else` block (or Python `else:` suite) containing 2+ statements or a single nested control-flow statement (except Python's lone nested `if` inside `else:`, treated as a longhand `elif` chain). Skips `else if` / `elif` chains, braceless outer statements in TS/JS and Java, value-producing or unterminated `if/else` in Rust and Kotlin, Go `if` initializers (whose bindings stay in scope across `else`), empty `else` blocks (`syntax/empty-block`), and simple single-statement `else` branches (such as symmetric `if (c) return a; else return b;`).",
        example_before: "export function loadUser(id: string | null) {\n  if (!id) {\n    return null;\n  } else {\n    const record = db.find(id);\n    return normalize(record);\n  }\n}",
        example_after: "export function loadUser(id: string | null) {\n  if (!id) {\n    return null;\n  }\n  const record = db.find(id);\n  return normalize(record);\n}",
    },
    KnownRule {
        id: "docs/parroting-docstring",
        tier: Tier::Diagnostic,
        default_severity: Severity::Low,
        languages: ALL_LANGUAGES,
        summary: "Doc comment only restates the signature.",
        help: "Delete the doc comment or replace it with behavior, constraints, or examples.",
        why: "Boilerplate doc comments that merely echo the function and parameter names clutter APIs and create maintenance drag without documenting contracts.",
        safety_guards: "Tier 2 diagnostic only (never auto-rewritten). Preserves non-ASCII prose, longer docblocks (>8 lines), and any doc containing links, code spans, exceptions (`@throws`/`raises`), examples, warnings, deprecations, invariants, or domain words beyond the signature.",
        example_before: "/**\n * Gets the user.\n * @param userId The user id\n */\nexport function getUser(userId: string) { return db.find(userId); }",
        example_after: "export function getUser(userId: string) { return db.find(userId); }",
    },
    KnownRule {
        id: "duplication/reinvented-util",
        tier: Tier::Diagnostic,
        default_severity: Severity::Medium,
        languages: ALL_LANGUAGES,
        summary: "Function duplicates an existing shared utility.",
        help: "Call the existing utility instead of maintaining a second copy.",
        why: "AI coding agents often rewrite common helpers locally instead of importing an existing utility already maintained in the repository.",
        safety_guards: "Tier 2 diagnostic only (never auto-rewritten). Matches only within the same language family (Java and Kotlin share one). Test files and test source sets (`src/*Test/`, `src/testFixtures/`) are left out of the utility index, and Rust also skips `#[cfg(test)]` code. Instance methods, `@Override`/`override`/`expect`/`actual` declarations, and generic entrypoint/CRUD verbs are skipped. Under the default `utility_dirs`, JVM module roots (`shared/` or `common/` before `src/`) and Gradle source sets (`commonMain/`, `jvmSharedMain/`) do not mark a file as a utility unless an inner path matches `utility_dirs`, while explicit `utils` packages such as `packages/utils/src/` are still indexed.",
        example_before: "// src/features/report.ts (while src/utils/dates.ts exports formatDate)\nfunction formatDate(d: Date) { return d.toISOString(); }",
        example_after: "import { formatDate } from '../utils/dates';",
    },
    KnownRule {
        id: "expr/redundant-bool",
        tier: Tier::Safe,
        default_severity: Severity::Low,
        languages: ALL_LANGUAGES,
        summary: "Branches only to return true or false.",
        help: "Safe auto-fix when the condition is provably boolean: `codechisel clean --apply` returns the condition directly.",
        why: "Writing `if (cond) return true; else return false;` when `cond` is already a strict boolean adds noise without changing runtime behavior.",
        safety_guards: "Auto-rewrites only single-line, comment-free, provably boolean conditions (never JS truthy values, Python rich comparisons like `>`/`==` that may return NumPy/ORM objects, Go named bool types or rebound `true`/`false`, Rust `if let` or temporary-extending tails, Java boxed `Boolean`, Kotlin platform `Boolean!`/labeled returns, `else if` chains, or multi-guard ladders such as `equals()`). Python rich-comparison cases are reported as Tier 2 diagnostics instead.",
        example_before: "export function isAdult(age: number) {\n  if (age >= 18) {\n    return true;\n  } else {\n    return false;\n  }\n}",
        example_after: "export function isAdult(age: number) {\n  return age >= 18;\n}",
    },
    KnownRule {
        id: "expr/single-use-return-temp",
        tier: Tier::Diagnostic,
        default_severity: Severity::Low,
        languages: ALL_LANGUAGES,
        summary: "Variable is assigned and immediately returned.",
        help: "Return the expression directly unless the variable name adds domain meaning.",
        why: "Assigning an expression to a generic temporary variable and returning it on the very next line adds boilerplate without improving clarity.",
        safety_guards: "Tier 2 diagnostic only (never auto-rewritten). Skips explicitly type-annotated variables in TS/JS, Python, and Rust, Rust tail expressions (pre-2024 temporary drop order), Rust `let mut` bindings, Go named result shadowing, and Kotlin delegated properties.",
        example_before: "export function build(id: string) {\n  const result = buildQuery(id);\n  return result;\n}",
        example_after: "export function build(id: string) {\n  return buildQuery(id);\n}",
    },
    KnownRule {
        id: "syntax/empty-block",
        tier: Tier::Safe,
        default_severity: Severity::Low,
        languages: ALL_LANGUAGES,
        summary: "Empty else block.",
        help: "Safe auto-fix: `codechisel clean --apply` deletes the empty branch.",
        why: "Empty `else {}` or `else: pass` branches have zero runtime effect and are leftover scaffolding.",
        safety_guards: "Only removes comment-free empty `else` branches in statement position where removal can never re-attach a dangling `else`, alter JS ASI after braceless statements, or change the value type of expression-oriented `if` in Rust or Kotlin.",
        example_before: "if (isInvalid(x)) {\n  throw new Error('invalid');\n} else {\n}",
        example_after: "if (isInvalid(x)) {\n  throw new Error('invalid');\n}",
    },
];

pub fn known_rule(id: &str) -> Option<&'static KnownRule> {
    KNOWN_RULES.iter().find(|rule| rule.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::parse_source;
    use crate::model::{Language, UtilitySymbol};
    use crate::rules::analyze_tree;

    #[test]
    fn catalog_is_sorted_unique_and_complete() {
        assert!(
            KNOWN_RULES.windows(2).all(|w| w[0].id < w[1].id),
            "KNOWN_RULES must stay sorted alphabetically by id"
        );
        for rule in KNOWN_RULES {
            assert!(!rule.id.is_empty());
            assert!(!rule.languages.is_empty(), "{}", rule.id);
            assert!(!rule.summary.is_empty(), "{}", rule.id);
            assert!(!rule.help.is_empty(), "{}", rule.id);
            assert!(!rule.why.is_empty(), "{}", rule.id);
            assert!(!rule.safety_guards.is_empty(), "{}", rule.id);
            assert!(!rule.example_before.is_empty(), "{}", rule.id);
            assert!(!rule.example_after.is_empty(), "{}", rule.id);
            assert_eq!(known_rule(rule.id), Some(rule));
        }
    }

    #[test]
    fn catalog_examples_parse_and_reproduce_their_rule() {
        let language = Language::TypeScript;
        let utils = [UtilitySymbol {
            name: "formatDate".to_string(),
            normalized_name: "format_date".to_string(),
            file: "src/utils/dates.ts".to_string(),
            line: 1,
            language,
        }];
        for rule in KNOWN_RULES {
            for (source, should_fire) in [(rule.example_before, true), (rule.example_after, false)]
            {
                let parsed = parse_source(source, language).unwrap();
                assert_eq!(parsed.parse_errors, 0, "{}:\n{source}", rule.id);
                let findings = analyze_tree(
                    "src/features/report.ts",
                    source,
                    &parsed.tree,
                    language,
                    &utils,
                );
                assert_eq!(
                    findings.iter().any(|f| f.rule_id == rule.id),
                    should_fire,
                    "{}:\n{source}\n{findings:?}",
                    rule.id
                );
            }
        }
    }
}

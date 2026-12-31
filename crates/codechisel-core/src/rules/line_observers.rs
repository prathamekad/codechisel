//! Files whose behavior depends on their own line numbers. In such a file, an edit that adds
//! or removes a line changes what `__LINE__`, `[CallerLineNumber]`, or `line!()` evaluate to
//! below it, so Tier 1 edits that change the line count become diagnostics.

use super::HeaderMacros;
use crate::lang::node_text;
use crate::model::{Finding, Language, Tier};
use tree_sitter::Node;

/// GCC and Clang accept `__builtin_LINE()` in C too.
const C_NAMES: &[&str] = &["__LINE__", "__builtin_LINE"];
/// C++ adds the builtin behind `std::source_location::current()` and the type itself.
const CPP_NAMES: &[&str] = &["__LINE__", "__builtin_LINE", "source_location"];
const CSHARP_NAMES: &[&str] = &["CallerLineNumber", "CallerLineNumberAttribute"];

const C_IDENTIFIER_KINDS: &[&str] = &[
    "identifier",
    "type_identifier",
    "namespace_identifier",
    "field_identifier",
];

/// The first line-number source the file uses, outside comments and string literals, or
/// `None` when it uses none. In C and C++ a use of a repository header macro whose body
/// reads `__LINE__` counts too.
pub(crate) fn line_number_observer(
    source: &str,
    root: Node<'_>,
    language: Language,
    header_macros: &HeaderMacros,
    masked_ranges: &[(usize, usize)],
) -> Option<String> {
    match language {
        Language::C => find_c_observer(source, root, C_NAMES, header_macros, masked_ranges),
        Language::Cpp => find_c_observer(source, root, CPP_NAMES, header_macros, masked_ranges),
        Language::CSharp => {
            if !CSHARP_NAMES.iter().any(|n| source.contains(n)) {
                return None;
            }
            find_node(root, |n| {
                // `@CallerLineNumber` is the verbatim spelling of the same identifier.
                let name = node_text(n, source);
                let name = name.strip_prefix('@').unwrap_or(name);
                (n.kind() == "identifier" && CSHARP_NAMES.contains(&name)).then(|| name.to_string())
            })
        }
        Language::Rust => {
            if !source.contains("line") && !source.contains("Location") {
                return None;
            }
            find_node(root, |n| {
                if is_rust_line_macro(n, source) {
                    Some("line!".to_string())
                } else {
                    is_rust_location(n, source).then(|| "Location::caller".to_string())
                }
            })
        }
        _ => None,
    }
}

/// Turns every Tier 1 edit that adds or removes a line into a diagnostic. Edits that keep
/// the line count, such as `(a > 0) == true` -> `a > 0`, cannot move any line and stay.
pub(crate) fn downgrade_line_shifting_edits(
    source: &str,
    observer: &str,
    findings: &mut [Finding],
) {
    for finding in findings.iter_mut().filter(|f| f.tier == Tier::Safe) {
        let Some(edit) = &finding.edit else {
            continue;
        };
        let old = source
            .get(edit.start_byte..edit.end_byte)
            .unwrap_or_default();
        if old.matches('\n').count() == edit.replacement.matches('\n').count() {
            continue;
        }
        finding.tier = Tier::Diagnostic;
        finding.edit = None;
        finding.message.push_str(&format!(
            " Not auto-fixed: this file reads its own line numbers (`{observer}`), and the edit would shift them."
        ));
    }
}

fn find_c_observer(
    source: &str,
    root: Node<'_>,
    names: &[&str],
    header_macros: &HeaderMacros,
    masked_ranges: &[(usize, usize)],
) -> Option<String> {
    if !header_macros.has_line_observing() && !names.iter().any(|n| source.contains(n)) {
        return None;
    }
    let observes = |id: &str| names.contains(&id) || header_macros.observes_line(id);
    // Annotation macros masked for parsing (`REGISTER_AT(__LINE__)`, a lone `REG_HERE` line)
    // are whitespace in the tree, so their original text is read separately.
    if let Some(found) = masked_ranges.iter().find_map(|&(start, end)| {
        c_text_identifiers(source.get(start..end)?)
            .find(|id| observes(id))
            .map(str::to_string)
    }) {
        return Some(found);
    }
    find_node(root, |n| {
        if n.kind() == "preproc_arg" {
            // Directive bodies are raw text in the grammar, and a macro such as
            // `#define LOG(m) log(__LINE__, m)` reads the line of every call site.
            return c_text_identifiers(node_text(n, source))
                .find(|id| observes(id))
                .map(str::to_string);
        }
        let text = node_text(n, source);
        // A header may redefine a keyword (`#define new new(__FILE__, __LINE__)`), which the
        // tree holds as an anonymous leaf rather than an identifier.
        let is_leaf = n.child_count() == 0 && header_macros.has_line_observing();
        if !(is_leaf || C_IDENTIFIER_KINDS.contains(&n.kind())) {
            return None;
        }
        observes(text).then(|| text.to_string())
    })
}

/// Any `Location` name in code, which may be `std::panic::Location`: `caller()` reports the
/// line of a `#[track_caller]` function's call site. Macro arguments are untyped tokens
/// (`println!("{}", Location::caller().line())`), and the type can be reached through
/// generics (`<Location<'static>>::caller()`) or a renaming import
/// (`use std::panic::Location as Loc;`), so every spelling of the name counts.
fn is_rust_location(node: Node<'_>, source: &str) -> bool {
    matches!(node.kind(), "identifier" | "type_identifier") && node_text(node, source) == "Location"
}

/// `line!` in a macro invocation, or `line` followed by `!` inside another macro's tokens
/// (`println!("{}", line!())`). Any path counts, so `std::line!` and `core::line!` do too.
fn is_rust_line_macro(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "identifier" || node_text(node, source) != "line" {
        return false;
    }
    let target = match node.parent() {
        Some(p)
            if p.kind() == "scoped_identifier"
                && p.child_by_field_name("name")
                    .is_some_and(|n| n.id() == node.id()) =>
        {
            p
        }
        _ => node,
    };
    target.next_sibling().is_some_and(|s| s.kind() == "!")
        || target
            .parent()
            .is_some_and(|p| p.kind() == "macro_invocation")
}

/// Depth-first search that skips comments and string literals, whose text never runs.
fn find_node(root: Node<'_>, mut visit: impl FnMut(Node<'_>) -> Option<String>) -> Option<String> {
    let mut stack = vec![root];
    let mut cursor = root.walk();
    while let Some(node) = stack.pop() {
        if is_inert(node.kind()) {
            continue;
        }
        if let Some(found) = visit(node) {
            return Some(found);
        }
        stack.extend(node.children(&mut cursor));
    }
    None
}

fn is_inert(kind: &str) -> bool {
    kind.contains("comment")
        || matches!(
            kind,
            "string_literal"
                | "raw_string_literal"
                | "char_literal"
                | "character_literal"
                | "system_lib_string"
                | "verbatim_string_literal"
                | "string_content"
                | "string_literal_content"
        )
}

/// Identifiers in C preprocessor text, skipping comments and string and character literals.
pub(crate) fn c_text_identifiers(text: &str) -> impl Iterator<Item = &str> {
    let b = text.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < b.len() {
            if b[i].is_ascii_alphabetic() || b[i] == b'_' {
                let start = i;
                i = scan_while(b, i, |c| c.is_ascii_alphanumeric() || c == b'_');
                let word = &text[start..i];
                match (word, b.get(i)) {
                    // `R"x(...)x"`, `u8R"(...)"`: raw strings may hold any quote or newline.
                    ("R" | "LR" | "uR" | "UR" | "u8R", Some(b'"')) => i = skip_raw_string(b, i),
                    // `L'x'`, `u8"..."`: an encoding prefix belongs to the literal.
                    ("L" | "u" | "U" | "u8", Some(b'"' | b'\'')) => i = skip_quoted(b, i),
                    _ => return Some(word),
                }
                continue;
            }
            i = skip_non_identifier(b, i);
        }
        None
    })
}

pub(super) fn scan_while(b: &[u8], mut i: usize, keep: impl Fn(u8) -> bool) -> usize {
    while i < b.len() && keep(b[i]) {
        i += 1;
    }
    i
}

/// End of the comment, literal, number, or single byte starting at `i`.
fn skip_non_identifier(b: &[u8], i: usize) -> usize {
    let c = b[i];
    let next = b.get(i + 1).copied();
    if c == b'/' && next == Some(b'/') {
        return scan_while(b, i, |c| c != b'\n');
    }
    if c == b'/' && next == Some(b'*') {
        let mut j = i + 2;
        while j < b.len() && !(b[j] == b'*' && b.get(j + 1) == Some(&b'/')) {
            j += 1;
        }
        return (j + 2).min(b.len());
    }
    if c == b'"' || (c == b'\'' && !i.checked_sub(1).is_some_and(|p| is_ident_byte(b[p]))) {
        return skip_quoted(b, i);
    }
    if c.is_ascii_digit() {
        return number_end(b, i);
    }
    i + 1
}

/// End of the number starting at `i`. `1e__LINE__` is never an identifier, so the whole
/// number token is skipped, including C++14 digit separators (`1'000`), which would
/// otherwise open a character literal.
pub(super) fn number_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len()
        && (is_ident_byte(b[i])
            || b[i] == b'.'
            || (b[i] == b'\'' && b.get(i + 1).copied().is_some_and(is_ident_byte)))
    {
        i += 1;
    }
    i
}

pub(super) fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// End of the quoted literal opening at `i`: after its closing quote, or before an
/// unspliced line break. A backslash before `\n` or `\r\n` continues the literal on the
/// next line.
pub(super) fn skip_quoted(b: &[u8], i: usize) -> usize {
    let quote = b[i];
    let mut j = i + 1;
    while j < b.len() && b[j] != quote && b[j] != b'\n' {
        if b[j] == b'\\' {
            j += if b[j + 1..].starts_with(b"\r\n") {
                3
            } else {
                2
            };
        } else {
            j += 1;
        }
    }
    if b.get(j) == Some(&quote) {
        j + 1
    } else {
        j.min(b.len())
    }
}

/// End of the raw string whose opening quote is at `i`: `"delim( ... )delim"`. A delimiter
/// is at most 16 characters, so a longer one is read as an ordinary string.
pub(super) fn skip_raw_string(b: &[u8], i: usize) -> usize {
    let open = i + 1;
    let Some(paren) = b[open..]
        .iter()
        .take(17)
        .position(|&c| c == b'(')
        .map(|p| open + p)
    else {
        return skip_quoted(b, i);
    };
    let mut close = Vec::with_capacity(paren - open + 2);
    close.push(b')');
    close.extend_from_slice(&b[open..paren]);
    close.push(b'"');
    b[paren..]
        .windows(close.len())
        .position(|w| w == close.as_slice())
        .map_or(b.len(), |p| paren + p + close.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::parse_source;

    fn observer(src: &str, language: Language) -> Option<String> {
        observer_with(src, language, &HeaderMacros::default())
    }

    fn observer_with(src: &str, language: Language, macros: &HeaderMacros) -> Option<String> {
        let parsed = parse_source(src, language).unwrap();
        assert_eq!(parsed.parse_errors, 0, "{src}");
        line_number_observer(
            src,
            parsed.tree.root_node(),
            language,
            macros,
            &parsed.masked_ranges,
        )
    }

    #[test]
    fn c_line_macro_in_code_and_in_directives() {
        assert_eq!(
            observer("int f(void) { return __LINE__; }\n", Language::C).as_deref(),
            Some("__LINE__")
        );
        assert!(observer("#define LOG(m) log(__LINE__, m)\n", Language::C).is_some());
        assert!(observer("#define HERE __LINE__\n", Language::Cpp).is_some());
        assert!(observer("#if __LINE__ > 2\n#endif\n", Language::C).is_some());
    }

    #[test]
    fn cpp_source_location_and_builtin() {
        let src = "#include <source_location>\nvoid f(std::source_location l = std::source_location::current());\n";
        assert_eq!(
            observer(src, Language::Cpp).as_deref(),
            Some("source_location")
        );
        assert!(observer("int f() { return __builtin_LINE(); }\n", Language::Cpp).is_some());
        assert!(observer("#include <source_location>\nint x;\n", Language::Cpp).is_none());
    }

    #[test]
    fn c_comments_and_strings_do_not_count() {
        for src in [
            "// __LINE__\nint x;\n",
            "/* __LINE__ */ int x;\n",
            "const char *s = \"__LINE__\";\n",
            "#define S \"__LINE__\" // __LINE__\n",
            "#define C '_' /* __LINE__ */\n",
            "int __LINE__x;\n",
        ] {
            assert!(observer(src, Language::C).is_none(), "{src}");
        }
    }

    #[test]
    fn header_macros_that_read_line_count_at_use_sites() {
        let mut macros = HeaderMacros::default();
        macros.add_header("#define LOG(m) log_at(__LINE__, (m))\n#define NAME \"__LINE__\"\n");
        let src = "void f(void) { LOG(\"x\"); }\n";
        assert_eq!(
            observer_with(src, Language::C, &macros).as_deref(),
            Some("LOG")
        );
        let src = "void f(void) { puts(NAME); }\n";
        assert!(observer_with(src, Language::C, &macros).is_none());
        assert!(observer("void f(void) { LOG(\"x\"); }\n", Language::C).is_none());
    }

    #[test]
    fn header_macro_that_redefines_a_keyword_counts() {
        let mut macros = HeaderMacros::default();
        macros.add_header("#define new new(__FILE__, __LINE__)\n");
        let src = "int *f() { return new int(1); }\n";
        assert_eq!(
            observer_with(src, Language::Cpp, &macros).as_deref(),
            Some("new")
        );
        assert!(observer(src, Language::Cpp).is_none());
    }

    #[test]
    fn identifier_lexer_skips_separators_splices_and_raw_strings() {
        fn ids(text: &str) -> Vec<&str> {
            c_text_identifiers(text).collect()
        }
        assert_eq!(ids("1'000 + __LINE__"), ["__LINE__"]);
        assert_eq!(ids("\"a\\\r\nb\" __LINE__"), ["__LINE__"]);
        assert_eq!(ids("\"a\\\nb\" __LINE__"), ["__LINE__"]);
        assert_eq!(ids("R\"x(\"__LINE__)\")x\" HERE"), ["HERE"]);
        assert_eq!(ids("u8R\"(a\nb)\" X"), ["X"]);
        assert_eq!(ids("L'\"' __LINE__"), ["__LINE__"]);
        assert_eq!(ids("u8\"__LINE__\" Y"), ["Y"]);
        assert_eq!(ids("Rx \"s\" R"), ["Rx", "R"]);
    }

    #[test]
    fn builtin_line_counts_in_c_too() {
        assert_eq!(
            observer("int f(void) { return __builtin_LINE(); }\n", Language::C).as_deref(),
            Some("__builtin_LINE")
        );
    }

    fn masked_observer(src: &str, macros: &HeaderMacros) -> Option<String> {
        let parsed = parse_source(src, Language::Cpp).unwrap();
        assert_eq!(parsed.parse_errors, 0, "{src}");
        assert!(!parsed.masked_ranges.is_empty(), "{src} is not masked");
        line_number_observer(
            src,
            parsed.tree.root_node(),
            Language::Cpp,
            macros,
            &parsed.masked_ranges,
        )
    }

    #[test]
    fn masked_macro_text_still_observes_lines() {
        let none = HeaderMacros::default();
        let src = "class REGISTER_AT(__LINE__) Widget {};\n";
        assert_eq!(masked_observer(src, &none).as_deref(), Some("__LINE__"));
        let src = "void f() LOCKS_EXCLUDED(mu_) {}\n";
        assert!(masked_observer(src, &none).is_none());
        let mut macros = HeaderMacros::default();
        macros.add_header("#define REG_HERE static int reg_ = register_at(__LINE__);\n");
        let src = "REG_HERE\nnamespace a {}\n";
        assert_eq!(masked_observer(src, &macros).as_deref(), Some("REG_HERE"));
    }

    #[test]
    fn rust_location_caller() {
        for src in [
            "use std::panic::Location;\n#[track_caller]\nfn f() -> u32 { Location::caller().line() }\n",
            "#[track_caller]\nfn f() -> u32 { std::panic::Location::caller().line() }\n",
            "#[track_caller]\nfn f() { println!(\"{}\", Location::caller().line()); }\n",
            "#[track_caller]\nfn f() -> u32 { Location::<'static>::caller().line() }\n",
            "#[track_caller]\nfn f() -> u32 { <Location<'static>>::caller().line() }\n",
            "use std::panic::Location as Loc;\n#[track_caller]\nfn f() -> u32 { Loc::caller().line() }\n",
        ] {
            assert_eq!(
                observer(src, Language::Rust).as_deref(),
                Some("Location::caller"),
                "{src}"
            );
        }
        for src in [
            "fn f() { let caller = 1; }\n",
            "fn f() { other::caller(); }\n",
            "// Location::caller()\nfn f() {}\n",
            "fn f() { println!(\"Location::caller()\"); }\n",
        ] {
            assert!(observer(src, Language::Rust).is_none(), "{src}");
        }
    }

    #[test]
    fn csharp_caller_line_number() {
        let src = "using System.Runtime.CompilerServices;\nclass A { void Log([CallerLineNumber] int line = 0) {} }\n";
        assert_eq!(
            observer(src, Language::CSharp).as_deref(),
            Some("CallerLineNumber")
        );
        let src = "class A { void Log([System.Runtime.CompilerServices.CallerLineNumberAttribute] int line = 0) {} }\n";
        assert!(observer(src, Language::CSharp).is_some());
        let src = "class A { void Log([@CallerLineNumber] int line = 0) {} }\n";
        assert_eq!(
            observer(src, Language::CSharp).as_deref(),
            Some("CallerLineNumber")
        );
        for src in [
            "class A { string s = \"CallerLineNumber\"; }\n",
            "class A { string s = @\"CallerLineNumber\"; }\n",
            "// CallerLineNumber\nclass A { /* CallerLineNumberAttribute */ }\n",
            "/// <see cref=\"CallerLineNumber\"/>\nclass A {}\n",
        ] {
            assert!(observer(src, Language::CSharp).is_none(), "{src}");
        }
    }

    #[test]
    fn rust_line_macro() {
        for src in [
            "fn f() -> u32 { line!() }\n",
            "fn f() -> u32 { std::line!() }\n",
            "fn f() -> u32 { core::line!() }\n",
            "fn f() { println!(\"{}\", line!()); }\n",
        ] {
            assert!(observer(src, Language::Rust).is_some(), "{src}");
        }
        for src in [
            "fn f() { let line = 1; }\n",
            "// line!()\nfn f() { let s = \"line!()\"; }\n",
            "fn f(line: u32) -> u32 { line }\n",
        ] {
            assert!(observer(src, Language::Rust).is_none(), "{src}");
        }
    }

    #[test]
    fn other_languages_never_observe() {
        assert!(observer("const __LINE__ = 1;\n", Language::JavaScript).is_none());
    }
}

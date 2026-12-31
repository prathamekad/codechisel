//! Byte-preserving masking of annotation macros that Tree-sitter cannot parse without the
//! preprocessor, such as `LEVELDB_EXPORT`, `FMT_CONSTEXPR`, `GUARDED_BY(mu)`, or a lone
//! `FMT_BEGIN_NAMESPACE` line.
//!
//! The masked text is only ever handed to the parser. Rules, rewrites, and export checks keep
//! reading the original source through the same byte offsets, and newlines are kept so line
//! and column positions match too. A masked parse is accepted only when it has no parse errors
//! and every masked range sits in declaration scope (never inside a function body, an
//! expression, a parameter list, or a preprocessor directive); otherwise the caller keeps the
//! original parse and its errors.

use std::collections::HashSet;
use tree_sitter::{Node, Parser, Tree};

/// Re-parses after this many rounds of dropping masks at most.
const MAX_ROUNDS: usize = 6;

/// Masked parse of `text`, or `None` when masking cannot remove every parse error safely.
/// Returns the tree and the byte ranges of the masked macro uses.
pub(super) fn reparse(parser: &mut Parser, text: &str) -> Option<(Tree, Vec<(usize, usize)>)> {
    let mut masks = candidates(text);
    for _ in 0..MAX_ROUNDS {
        if masks.is_empty() {
            return None;
        }
        let masked = apply(text, &masks);
        let tree = parser.parse(&masked, None)?;
        let root = tree.root_node();
        let before = masks.len();
        if root.has_error() {
            // Only errors starting or ending on a masked line implicate that mask; a large
            // error node around unrelated code says nothing about the masks inside it.
            let errors = error_lines(root);
            masks.retain(|m| {
                !errors.iter().any(|&(lo, hi)| {
                    (m.start_line..=m.end_line).contains(&lo)
                        || (m.start_line..=m.end_line).contains(&hi)
                })
            });
        } else {
            masks.retain(|m| is_declaration_scope(root, m, masked.as_bytes()));
            if masks.len() == before {
                return Some((tree, masks.iter().map(|m| (m.start, m.end)).collect()));
            }
        }
        if masks.len() == before {
            return None;
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Mask {
    start: usize,
    end: usize,
    start_line: usize,
    end_line: usize,
}

/// Blanks every mask to spaces, keeping line breaks so positions still match `text`.
/// Masks start and end on ASCII token boundaries, so the result stays valid UTF-8.
pub(super) fn apply(text: &str, masks: &[Mask]) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for mask in masks {
        for byte in &mut bytes[mask.start..mask.end] {
            if !matches!(*byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(bytes).expect("masks only replace whole characters with spaces")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ident,
    Punct,
    Literal,
}

#[derive(Debug, Clone, Copy)]
struct Token {
    kind: Kind,
    start: usize,
    end: usize,
    start_line: usize,
    end_line: usize,
    /// Preprocessor directives seen before this token, so a mask never spans one.
    directives: usize,
}

/// Tokens outside comments and preprocessor directives.
fn tokenize(text: &str) -> Vec<Token> {
    let b = text.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 0;
    let mut directives = 0;
    let mut line_has_code = false;
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line += 1;
            line_has_code = false;
            i += 1;
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i..].starts_with(b"//") {
            i = skip_line_comment(b, i, &mut line);
            continue;
        }
        if b[i..].starts_with(b"/*") {
            i = skip_block_comment(b, i, &mut line);
            continue;
        }
        if c == b'#' && !line_has_code {
            i = skip_directive(b, i, &mut line);
            directives += 1;
            continue;
        }
        line_has_code = true;
        let start = i;
        let start_line = line;
        let kind = if c.is_ascii_alphabetic() || c == b'_' {
            i = scan_ident(b, i);
            match (&text[start..i], b.get(i)) {
                ("R" | "LR" | "uR" | "UR" | "u8R", Some(b'"')) => {
                    i = skip_raw_string(b, i, &mut line);
                    Kind::Literal
                }
                ("L" | "u" | "U" | "u8", Some(b'"' | b'\'')) => {
                    i = skip_quoted(b, i, &mut line);
                    Kind::Literal
                }
                _ => Kind::Ident,
            }
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            i = scan_number(b, i);
            Kind::Literal
        } else if c == b'"' || c == b'\'' {
            i = skip_quoted(b, i, &mut line);
            Kind::Literal
        } else if b[i..].starts_with(b"::") || b[i..].starts_with(b"->") {
            i += 2;
            Kind::Punct
        } else {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
            Kind::Punct
        };
        tokens.push(Token {
            kind,
            start,
            end: i,
            start_line,
            end_line: line,
            directives,
        });
    }
    tokens
}

fn scan_ident(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
        i += 1;
    }
    i
}

/// A preprocessing number, including digit separators (`1'000`) and exponent signs.
fn scan_number(b: &[u8], mut i: usize) -> usize {
    while i < b.len() {
        let c = b[i];
        let sign = matches!(c, b'+' | b'-') && matches!(b[i - 1], b'e' | b'E' | b'p' | b'P');
        if !(sign || c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'\'')) {
            break;
        }
        i += 1;
    }
    i
}

fn skip_line_comment(b: &[u8], mut i: usize, line: &mut usize) -> usize {
    while i < b.len() && b[i] != b'\n' {
        if b[i] == b'\\' && is_line_splice(b, i) {
            i = skip_splice(b, i, line);
            continue;
        }
        i += 1;
    }
    i
}

fn skip_block_comment(b: &[u8], mut i: usize, line: &mut usize) -> usize {
    i += 2;
    while i < b.len() && !b[i..].starts_with(b"*/") {
        if b[i] == b'\n' {
            *line += 1;
        }
        i += 1;
    }
    (i + 2).min(b.len())
}

/// Skips a directive through its last spliced line, leaving the final newline unread.
fn skip_directive(b: &[u8], mut i: usize, line: &mut usize) -> usize {
    while i < b.len() && b[i] != b'\n' {
        if b[i] == b'\\' && is_line_splice(b, i) {
            i = skip_splice(b, i, line);
        } else if b[i..].starts_with(b"/*") {
            i = skip_block_comment(b, i, line);
        } else if b[i..].starts_with(b"//") {
            return skip_line_comment(b, i, line);
        } else if b[i] == b'"' || b[i] == b'\'' {
            i = skip_quoted(b, i, line);
        } else {
            i += 1;
        }
    }
    i
}

/// A backslash followed only by optional `\r` and a newline.
fn is_line_splice(b: &[u8], i: usize) -> bool {
    match b.get(i + 1) {
        Some(b'\n') => true,
        Some(b'\r') => b.get(i + 2) == Some(&b'\n'),
        _ => false,
    }
}

fn skip_splice(b: &[u8], i: usize, line: &mut usize) -> usize {
    *line += 1;
    if b[i + 1] == b'\r' { i + 3 } else { i + 2 }
}

/// Skips a quoted literal, stopping after an unescaped quote or before an unspliced line
/// break, so an unterminated quote such as the one in `#error don't` never swallows the
/// next line.
fn skip_quoted(b: &[u8], mut i: usize, line: &mut usize) -> usize {
    let quote = b[i];
    i += 1;
    while i < b.len() && !matches!(b[i], b'\n' | b'\r') {
        if b[i] == quote {
            return i + 1;
        }
        if b[i] == b'\\' {
            if is_line_splice(b, i) {
                i = skip_splice(b, i, line);
                continue;
            }
            if b.get(i + 1).is_some_and(|c| !matches!(c, b'\n' | b'\r')) {
                i += 1;
            }
        }
        i += 1;
    }
    i
}

/// Skips `"delim( ... )delim"` starting at the opening quote.
fn skip_raw_string(b: &[u8], i: usize, line: &mut usize) -> usize {
    let open = i + 1;
    let Some(paren) = b[open..].iter().position(|&c| c == b'(').map(|p| open + p) else {
        return b.len();
    };
    let mut close = Vec::with_capacity(paren - open + 2);
    close.push(b')');
    close.extend_from_slice(&b[open..paren]);
    close.push(b'"');
    let body = &b[paren..];
    let end = body
        .windows(close.len())
        .position(|w| w == close.as_slice())
        .map_or(b.len(), |p| paren + p + close.len());
    *line += b[i..end].iter().filter(|&&c| c == b'\n').count();
    end
}

/// Statement words a declaration-scope macro can never follow or precede.
const STATEMENT_WORDS: &[&str] = &[
    "return",
    "if",
    "else",
    "while",
    "for",
    "do",
    "switch",
    "case",
    "default",
    "goto",
    "break",
    "continue",
    "throw",
    "sizeof",
    "alignof",
    "new",
    "delete",
    "typeof",
    "decltype",
    "co_return",
    "co_yield",
    "co_await",
    "operator",
];

/// All-caps identifiers that name values, never annotations.
const VALUE_WORDS: &[&str] = &["TRUE", "FALSE", "NULL", "EOF"];

/// Compiler attribute keywords the grammars only accept in some declaration positions.
const ATTRIBUTE_WORDS: &[&str] = &["__attribute__", "__attribute", "__declspec"];

fn is_caps_macro(text: &str) -> bool {
    if ATTRIBUTE_WORDS.contains(&text) {
        return true;
    }
    let b = text.as_bytes();
    b.len() >= 2
        && (b[0].is_ascii_uppercase() || b[0] == b'_')
        && b.iter().any(u8::is_ascii_uppercase)
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
        && !VALUE_WORDS.contains(&text)
}

struct Cursor<'a> {
    text: &'a str,
    tokens: &'a [Token],
    /// For each `(` token, the index of its matching `)`; `None` for other tokens and for a
    /// `(` whose list holds a brace or semicolon, spans a directive, or never closes.
    closes: Vec<Option<usize>>,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str, tokens: &'a [Token]) -> Self {
        let mut closes = vec![None; tokens.len()];
        let mut open: Vec<usize> = Vec::new();
        for (idx, token) in tokens.iter().enumerate() {
            if idx > 0 && tokens[idx - 1].directives != token.directives {
                open.clear();
            }
            match &text[token.start..token.end] {
                "(" => open.push(idx),
                ")" => {
                    if let Some(at) = open.pop() {
                        closes[at] = Some(idx);
                    }
                }
                "{" | "}" | ";" => open.clear(),
                _ => {}
            }
        }
        Self {
            text,
            tokens,
            closes,
        }
    }

    fn text(&self, idx: usize) -> Option<&str> {
        self.tokens.get(idx).map(|t| &self.text[t.start..t.end])
    }

    fn is(&self, idx: usize, want: &[&str]) -> bool {
        self.text(idx).is_some_and(|t| want.contains(&t))
    }

    /// A plain identifier or a declaration keyword, but not a statement word.
    fn is_word(&self, idx: usize) -> bool {
        self.tokens.get(idx).is_some_and(|t| t.kind == Kind::Ident)
            && !self.is(idx, STATEMENT_WORDS)
    }

    fn is_caps(&self, idx: usize) -> bool {
        self.tokens.get(idx).is_some_and(|t| t.kind == Kind::Ident)
            && self.text(idx).is_some_and(is_caps_macro)
    }

    /// Index of the last token of the macro use starting at `idx`: the identifier itself,
    /// or the `)` closing its argument list. `None` for argument lists that hold braces or
    /// semicolons, span a directive, or never close.
    fn macro_end(&self, idx: usize) -> Option<usize> {
        if !self.is(idx + 1, &["("]) {
            return Some(idx);
        }
        if self.tokens[idx + 1].directives != self.tokens[idx].directives {
            return None;
        }
        self.closes[idx + 1]
    }
}

/// Names introduced by `class Name`, `struct Name`, or `class EXPORT_MACRO Name`.
fn class_names<'a>(cur: &Cursor<'a>) -> HashSet<&'a str> {
    let mut names = HashSet::new();
    for (idx, token) in cur.tokens.iter().enumerate() {
        if token.kind != Kind::Ident || is_caps_macro(&cur.text[token.start..token.end]) {
            continue;
        }
        let keyword =
            |at: Option<usize>| at.is_some_and(|p| cur.is(p, &["class", "struct", "union"]));
        let prev = idx.checked_sub(1);
        if keyword(prev) || (prev.is_some_and(|p| cur.is_caps(p)) && keyword(idx.checked_sub(2))) {
            names.insert(&cur.text[token.start..token.end]);
        }
    }
    names
}

/// Macro uses whose position only makes sense for an annotation the preprocessor removes or
/// expands outside any expression.
pub(super) fn candidates(text: &str) -> Vec<Mask> {
    let tokens = tokenize(text);
    let cur = Cursor::new(text, &tokens);
    let mut masks = Vec::new();
    let class_names = class_names(&cur);
    let mut last_line_macro_end: Option<usize> = None;
    let mut i = 0;
    while i < tokens.len() {
        if !cur.is_caps(i) {
            i += 1;
            continue;
        }
        let Some(j) = cur.macro_end(i) else {
            i += 1;
            continue;
        };
        let prev = i.checked_sub(1);
        let prev_is = |want: &[&str]| prev.is_some_and(|p| cur.is(p, want));
        let has_args = j > i;
        let next = j + 1;
        let after = j + 2;

        // `LEVELDB_EXPORT Env* NewMemEnv(...)`, `FMT_CONSTEXPR FMT_INLINE auto f()`.
        let qualifier = cur.is_word(next)
            && (cur.is_word(after) || cur.is(after, &["*", "&", "::", "<", "~"]))
            && !(cur.is_caps(next) && cur.is_word(after) && cur.is(after + 1, &["("]))
            && !prev_is(&["struct", "class", "union", "enum", ".", "->", "::"])
            && !prev.is_some_and(|p| cur.is(p, STATEMENT_WORDS));
        // `int FMT_CAPI fmt_vformat(...)`, `BOOL WINAPI DllMain(...)`.
        let calling_convention = !has_args
            && prev.is_some_and(|p| cur.is_word(p) || cur.is(p, &["*", "&"]))
            && !prev_is(&["struct", "class", "union", "enum"])
            && cur.is_word(next)
            && cur.is(after, &["("]);
        // `FMT_CONSTEXPR text_style(uint64_t style)`: a constructor of a class this file
        // declares, so the macro cannot be its return type.
        let constructor = cur.is(after, &["("])
            && tokens
                .get(next)
                .is_some_and(|t| class_names.contains(&text[t.start..t.end]))
            && prev.is_none_or(|p| cur.is(p, &[";", "{", "}", ":", ">", "explicit", "inline"]));
        // `class LEVELDB_EXPORT Cache {`, `struct FMT_API foo : base {`.
        let class_head = prev_is(&["class", "struct", "union"])
            && cur.is_word(next)
            && cur.is(after, &["{", ":", "final"]);
        // `void f() LOCKS_EXCLUDED(mu_) {`, `int refs_ GUARDED_BY(mu);`.
        let follows_declarator = prev_is(&[")", "]", "const", "override", "final", "noexcept"])
            || (has_args
                && prev.is_some_and(|p| {
                    cur.is_word(p)
                        && p.checked_sub(1)
                            .is_some_and(|pp| cur.is_word(pp) || cur.is(pp, &["*", "&", ">", "::"]))
                }));
        let trailing = follows_declarator
            && (cur.is(
                next,
                &[
                    ";", "{", ":", "=", ",", "const", "override", "final", "noexcept", "->", "try",
                ],
            ) || cur.is_caps(next));
        // `FMT_BEGIN_NAMESPACE` alone on its line.
        let starts_line = prev.is_none_or(|p| {
            tokens[p].end_line < tokens[i].start_line
                && (cur.is(p, &[";", "}", "{", ":"]) || last_line_macro_end == Some(p))
        });
        let ends_line = tokens
            .get(next)
            .is_none_or(|t| t.start_line > tokens[j].end_line);
        let line_macro = starts_line
            && ends_line
            && (tokens.get(next).is_none()
                || cur.is(next, &["}", "[", "~"])
                || (cur.is_word(next)
                    && (cur.is_word(after) || cur.is(after, &["{", "<", "::", "*", "&"]))));

        if qualifier || calling_convention || constructor || class_head || trailing || line_macro {
            if line_macro {
                last_line_macro_end = Some(j);
            }
            masks.push(Mask {
                start: tokens[i].start,
                end: tokens[j].end,
                start_line: tokens[i].start_line,
                end_line: tokens[j].end_line,
            });
        }
        i = j + 1;
    }
    masks
}

/// Inclusive 0-based line ranges of error and missing nodes.
fn error_lines(root: Node<'_>) -> Vec<(usize, usize)> {
    let mut lines = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            lines.push((node.start_position().row, node.end_position().row));
            continue;
        }
        if node.has_error() {
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
    }
    lines
}

/// Nodes a masked range may sit inside. Anything else, such as a function body, an
/// expression, or a parameter list, rejects the mask.
const SCOPES: &[&str] = &[
    "translation_unit",
    "preproc_if",
    "preproc_ifdef",
    "preproc_else",
    "preproc_elif",
    "preproc_elifdef",
    "linkage_specification",
    "declaration_list",
    "namespace_definition",
    "field_declaration_list",
    "class_specifier",
    "struct_specifier",
    "union_specifier",
    "template_declaration",
    "declaration",
    "field_declaration",
    "function_definition",
    "friend_declaration",
];

/// Scopes that hold a list of items, where the item after a mask must be a declaration.
const ITEM_LISTS: &[&str] = &[
    "translation_unit",
    "preproc_if",
    "preproc_ifdef",
    "preproc_else",
    "preproc_elif",
    "preproc_elifdef",
    "linkage_specification",
    "declaration_list",
    "field_declaration_list",
    "template_declaration",
];

/// Items that may follow a masked range in an item list.
const DECLARATION_ITEMS: &[&str] = &[
    "function_definition",
    "declaration",
    "field_declaration",
    "class_specifier",
    "struct_specifier",
    "union_specifier",
    "enum_specifier",
    "template_declaration",
    "template_instantiation",
    "namespace_definition",
    "namespace_alias_definition",
    "linkage_specification",
    "type_definition",
    "alias_declaration",
    "using_declaration",
    "friend_declaration",
    "access_specifier",
    "static_assert_declaration",
    "concept_definition",
    "comment",
];

fn is_declaration_scope(root: Node<'_>, mask: &Mask, masked: &[u8]) -> bool {
    let Some(scope) = root.descendant_for_byte_range(mask.start, mask.end) else {
        return false;
    };
    let mut node = Some(scope);
    while let Some(n) = node {
        let allowed = SCOPES.contains(&n.kind())
            || (n.kind() == "function_declarator"
                && n.child_by_field_name("parameters")
                    .is_some_and(|p| p.end_byte() <= mask.start));
        if !allowed {
            return false;
        }
        node = n.parent();
    }
    if matches!(scope.kind(), "declaration" | "field_declaration")
        && scope.child_by_field_name("declarator").is_none()
    {
        // Masking `int MAX(int a, int b);` down to `int ;` would hide a declarator.
        return false;
    }
    if !ITEM_LISTS.contains(&scope.kind()) {
        return true;
    }
    let Some(next) = (mask.end..masked.len()).find(|&p| !masked[p].is_ascii_whitespace()) else {
        return true;
    };
    if next >= scope.end_byte() {
        return true;
    }
    let Some(mut item) = scope.descendant_for_byte_range(next, next + 1) else {
        return false;
    };
    while let Some(parent) = item.parent() {
        if parent.id() == scope.id() || parent.start_byte() != next {
            break;
        }
        item = parent;
    }
    let kind = item.kind();
    DECLARATION_ITEMS.contains(&kind)
        || kind.starts_with("preproc_")
        || (!item.is_named() && (kind == "}" || kind.starts_with('#')))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masked(src: &str) -> String {
        apply(src, &candidates(src))
    }

    #[test]
    fn masking_keeps_every_byte_offset_and_line_break() {
        let src = "LEVELDB_EXPORT Env* NewMemEnv(Env* e);\nvoid f() LOCKS_EXCLUDED(\n  mu_) {\n}\n";
        let out = masked(src);
        assert_eq!(out.len(), src.len());
        assert_eq!(
            out.match_indices('\n').collect::<Vec<_>>(),
            src.match_indices('\n').collect::<Vec<_>>()
        );
        assert!(out.starts_with("               Env* NewMemEnv"), "{out}");
        assert!(
            !out.contains("LOCKS_EXCLUDED") && !out.contains("mu_"),
            "{out}"
        );
    }

    #[test]
    fn annotation_positions_are_candidates() {
        for (src, gone) in [
            (
                "FMT_CONSTEXPR FMT_INLINE auto f() -> int;",
                "FMT_CONSTEXPR FMT_INLINE",
            ),
            ("int FMT_CAPI fmt_vformat(char* b);", "FMT_CAPI"),
            ("class LEVELDB_EXPORT Cache {};", "LEVELDB_EXPORT"),
            ("struct FMT_API foo : base {};", "FMT_API"),
            (
                "int refs_ GUARDED_BY(refs_mutex_);",
                "GUARDED_BY(refs_mutex_)",
            ),
            ("void f() const FMT_NOEXCEPT;", "FMT_NOEXCEPT"),
            ("int slots_[4] GUARDED_BY(mu_);", "GUARDED_BY"),
            (
                "class text_style {\n  FMT_CONSTEXPR text_style(int s);\n};",
                "FMT_CONSTEXPR",
            ),
            (
                "void log(const char* f, ...) __attribute__((format(printf, 1, 2)));",
                "__attribute__",
            ),
            (
                "FMT_BEGIN_NAMESPACE\nnamespace detail {}\nFMT_END_NAMESPACE\n",
                "FMT_",
            ),
        ] {
            let out = masked(src);
            assert_eq!(out.len(), src.len());
            for word in gone.split(' ') {
                assert!(!out.contains(word), "{src:?} -> {out:?}");
            }
        }
    }

    #[test]
    fn values_strings_comments_and_directives_are_never_candidates() {
        for src in [
            "HANDLE h = open();",
            "HANDLE h;",
            "LPCSTR GetName(void);",
            "struct FOO bar;",
            "int x = MAX(a, b);",
            "return FOO bar;",
            "const char* s = \"LEVELDB_EXPORT Env* x\";",
            "auto r = R\"x(FMT_API int f)x\";",
            "// LEVELDB_EXPORT Env* NewMemEnv\n/* FMT_API auto f() */\n",
            "#define FMT_API __attribute__((visibility(\"default\")))\n#if FOO_API\n#endif\n",
            "HANDLE\nCreateThing(void) { return 0; }\n",
            "int n = 1'000; FOO_T x;",
            "HANDLE CreateThing(void);\nclass Thing {};",
        ] {
            assert_eq!(masked(src), src, "{src:?}");
        }
    }

    #[test]
    fn unclosed_macro_argument_lists_scale_linearly() {
        let src = "A0(\n".repeat(20_000);
        let started = std::time::Instant::now();
        let masks = candidates(&src);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert!(masks.iter().all(|m| m.end - m.start == 2), "{masks:?}");
    }

    #[test]
    fn nested_and_closed_argument_lists_still_pair() {
        let src = "void f() LOCKS_EXCLUDED((a), b(c)) {}\nint g GUARDED_BY(mu;\nint h;\n";
        let out = masked(src);
        assert!(!out.contains("LOCKS_EXCLUDED"), "{out}");
        assert!(out.contains("GUARDED_BY(mu;"), "{out}");
    }

    #[test]
    fn unterminated_quote_in_a_directive_stops_at_the_line_break() {
        for eol in ["\n", "\r\n"] {
            let src = format!("#error don't{eol}FMT_BEGIN_NAMESPACE{eol}int x;{eol}");
            let tokens = tokenize(&src);
            let first = &src[tokens[0].start..tokens[0].end];
            assert_eq!(first, "FMT_BEGIN_NAMESPACE", "{eol:?}");
            assert_eq!(tokens[0].directives, 1);
        }
    }

    #[test]
    fn macro_arguments_never_swallow_a_directive_or_a_body() {
        let src = "void f() LOCKS(a,\n#ifdef X\nb\n#endif\n) {}\nvoid g() OPEN({ x; }) {}\n";
        assert_eq!(masked(src), src);
    }
}

use super::c_rules::is_single_value_body;
use super::line_observers::{
    c_text_identifiers, is_ident_byte, number_end, scan_while, skip_quoted, skip_raw_string,
};
use std::collections::{HashMap, HashSet};

/// Identifiers whose value is the line they are expanded on.
const LINE_SOURCES: &[&str] = &["__LINE__", "__builtin_LINE", "source_location"];

/// `#define` names from a repository's C and C++ headers. A file only sees its own
/// `#define`s in the syntax tree, so without this index a lowercase macro such as
/// `#define wrap(x) #x` or `#define flag 1 || b` from another header looks like an ordinary
/// function or variable. C and C++ rules use it only to block rewrites, never to allow them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderMacros {
    /// `#define name(...)`, with `(` directly after the name.
    function_like: HashSet<String>,
    /// Object-like macros whose body is not one number or one parenthesized expression, so
    /// an expression that uses one may regroup (`#define flag 1 || b`).
    multi_token: HashSet<String>,
    /// Object-like macros whose body is one value (`#define LIMIT 10`, `#define foo (x)`).
    single_value: HashSet<String>,
    /// Names with at least one definition that is not a built-in null pointer constant, so
    /// `#define NULL (make_null())` keeps `NULL` from proving a pointer comparison.
    non_null: HashSet<String>,
    /// Macros whose body reads the line it expands on, directly or through another macro.
    line_observing: HashSet<String>,
    /// For each identifier, the macros whose bodies mention it.
    referenced_by: HashMap<String, HashSet<String>>,
}

impl HeaderMacros {
    pub fn is_empty(&self) -> bool {
        self.function_like.is_empty() && self.multi_token.is_empty() && self.single_value.is_empty()
    }

    /// Records every `#define` in one header's text. The line-observer closure then runs
    /// over the whole index, so build a repository index with [`HeaderMacros::merge_all`]
    /// instead of calling this once per header on the same value.
    pub fn add_header(&mut self, text: &str) {
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        for line in logical_lines(text) {
            let start = trim_horizontal(&line);
            if start.starts_with('#') || start.starts_with("%:") {
                self.add_directive(start);
            }
        }
        self.propagate_line_observers();
    }

    /// Unions per-header indexes, then marks macros that read the line through a macro
    /// another header defines. The closure runs once, so the cost is the total size.
    pub fn merge_all<'a>(parts: impl IntoIterator<Item = &'a HeaderMacros>) -> HeaderMacros {
        let mut merged = HeaderMacros::default();
        for part in parts {
            merged.union_raw(part);
        }
        merged.propagate_line_observers();
        merged
    }

    fn union_raw(&mut self, other: &HeaderMacros) {
        self.function_like
            .extend(other.function_like.iter().cloned());
        self.multi_token.extend(other.multi_token.iter().cloned());
        self.single_value.extend(other.single_value.iter().cloned());
        self.non_null.extend(other.non_null.iter().cloned());
        self.line_observing
            .extend(other.line_observing.iter().cloned());
        for (id, users) in &other.referenced_by {
            self.referenced_by
                .entry(id.clone())
                .or_default()
                .extend(users.iter().cloned());
        }
    }

    /// Marks every macro that reaches a line-observing name through other macro bodies.
    /// Each name is expanded once, so this costs the size of the reference graph.
    fn propagate_line_observers(&mut self) {
        let mut pending: Vec<String> = self.line_observing.iter().cloned().collect();
        let mut expanded = HashSet::new();
        while let Some(name) = pending.pop() {
            if !expanded.insert(name.clone()) {
                continue;
            }
            let Some(users) = self.referenced_by.get(&name) else {
                continue;
            };
            for user in users {
                if self.line_observing.insert(user.clone()) {
                    pending.push(user.clone());
                }
            }
        }
    }

    fn add_directive(&mut self, directive: &str) {
        let Some(rest) = define_rest(directive) else {
            return;
        };
        let name_len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        let (name, after) = rest.split_at(name_len);
        if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
            return;
        }
        for id in c_text_identifiers(after) {
            if LINE_SOURCES.contains(&id) {
                self.line_observing.insert(name.to_string());
            } else if id != name {
                self.referenced_by
                    .entry(id.to_string())
                    .or_default()
                    .insert(name.to_string());
            }
        }
        // Only `(` immediately after the name makes a function-like macro; `#define foo (x)`
        // is object-like with the body `(x)`.
        if after.starts_with('(') || !is_null_literal_body(after) {
            self.non_null.insert(name.to_string());
        }
        if after.starts_with('(') {
            self.function_like.insert(name.to_string());
        } else if is_single_value_body(after.trim()) {
            self.single_value.insert(name.to_string());
        } else {
            self.multi_token.insert(name.to_string());
        }
    }

    pub fn is_function_like(&self, name: &str) -> bool {
        self.function_like.contains(name)
    }

    /// Whether `name` is an object-like macro whose body is not provably one value.
    pub fn is_multi_token(&self, name: &str) -> bool {
        self.multi_token.contains(name)
    }

    /// Whether `name` may not stand for one value where it appears: a function-like macro or
    /// a multi-token object-like macro. A call through either may also be a macro that
    /// stringifies its arguments (`#define wrap2 wrap` where `wrap` is function-like).
    pub(crate) fn is_opaque(&self, name: &str) -> bool {
        self.function_like.contains(name) || self.multi_token.contains(name)
    }

    /// Whether some definition of `name` is anything but a built-in null pointer constant.
    pub(crate) fn defines_non_null(&self, name: &str) -> bool {
        self.non_null.contains(name)
    }

    pub(crate) fn has_line_observing(&self) -> bool {
        !self.line_observing.is_empty()
    }

    /// Whether `name` is a macro whose expansion reads the line it is used on.
    pub(crate) fn observes_line(&self, name: &str) -> bool {
        self.line_observing.contains(name)
    }

    pub fn defines(&self, name: &str) -> bool {
        self.function_like.contains(name)
            || self.multi_token.contains(name)
            || self.single_value.contains(name)
    }
}

/// Text after `define` and the spaces that follow it, for a `#define` or `%:define`
/// directive whose comments are already spaces.
fn define_rest(directive: &str) -> Option<&str> {
    let rest = trim_horizontal(directive);
    let rest = rest.strip_prefix('#').or_else(|| rest.strip_prefix("%:"))?;
    let rest = trim_horizontal(rest).strip_prefix("define")?;
    if rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(trim_horizontal(rest))
}

fn trim_horizontal(text: &str) -> &str {
    text.trim_start_matches([' ', '\t', '\x0b', '\x0c'])
}

/// The header's lines after translation phases 2 and 3: backslash-newlines are joined and
/// each comment becomes one space, so a block comment that spans lines stays inside the
/// directive it starts in. String, character, and raw string literals are kept whole, so a
/// `/*` or `//` inside one never starts a comment, and a raw string's line breaks never end
/// a line.
fn logical_lines(text: &str) -> Vec<String> {
    let text = join_splices(text);
    let b = text.as_bytes();
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut i = 0;
    while i < b.len() {
        let next = b.get(i + 1).copied();
        match (b[i], next) {
            (b'\n', _) => {
                lines.push(std::mem::take(&mut line));
                i += 1;
            }
            (b'/', Some(b'/')) => {
                line.push(' ');
                i = scan_while(b, i, |c| c != b'\n');
            }
            (b'/', Some(b'*')) => {
                line.push(' ');
                i = block_comment_end(b, i);
            }
            _ => {
                let end = token_end(b, i);
                line.push_str(&text[i..end]);
                i = end;
            }
        }
    }
    lines.push(line);
    lines
}

/// Removes every backslash that ends a line. Like GCC and Clang, spaces or tabs between the
/// backslash and the line break are allowed and removed with it.
fn join_splices(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        let after_space = scan_while(b, i + 1, |c| c == b' ' || c == b'\t');
        let newline_len = match &b[after_space..] {
            [b'\r', b'\n', ..] => 2,
            [b'\n', ..] => 1,
            _ => 0,
        };
        if newline_len == 0 {
            i += 1;
            continue;
        }
        out.push_str(&text[copied..i]);
        i = after_space + newline_len;
        copied = i;
    }
    out.push_str(&text[copied..]);
    out.replace('\r', "")
}

/// End of the `/* ... */` comment opening at `i`, or the end of the text if it never closes.
fn block_comment_end(b: &[u8], i: usize) -> usize {
    b[i + 2..]
        .windows(2)
        .position(|w| w == b"*/")
        .map_or(b.len(), |p| i + 2 + p + 2)
}

/// End of the literal, identifier, number, or run of other bytes starting at `i`. Never
/// passes a line break outside a raw string or the start of a comment.
fn token_end(b: &[u8], i: usize) -> usize {
    let c = b[i];
    if c.is_ascii_alphabetic() || c == b'_' {
        let end = scan_while(b, i, is_ident_byte);
        return match (&b[i..end], b.get(end)) {
            (b"R" | b"LR" | b"uR" | b"UR" | b"u8R", Some(b'"')) => skip_raw_string(b, end),
            (b"L" | b"u" | b"U" | b"u8", Some(b'"' | b'\'')) => skip_quoted(b, end),
            _ => end,
        };
    }
    if c.is_ascii_digit() {
        return number_end(b, i);
    }
    if c == b'"' || c == b'\'' {
        return skip_quoted(b, i);
    }
    let special = |c: u8| matches!(c, b'\n' | b'/' | b'"' | b'\'') || is_ident_byte(c);
    scan_while(b, i + 1, |c| !special(c))
}

/// `0`, `0L`, `0ULL`, `(void*)0`, `nullptr`, or `__null`, with optional outer parentheses and
/// whitespace: the spellings a standard library gives `NULL`.
pub(super) fn is_null_literal_body(body: &str) -> bool {
    let mut text: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    while (text.starts_with("((") && text.ends_with(')')) || is_wrapped_zero(&text) {
        text = text[1..text.len() - 1].to_string();
    }
    let integer_zero = text.strip_prefix('0').is_some_and(|suffix| {
        matches!(
            suffix.to_ascii_uppercase().as_str(),
            "" | "L" | "LL" | "U" | "UL" | "ULL"
        )
    });
    integer_zero || matches!(text.as_str(), "(void*)0" | "nullptr" | "__null")
}

/// `(0)`, `(0L)`, `(nullptr)`: one parenthesized word.
fn is_wrapped_zero(text: &str) -> bool {
    text.strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .is_some_and(|inner| {
            !inner.is_empty() && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(text: &str) -> HeaderMacros {
        let mut macros = HeaderMacros::default();
        macros.add_header(text);
        macros
    }

    #[test]
    fn whitespace_before_paren_makes_an_object_like_macro() {
        let m = index("#define wrap(x) #x\n#define foo (x)\n#define bar(a, b) a\n");
        assert!(m.is_function_like("wrap"));
        assert!(m.is_function_like("bar"));
        assert!(!m.is_function_like("foo"));
        assert!(m.defines("foo") && !m.is_multi_token("foo"));
    }

    #[test]
    fn classifies_object_like_bodies() {
        let m = index(
            "#define flag 1 || other\n\
             #  define Q 1 || other\n\
             #define LIMIT 10 /* max */\n\
             #define NEG -1 // negative\n\
             #define EMPTY\n\
             #define alias other_fn\n\
             #define hidden 1 /* */ || b\n\
             #define open 1 /* comment\n\
             continues */ || b\n",
        );
        for name in ["flag", "Q", "EMPTY", "alias", "hidden", "open"] {
            assert!(m.is_multi_token(name), "{name}");
        }
        for name in ["LIMIT", "NEG"] {
            assert!(m.defines(name) && !m.is_multi_token(name), "{name}");
        }
    }

    #[test]
    fn joins_continuation_lines_and_ignores_other_directives() {
        let m = index(
            "#define split \\\n  1 || b\n#include \"x.h\"\n#ifdef defined_name\n#definex y\nint define z;\n",
        );
        assert!(m.is_multi_token("split"));
        assert!(!m.defines("defined_name"));
        assert!(!m.defines("definex"));
        assert!(!m.defines("z"));
        assert!(index("").is_empty());
    }

    #[test]
    fn define_spellings_with_bom_comments_digraphs_and_splices() {
        let m = index(
            "\u{FEFF}#define bom 1 || b\n\
             /* lead */ #define lead 1 || b\n\
             #/* mid */define mid 1 || b\n\
             #define/* after */after 1 || b\n\
             %:define digraph 1 || b\n\
             #define wr\\\nap(x) #x\n\
             /* a #define\n\
             #define commented 1 || b\n\
             */ #define closed 1 || b\n",
        );
        for name in ["bom", "lead", "mid", "after", "digraph", "closed"] {
            assert!(m.is_multi_token(name), "{name}");
        }
        assert!(m.is_function_like("wrap"));
        assert!(!m.defines("wr") && !m.defines("commented"));
    }

    #[test]
    fn comment_markers_inside_literals_do_not_hide_later_defines() {
        let m = index(
            "const char *raw = R\"x(a /* b\nc)x\";\n\
             #define AFTER_RAW 1 || b\n\
             const char *s = \"a /* \\\nb\";\n\
             #define AFTER_SPLICED 1 || b\n\
             int n = 1'000; char c = '/'; char d = '*';\n\
             #define AFTER_CHARS 1 || b\n\
             #define PATTERN \"a/*b\"\n\
             #define AFTER_PATTERN 1 || b\n",
        );
        for name in [
            "AFTER_RAW",
            "AFTER_SPLICED",
            "AFTER_CHARS",
            "PATTERN",
            "AFTER_PATTERN",
        ] {
            assert!(m.is_multi_token(name), "{name}");
        }
    }

    #[test]
    fn multi_line_comment_and_spaced_splice_keep_the_macro_body() {
        let m = index(
            "#define LOG(m) at(m, /* first\n\
             second */ __LINE__)\n\
             #define TRAIL(m) at(m, \\  \n\
             __LINE__)\n\
             #define CRLF(m) at(m, \\\t\r\n__LINE__)\r\n\
             #define NEXT 1 || b\n",
        );
        for name in ["LOG", "TRAIL", "CRLF"] {
            assert!(m.observes_line(name), "{name}");
        }
        assert!(m.is_multi_token("NEXT"));
    }

    #[test]
    fn line_observers_close_over_macros_that_call_them() {
        let m = index(
            "#define LOG_INFO(m) LOG(1, m)\n\
             #define LOG(l, m) log_at(l, __LINE__, m)\n\
             #define HERE_B __builtin_LINE()\n\
             #define HERE_S std::source_location::current()\n\
             #define PLAIN(m) puts(m)\n",
        );
        for name in ["LOG_INFO", "LOG", "HERE_B", "HERE_S"] {
            assert!(m.observes_line(name), "{name}");
        }
        assert!(!m.observes_line("PLAIN"));

        let users = index("#define TRACE(m) LOG_AT(m)\n#define WARN TRACE(\"w\")\n");
        assert!(!users.observes_line("TRACE"));
        let source = index("#define LOG_AT(m) log_at(__LINE__, m)\n");
        let merged = HeaderMacros::merge_all([&users, &source]);
        assert!(merged.observes_line("TRACE") && merged.observes_line("WARN"));
    }

    #[test]
    fn merging_many_headers_that_call_one_logger_is_linear() {
        let logger = index("#define LOG(m) log_at(__LINE__, m)\n");
        let headers: Vec<HeaderMacros> = (0..2000)
            .map(|h| {
                let text: String = (0..20)
                    .map(|k| format!("#define M_{h}_{k}(m) LOG(m)\n"))
                    .collect();
                index(&text)
            })
            .collect();
        let started = std::time::Instant::now();
        let merged = HeaderMacros::merge_all(std::iter::once(&logger).chain(&headers));
        let elapsed = started.elapsed();
        assert!(merged.observes_line("M_0_0") && merged.observes_line("M_1999_19"));
        assert!(elapsed.as_secs_f64() < 1.0, "merge took {elapsed:?}");
    }

    #[test]
    fn null_is_trusted_only_for_null_literal_bodies() {
        let m = index(
            "#define N0 0\n#define N1 ((void*)0)\n#define N2 ( void * ) 0\n#define N3 0L\n\
             #define N4 __null\n#define N5 (nullptr)\n#define N6 (0ULL)\n\
             #define B0 (make_null())\n#define B1 1\n#define B2(x) 0\n#define B3 (void*)1\n",
        );
        for name in ["N0", "N1", "N2", "N3", "N4", "N5", "N6"] {
            assert!(!m.defines_non_null(name), "{name}");
        }
        for name in ["B0", "B1", "B2", "B3"] {
            assert!(m.defines_non_null(name), "{name}");
        }
        let zero = index("#define NULL 0\n");
        let call = index("#define NULL (make_null())\n");
        assert!(HeaderMacros::merge_all([&zero, &call]).defines_non_null("NULL"));
    }
}

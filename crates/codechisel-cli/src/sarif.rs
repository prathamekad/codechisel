//! SARIF 2.1.0 log for `codechisel scan --format sarif` (GitHub Code Scanning and other
//! SARIF consumers). The log only depends on the scan report and file contents, so the
//! same tree produces byte-identical output on every OS.

use codechisel_core::TOOL_VERSION;
use codechisel_core::config::{KnownRule, known_rule};
use codechisel_core::diff::normalize_rel_path;
use codechisel_core::model::{FileReport, FileStatus, Finding, ScanReport, Severity, Span, Tier};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

pub const SARIF_SCHEMA: &str = "https://json.schemastore.org/sarif-2.1.0.json";
pub const SARIF_VERSION: &str = "2.1.0";
const INFORMATION_URI: &str = "https://github.com/prathamekad/codechisel";

#[derive(Debug, Serialize)]
pub struct SarifLog {
    #[serde(rename = "$schema")]
    pub schema: &'static str,
    pub version: &'static str,
    pub runs: Vec<Run>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub tool: Tool,
    pub invocations: Vec<Invocation>,
    /// Stated explicitly because spans are converted from byte columns.
    pub column_kind: &'static str,
    pub results: Vec<SarifResult>,
}

#[derive(Debug, Serialize)]
pub struct Tool {
    pub driver: Driver,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Driver {
    pub name: &'static str,
    pub version: &'static str,
    pub information_uri: &'static str,
    pub rules: Vec<ReportingDescriptor>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportingDescriptor {
    pub id: String,
    pub short_description: Message,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_description: Option<Message>,
    pub help: Message,
    pub default_configuration: Configuration,
    pub properties: RuleProperties,
}

#[derive(Debug, Serialize)]
pub struct Message {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
}

impl Message {
    fn text(text: String) -> Self {
        Self {
            text,
            markdown: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Configuration {
    pub level: &'static str,
}

#[derive(Debug, Serialize)]
pub struct RuleProperties {
    pub tier: Tier,
    pub tags: [&'static str; 2],
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SarifResult {
    pub rule_id: String,
    pub rule_index: usize,
    pub level: &'static str,
    pub message: Message,
    pub locations: Vec<Location>,
    pub properties: ResultProperties,
}

#[derive(Debug, Serialize)]
pub struct ResultProperties {
    /// May be lower than the rule's tier, for example when the condition of a
    /// `expr/redundant-bool` finding is not provably boolean.
    pub tier: Tier,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Location {
    pub physical_location: PhysicalLocation,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhysicalLocation {
    pub artifact_location: ArtifactLocation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<Region>,
}

#[derive(Debug, Serialize)]
pub struct ArtifactLocation {
    pub uri: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Region {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Invocation {
    pub execution_successful: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_execution_notifications: Vec<Notification>,
}

#[derive(Debug, Serialize)]
pub struct Notification {
    pub level: &'static str,
    pub message: Message,
    pub locations: Vec<Location>,
}

/// `root` must be the scan root so file contents can be read to convert byte columns.
pub fn build_sarif(report: &ScanReport, root: &Path) -> SarifLog {
    let rules = rule_descriptors(report);
    let rule_index: BTreeMap<&str, usize> = rules
        .iter()
        .enumerate()
        .map(|(idx, rule)| (rule.id.as_str(), idx))
        .collect();

    let mut results = Vec::new();
    let mut notifications = Vec::new();
    for file in &report.files {
        if file.status != FileStatus::Scanned {
            notifications.push(skipped_notification(file, root));
            continue;
        }
        if file.findings.is_empty() && file.suppression_warnings.is_empty() {
            continue;
        }
        let uri = artifact_uri(&file.path);
        let source = fs::read_to_string(root.join(&file.path)).ok();
        for warning in &file.suppression_warnings {
            notifications.push(Notification {
                level: "warning",
                message: Message::text(warning.message.clone()),
                locations: vec![Location {
                    physical_location: PhysicalLocation {
                        artifact_location: ArtifactLocation { uri: uri.clone() },
                        region: Some(region(&warning.span, source.as_deref())),
                    },
                }],
            });
        }
        for finding in &file.findings {
            results.push(SarifResult {
                rule_id: finding.rule_id.clone(),
                rule_index: rule_index[finding.rule_id.as_str()],
                level: level(finding.severity),
                message: Message::text(finding.message.clone()),
                locations: vec![Location {
                    physical_location: PhysicalLocation {
                        artifact_location: ArtifactLocation { uri: uri.clone() },
                        region: Some(region(&finding.span, source.as_deref())),
                    },
                }],
                properties: ResultProperties { tier: finding.tier },
            });
        }
    }

    SarifLog {
        schema: SARIF_SCHEMA,
        version: SARIF_VERSION,
        runs: vec![Run {
            tool: Tool {
                driver: Driver {
                    name: "CodeChisel",
                    version: TOOL_VERSION,
                    information_uri: INFORMATION_URI,
                    rules,
                },
            },
            invocations: vec![Invocation {
                execution_successful: !notifications.iter().any(|n| n.level == "error"),
                tool_execution_notifications: notifications,
            }],
            column_kind: "utf16CodeUnits",
            results,
        }],
    }
}

/// One descriptor per reported rule ID, sorted by ID so `ruleIndex` values are stable.
fn rule_descriptors(report: &ScanReport) -> Vec<ReportingDescriptor> {
    let mut by_rule: BTreeMap<&str, Vec<&Finding>> = BTreeMap::new();
    for finding in report.files.iter().flat_map(|file| &file.findings) {
        by_rule.entry(&finding.rule_id).or_default().push(finding);
    }
    by_rule
        .into_iter()
        .map(|(id, findings)| {
            let tier = if findings.iter().any(|f| f.tier == Tier::Safe) {
                Tier::Safe
            } else {
                Tier::Diagnostic
            };
            let severity = findings
                .iter()
                .map(|f| f.severity)
                .max_by_key(|s| severity_rank(*s))
                .unwrap_or(Severity::Low);
            // Unregistered IDs still get a descriptor so `ruleIndex` stays valid.
            let (short_description, full_description, help) = match known_rule(id) {
                Some(rule) => (
                    Message::text(rule.summary.to_string()),
                    Some(Message::text(rule.why.to_string())),
                    Message {
                        text: rule.help.to_string(),
                        markdown: Some(rule_help_markdown(rule)),
                    },
                ),
                None => (
                    Message::text(findings[0].message.clone()),
                    None,
                    Message::text(findings[0].rationale.clone()),
                ),
            };
            let tier_tag = match tier {
                Tier::Safe => "tier-1-safe",
                Tier::Diagnostic => "tier-2-diagnostic",
            };
            ReportingDescriptor {
                id: id.to_string(),
                short_description,
                full_description,
                help,
                default_configuration: Configuration {
                    level: level(severity),
                },
                properties: RuleProperties {
                    tier,
                    tags: ["ai-slop", tier_tag],
                },
            }
        })
        .collect()
}

fn rule_help_markdown(rule: &KnownRule) -> String {
    let python_only = rule.languages == ["python"];
    let fence = if python_only { "py" } else { "ts" };
    let mut md = String::new();
    let _ = writeln!(md, "{}\n", rule.help);
    let _ = writeln!(md, "**Why:** {}\n", rule.why);
    let _ = writeln!(md, "**Safety guards:** {}\n", rule.safety_guards);
    let _ = writeln!(
        md,
        "**Before:**\n```{fence}\n{}\n```\n",
        rule.example_before
    );
    let _ = writeln!(md, "**After:**\n```{fence}\n{}\n```\n", rule.example_after);
    if python_only {
        let _ = write!(
            md,
            "**Suppress inline:** `# codechisel-ignore-next-line {} -- <reason>`",
            rule.id
        );
    } else {
        let _ = write!(
            md,
            "**Suppress inline:** `// codechisel-ignore-next-line {} -- <reason>`",
            rule.id
        );
        if rule.languages.contains(&"python") {
            let _ = write!(
                md,
                " (Python: `# codechisel-ignore-next-line {} -- <reason>`)",
                rule.id
            );
        }
    }
    md
}

fn skipped_notification(file: &FileReport, root: &Path) -> Notification {
    // Only a parse failure has a position to point at.
    let error_region = match (file.status, file.parse_error_span.as_ref()) {
        (FileStatus::SkippedParseError, Some(span)) => {
            let source = fs::read_to_string(root.join(&file.path)).ok();
            Some(region(span, source.as_deref()))
        }
        _ => None,
    };
    let text = match file.status {
        FileStatus::SkippedParseError => {
            // Quote the region, not the byte span, so the text agrees with `startColumn`.
            let first = error_region
                .map(|r| format!(" (first at line {}, col {})", r.start_line, r.start_column))
                .unwrap_or_default();
            format!(
                "Skipped {}: {} syntax parse error(s){first}; the file was not analyzed.",
                file.path, file.parse_errors
            )
        }
        _ => format!("Skipped {}: the file could not be read.", file.path),
    };
    Notification {
        level: "error",
        message: Message::text(text),
        locations: vec![Location {
            physical_location: PhysicalLocation {
                artifact_location: ArtifactLocation {
                    uri: artifact_uri(&file.path),
                },
                region: error_region,
            },
        }],
    }
}

fn level(severity: Severity) -> &'static str {
    match severity {
        Severity::High => "error",
        Severity::Medium => "warning",
        Severity::Low => "note",
    }
}

fn severity_rank(severity: Severity) -> u8 {
    match severity {
        Severity::Low => 0,
        Severity::Medium => 1,
        Severity::High => 2,
    }
}

/// Relative `/`-separated URI reference. Every byte outside the RFC 3986 unreserved set
/// (and `/`) is percent-encoded, so spaces, `#`, `%`, `:`, and non-ASCII names stay valid.
pub fn artifact_uri(rel_path: &str) -> String {
    let normalized = normalize_rel_path(rel_path);
    let mut uri = String::with_capacity(normalized.len());
    for byte in normalized.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

/// Spans hold 1-based byte columns; SARIF counts UTF-16 code units by default.
fn region(span: &Span, source: Option<&str>) -> Region {
    let line = |number: usize| source.and_then(|s| s.lines().nth(number.saturating_sub(1)));
    let start_line = span.start_line.max(1);
    let start_column = utf16_column(line(span.start_line), span.start_col).max(1);
    let end_line = span.end_line.max(start_line);
    let end_column = utf16_column(line(span.end_line), span.end_col).max(1);
    Region {
        start_line,
        start_column,
        end_line,
        // A file edited after the scan can convert the two columns inconsistently.
        end_column: if end_line == start_line {
            end_column.max(start_column)
        } else {
            end_column
        },
    }
}

fn utf16_column(line: Option<&str>, byte_column: usize) -> usize {
    let Some(line) = line else {
        return byte_column;
    };
    let offset = byte_column.saturating_sub(1);
    if let Some(prefix) = line.get(..offset) {
        return prefix.encode_utf16().count() + 1;
    }
    // Past the end of the line (a span ending on `\r`): those bytes are ASCII.
    if offset > line.len() {
        return line.encode_utf16().count() + (offset - line.len()) + 1;
    }
    // Not a character boundary, so the file changed after the scan.
    byte_column
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_are_relative_posix_and_percent_encoded() {
        assert_eq!(artifact_uri("src\\app.ts"), "src/app.ts");
        assert_eq!(artifact_uri("./src/app.ts"), "src/app.ts");
        assert_eq!(artifact_uri("my dir/a#b%.ts"), "my%20dir/a%23b%25.ts");
        assert_eq!(artifact_uri("c:x/é.py"), "c%3Ax/%C3%A9.py");
    }

    #[test]
    fn columns_count_utf16_code_units() {
        let line = "// 🚀 Fast é";
        assert_eq!(utf16_column(Some(line), 1), 1);
        // `🚀` is 4 UTF-8 bytes but 2 UTF-16 code units.
        let after_rocket = "// 🚀".len() + 1;
        assert_eq!(utf16_column(Some(line), after_rocket), 6);
        assert_eq!(utf16_column(Some(line), line.len() + 1), 13);
        assert_eq!(utf16_column(Some(line), line.len() + 2), 14);
        assert_eq!(utf16_column(Some(line), 5), 5, "inside a character");
        assert_eq!(utf16_column(None, 7), 7);
    }

    #[test]
    fn unknown_rule_fallback_omits_full_description_and_markdown() {
        let report = ScanReport {
            tool_version: TOOL_VERSION.to_string(),
            root: ".".to_string(),
            scope: "all".to_string(),
            files_scanned: 1,
            files_skipped: 0,
            total_findings: 1,
            safe_fixable: 0,
            diagnostics: 1,
            files: vec![FileReport {
                path: "src/app.ts".to_string(),
                language: codechisel_core::model::Language::TypeScript,
                status: FileStatus::Scanned,
                parse_errors: 0,
                parse_error_span: None,
                findings: vec![Finding {
                    rule_id: "custom/unregistered".to_string(),
                    tier: Tier::Diagnostic,
                    severity: Severity::Low,
                    file: "src/app.ts".to_string(),
                    span: Span {
                        start_byte: 0,
                        end_byte: 5,
                        start_line: 1,
                        start_col: 1,
                        end_line: 1,
                        end_col: 6,
                    },
                    message: "Custom finding message".to_string(),
                    rationale: "Custom rationale".to_string(),
                    edit: None,
                }],
                suppression_warnings: Vec::new(),
            }],
        };

        let descriptors = rule_descriptors(&report);
        assert_eq!(descriptors.len(), 1);
        let descriptor = &descriptors[0];
        assert_eq!(descriptor.id, "custom/unregistered");
        assert_eq!(descriptor.short_description.text, "Custom finding message");
        assert!(descriptor.full_description.is_none());
        assert_eq!(descriptor.help.text, "Custom rationale");
        assert!(descriptor.help.markdown.is_none());

        let json = serde_json::to_value(descriptor).unwrap();
        assert!(json.get("fullDescription").is_none());
        assert!(json["help"].get("markdown").is_none());
    }

    #[test]
    fn rule_help_markdown_handles_python_and_non_python_rules() {
        let known = known_rule("expr/redundant-bool").unwrap();
        let md = rule_help_markdown(known);
        assert!(!md.contains('\r'));
        assert!(md.starts_with(known.help));
        assert!(md.contains(&format!("**Why:** {}", known.why)));
        assert!(md.contains(&format!("**Safety guards:** {}", known.safety_guards)));
        assert!(md.contains(&format!(
            "**Before:**\n```ts\n{}\n```",
            known.example_before
        )));
        assert!(md.contains(&format!("**After:**\n```ts\n{}\n```", known.example_after)));
        assert!(md.contains("// codechisel-ignore-next-line expr/redundant-bool -- <reason>"));
        assert!(md.contains("# codechisel-ignore-next-line expr/redundant-bool -- <reason>"));

        let ts_only = KnownRule {
            id: "test/ts-only",
            tier: Tier::Diagnostic,
            default_severity: Severity::Low,
            languages: &["typescript"],
            summary: "Summary.",
            help: "Help text.",
            why: "Why text.",
            safety_guards: "Guard text.",
            example_before: "const a = 1;",
            example_after: "const b = 1;",
        };
        let ts_md = rule_help_markdown(&ts_only);
        assert!(ts_md.contains("// codechisel-ignore-next-line test/ts-only -- <reason>"));
        assert!(!ts_md.contains("# codechisel-ignore-next-line"));
    }
}

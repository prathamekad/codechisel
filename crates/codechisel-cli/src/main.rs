mod dashboard;
mod hook;
mod lsp;
mod sarif;
mod stats;

use clap::{Args, Parser, Subcommand, ValueEnum};
use codechisel_core::config::{
    ChiselConfig, LoadedConfig, load_config, load_config_with_source, plan_starter_config,
    write_starter_config,
};
use codechisel_core::history::{RunSource, record_clean};
use codechisel_core::model::{
    CleanReport, FileStatus, RepoConventions, ScanReport, ScanScope, Severity, Tier,
};
use codechisel_core::rules::catalog::{KNOWN_RULES, KnownRule, known_rule};
use codechisel_core::{
    clean_repo_with_config, get_repo_conventions_with_config, scan_repo_with_config,
};
use codechisel_mcp::McpConfig;
use hook::{HookFormat, run_hook};
use stats::{StatsArgs, run_stats};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "codechisel",
    version,
    about = "Fast, deterministic CLI and MCP server that removes AI-generated code bloat without changing logic."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Read-only AST scan for AI-generated bloat (git-diff scoped by default).
    Scan {
        #[command(flatten)]
        scope: ScopeArgs,
        /// Only report findings of this tier (`safe` or `diagnostic`).
        #[arg(long, value_enum)]
        tier: Option<TierFilter>,
        /// Only report findings matching this rule ID (repeatable).
        #[arg(long = "rule", value_name = "RULE_ID")]
        rules: Vec<String>,
        /// `sarif` emits SARIF 2.1.0 for GitHub Code Scanning and other SARIF consumers.
        #[arg(long, value_enum, default_value_t = ScanOutputFormat::Text)]
        format: ScanOutputFormat,
        /// Exit with code 2 if any findings exist or any target file was skipped (parse/read errors).
        #[arg(long)]
        fail_on_findings: bool,
    },
    /// Apply provably behavior-preserving Tier 1 AST cleanups (dry-run by default).
    Clean {
        #[command(flatten)]
        scope: ScopeArgs,
        /// Only apply auto-fixes for this Tier 1 rule ID (repeatable).
        #[arg(long = "rule", value_name = "RULE_ID")]
        rules: Vec<String>,
        /// Write cleaned files to disk (without this flag, prints unified diff preview only).
        #[arg(long)]
        apply: bool,
        /// Optional test/typecheck command to run after --apply; auto-rolls back on failure.
        #[arg(long)]
        verify: Option<String>,
        /// Timeout in seconds for --verify commands [default: `[verify] timeout_secs` from
        /// the config, else 30].
        #[arg(long)]
        verify_timeout: Option<u64>,
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
    /// Profile repository coding conventions and existing shared utilities.
    Conventions {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Config file to use instead of `<root>/.codechisel.toml`.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
    /// Show what past cleanups changed, from local history only.
    Stats(StatsArgs),
    /// Explain a rule's rationale, safety guards, examples, and configuration (lists all rules when omitted).
    Explain {
        /// Rule ID to explain (e.g. `expr/redundant-bool`). Omit to list every rule.
        rule_id: Option<String>,
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
    /// Generate a starter `.codechisel.toml` tailored to this repository.
    Init {
        /// Repository root directory.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Overwrite an existing `.codechisel.toml` (refuses symlinks even with --force).
        #[arg(long)]
        force: bool,
        /// Print the generated `.codechisel.toml` to stdout without writing a file.
        #[arg(long)]
        dry_run: bool,
    },
    /// Validate `.codechisel.toml` (or --config) and print the resolved policy.
    CheckConfig {
        /// Repository root directory.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Config file to validate instead of `<root>/.codechisel.toml`.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
    /// Start the local stdio Model Context Protocol (MCP) server.
    Mcp {
        /// Pin the server to this repository root (defaults to current directory when omitted;
        /// when explicitly specified, tool calls cannot target directories outside this root).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Allow MCP tool calls to execute shell verification commands (`verify_command` / `command`).
        #[arg(long)]
        allow_exec: bool,
        /// Timeout in seconds for shell verification commands when --allow-exec is enabled
        /// [default: `[verify] timeout_secs` from the tool call's root config, else 30].
        #[arg(long)]
        verify_timeout: Option<u64>,
    },
    /// Start the local stdio Language Server Protocol (LSP 3.17) server.
    Lsp {
        /// Workspace root directory (defaults to the root URI provided by the LSP client).
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Run fail-open lifecycle hooks for AI coding agents (Antigravity, Claude Code).
    Hook {
        #[command(subcommand)]
        event: HookEvent,
    },
}

#[derive(Subcommand)]
enum HookEvent {
    /// Record pre-existing findings before the agent starts a turn.
    Baseline {
        #[arg(long, value_enum, default_value_t = HookFormat::Antigravity)]
        format: HookFormat,
    },
    /// Check the current git diff before the agent ends a turn; emits JSON on stdout.
    Stop {
        /// Output schema format matching the host agent runtime.
        #[arg(long, value_enum, default_value_t = HookFormat::Antigravity)]
        format: HookFormat,
    },
}

#[derive(Args)]
struct ScopeArgs {
    /// Repository root directory.
    #[arg(long, default_value = ".")]
    root: PathBuf,
    /// Scan the entire repository (respecting .gitignore) instead of only the git diff.
    #[arg(long)]
    all: bool,
    /// Git base ref for diff scoping (e.g. `main`, `HEAD~1`). Defaults to uncommitted changes.
    #[arg(long)]
    base: Option<String>,
    /// Config file to use instead of `<root>/.codechisel.toml`.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Explicit files or directories inside --root to scan instead of git diff.
    paths: Vec<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
enum ScanOutputFormat {
    Text,
    Json,
    Sarif,
}

#[derive(Clone, Copy, ValueEnum)]
enum TierFilter {
    Safe,
    Diagnostic,
}

impl From<TierFilter> for Tier {
    fn from(value: TierFilter) -> Self {
        match value {
            TierFilter::Safe => Tier::Safe,
            TierFilter::Diagnostic => Tier::Diagnostic,
        }
    }
}

/// Prints the error so callers can return `ExitCode::FAILURE` before doing any work.
fn load_cli_config(root: &Path, explicit: Option<&Path>) -> Option<ChiselConfig> {
    load_config(root, explicit)
        .inspect_err(|err| eprintln!("error: {err}"))
        .ok()
}

fn resolve_scope(args: &ScopeArgs) -> ScanScope {
    if args.all {
        ScanScope::All
    } else if !args.paths.is_empty() {
        ScanScope::Paths(args.paths.clone())
    } else {
        ScanScope::GitDiff {
            base: args.base.clone(),
        }
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err)
            if !matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) && std::env::args_os().nth(1).is_some_and(|arg| arg == "hook") =>
        {
            // Claude Code interprets clap's usual exit code 2 as a block.
            println!("{{}}");
            return ExitCode::SUCCESS;
        }
        Err(err) => err.exit(),
    };

    match cli.command {
        Commands::Scan {
            scope,
            tier,
            rules,
            format,
            fail_on_findings,
        } => {
            for id in &rules {
                if known_rule(id).is_none() {
                    print_unknown_rule_error(id);
                    return ExitCode::FAILURE;
                }
            }
            let Some(config) = load_cli_config(&scope.root, scope.config.as_deref()) else {
                return ExitCode::FAILURE;
            };
            let scan_scope = resolve_scope(&scope);
            match scan_repo_with_config(&scope.root, &scan_scope, &config) {
                Ok(mut report) => {
                    report.filter_findings(tier.map(Into::into), &rules);
                    match format {
                        ScanOutputFormat::Json => {
                            println!("{}", serde_json::to_string_pretty(&report).unwrap());
                        }
                        ScanOutputFormat::Sarif => {
                            let log = sarif::build_sarif(&report, &scope.root);
                            println!("{}", serde_json::to_string_pretty(&log).unwrap());
                        }
                        ScanOutputFormat::Text => print_scan_report(&report),
                    }
                    if fail_on_findings && (report.total_findings > 0 || report.files_skipped > 0) {
                        ExitCode::from(2)
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Clean {
            scope,
            rules,
            apply,
            verify,
            verify_timeout,
            format,
        } => {
            if let Err(err) = ChiselConfig::validate_safe_rule_ids(&rules) {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
            if !apply && verify.is_some() {
                eprintln!(
                    "note: --verify only runs with --apply; dry-run preview does not execute shell commands"
                );
            }
            let Some(mut config) = load_cli_config(&scope.root, scope.config.as_deref()) else {
                return ExitCode::FAILURE;
            };
            if let Err(err) = config.restrict_safe_rules(&rules) {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
            let timeout =
                verify_timeout.map_or_else(|| config.verify_timeout(), Duration::from_secs);
            let scan_scope = resolve_scope(&scope);
            match clean_repo_with_config(
                &scope.root,
                &scan_scope,
                apply,
                verify.as_deref(),
                timeout,
                &config,
            ) {
                Ok(report) => {
                    // History is best effort: the cleanup has already succeeded.
                    let _ = record_clean(&scope.root, RunSource::Cli, &report);
                    match format {
                        OutputFormat::Json => {
                            println!("{}", serde_json::to_string_pretty(&report).unwrap());
                        }
                        OutputFormat::Text => print_clean_report(&report),
                    }
                    let verify_failed = report.verify.as_ref().is_some_and(|v| !v.passed);
                    if report.rolled_back || !report.rollback_errors.is_empty() || verify_failed {
                        ExitCode::from(3)
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Conventions {
            root,
            config,
            format,
        } => {
            let Some(config) = load_cli_config(&root, config.as_deref()) else {
                return ExitCode::FAILURE;
            };
            run_conventions(&root, &config, format)
        }
        Commands::Stats(args) => match run_stats(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Explain { rule_id, format } => run_explain(rule_id.as_deref(), format),
        Commands::Init {
            root,
            force,
            dry_run,
        } => run_init(&root, force, dry_run),
        Commands::CheckConfig {
            root,
            config,
            format,
        } => run_check_config(&root, config.as_deref(), format),
        Commands::Mcp {
            root,
            allow_exec,
            verify_timeout,
        } => {
            let pin_root = root.is_some();
            let default_root = root
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let config = McpConfig {
                default_root,
                pin_root,
                allow_exec,
                verify_timeout: verify_timeout.map(Duration::from_secs),
            };
            if let Err(err) = codechisel_mcp::run_stdio_server(config) {
                eprintln!("mcp server error: {err}");
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Commands::Lsp { root } => lsp::run_lsp(root),
        Commands::Hook { event } => {
            let _ = run_hook(std::io::stdin(), std::io::stdout(), event);
            ExitCode::SUCCESS
        }
    }
}

fn run_conventions(root: &Path, config: &ChiselConfig, format: OutputFormat) -> ExitCode {
    let conv = match get_repo_conventions_with_config(root, config) {
        Ok(conv) => conv,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&conv).unwrap()),
        OutputFormat::Text => print_conventions(&conv),
    }
    ExitCode::SUCCESS
}

fn run_explain(rule_id: Option<&str>, format: OutputFormat) -> ExitCode {
    match rule_id {
        None => match format {
            OutputFormat::Json => {
                println!("{}", serde_json::to_string_pretty(KNOWN_RULES).unwrap());
                ExitCode::SUCCESS
            }
            OutputFormat::Text => {
                print_rule_list();
                ExitCode::SUCCESS
            }
        },
        Some(id) => match known_rule(id) {
            Some(rule) => {
                match format {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(rule).unwrap());
                    }
                    OutputFormat::Text => print_rule_explanation(rule),
                }
                ExitCode::SUCCESS
            }
            None => {
                print_unknown_rule_error(id);
                ExitCode::FAILURE
            }
        },
    }
}

fn print_unknown_rule_error(id: &str) {
    let known = KNOWN_RULES
        .iter()
        .map(|r| r.id)
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!("error: unknown rule ID `{id}`\nKnown rules: {known}");
}

fn tier_label(tier: Tier) -> &'static str {
    match tier {
        Tier::Safe => "Tier 1 (SAFE-FIX)",
        Tier::Diagnostic => "Tier 2 (DIAGNOSTIC)",
    }
}

fn severity_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Low => "low",
        Severity::Medium => "medium",
        Severity::High => "high",
    }
}

fn print_rule_list() {
    let max_id_len = KNOWN_RULES.iter().map(|r| r.id.len()).max().unwrap_or(0);
    for (idx, tier) in [Tier::Safe, Tier::Diagnostic].into_iter().enumerate() {
        if idx > 0 {
            println!();
        }
        println!("{}:", tier_label(tier));
        for rule in KNOWN_RULES.iter().filter(|r| r.tier == tier) {
            println!(
                "  {:<width$}  {}",
                rule.id,
                rule.summary,
                width = max_id_len
            );
            println!(
                "  {:<width$}  languages: {}",
                "",
                rule.languages.join(", "),
                width = max_id_len
            );
        }
    }
    println!(
        "\nRun `codechisel explain <rule-id>` for safety guards, examples, and suppression syntax."
    );
}

fn print_rule_explanation(rule: &KnownRule) {
    println!("{}", rule.id);
    println!("  Tier:             {}", tier_label(rule.tier));
    println!(
        "  Default severity: {}",
        severity_label(rule.default_severity)
    );
    println!("  Languages:        {}", rule.languages.join(", "));

    println!("\nSummary & Why");
    println!("  {}", rule.summary);
    println!("  {}", rule.why);

    println!("\nHelp / Action");
    println!("  {}", rule.help);

    println!("\nSafety guards");
    println!("  {}", rule.safety_guards);

    println!("\nExample");
    println!("  Before:");
    for line in rule.example_before.lines() {
        println!("    {line}");
    }
    println!("  After:");
    for line in rule.example_after.lines() {
        println!("    {line}");
    }

    println!("\nConfigure in .codechisel.toml");
    println!("  [rules]");
    println!("  \"{}\" = \"off\"", rule.id);
    if rule.tier == Tier::Safe {
        // Commented out: a second live line for the same key is invalid TOML.
        println!("  # or report without auto-fixing:");
        println!("  # \"{}\" = \"diagnostic\"", rule.id);
    }

    println!("\nSuppress inline");
    println!("  (place on or directly above the line reported by `codechisel scan`)");
    println!(
        "  On that line itself, use codechisel-ignore instead of codechisel-ignore-next-line."
    );
    if rule.languages == ["python"] {
        println!("  # codechisel-ignore-next-line {} -- <reason>", rule.id);
    } else {
        println!("  // codechisel-ignore-next-line {} -- <reason>", rule.id);
        if rule.languages.contains(&"python") {
            println!(
                "  # codechisel-ignore-next-line {} -- <reason>  (Python)",
                rule.id
            );
        }
    }
}

fn run_init(root: &Path, force: bool, dry_run: bool) -> ExitCode {
    if dry_run {
        return match plan_starter_config(root) {
            Ok(plan) => {
                print!("{}", plan.toml);
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        };
    }
    match write_starter_config(root, force) {
        Ok(plan) => {
            let action = if plan.existed { "Updated" } else { "Created" };
            println!("{action} {}", plan.config_path.display());
            if !plan.detected_languages.is_empty() {
                println!("  Languages: {}", plan.detected_languages.join(", "));
            }
            println!(
                "  Sampled {} file(s); indexed {} shared utility symbol(s).",
                plan.files_sampled, plan.utilities_indexed
            );
            if let Some(ref cmd) = plan.suggested_verify {
                println!("  Suggested verify command: codechisel clean --apply --verify \"{cmd}\"");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_check_config(root: &Path, explicit: Option<&Path>, format: OutputFormat) -> ExitCode {
    let loaded = match load_config_with_source(root, explicit) {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&loaded).unwrap());
        }
        OutputFormat::Text => print_loaded_config(&loaded),
    }
    ExitCode::SUCCESS
}

fn print_loaded_config(loaded: &LoadedConfig) {
    match &loaded.path {
        Some(path) => println!("Config: {} (valid)", path.display()),
        None => println!("Config: built-in defaults (no .codechisel.toml found)"),
    }
    let cfg = &loaded.config;
    println!(
        "  Thresholds: deep_nesting={}, max_clean_passes={}",
        cfg.thresholds.deep_nesting, cfg.thresholds.max_clean_passes
    );
    println!("  Verify timeout: {}s", cfg.verify_timeout().as_secs());
    println!(
        "  Utility dirs ({}): {}",
        cfg.profile.utility_dirs.len(),
        cfg.profile.utility_dirs.join(", ")
    );
    if cfg.ignore.is_empty() {
        println!("  Ignore globs: (none)");
    } else {
        println!("  Ignore globs: {}", cfg.ignore.join(", "));
    }
    if cfg.rules.is_empty() {
        println!("  Rule overrides: (none)");
    } else {
        let overrides = cfg
            .rules
            .iter()
            .map(|(id, mode)| format!("{id}={}", mode.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        println!("  Rule overrides: {overrides}");
    }
}

fn print_scan_report(report: &ScanReport) {
    println!(
        "codechisel v{} | scope: {} | scanned: {} | skipped: {}",
        report.tool_version, report.scope, report.files_scanned, report.files_skipped
    );

    let total_warnings: usize = report
        .files
        .iter()
        .map(|f| f.suppression_warnings.len())
        .sum();
    if report.total_findings == 0 && report.files_skipped == 0 && total_warnings == 0 {
        println!("No findings.");
        return;
    }

    for file in &report.files {
        if file.status != FileStatus::Scanned {
            print_skipped_file(file);
            continue;
        }
        if file.findings.is_empty() && file.suppression_warnings.is_empty() {
            continue;
        }
        println!("\n{}", file.path);
        for w in &file.suppression_warnings {
            println!(
                "  {}:{} [WARNING] {}",
                w.span.start_line, w.span.start_col, w.message
            );
        }
        for f in &file.findings {
            let tier_tag = match f.tier {
                Tier::Safe => "SAFE-FIX",
                Tier::Diagnostic => "DIAGNOSTIC",
            };
            println!(
                "  {}:{} [{}] ({}) {}",
                f.span.start_line, f.span.start_col, tier_tag, f.rule_id, f.message
            );
        }
    }

    let mut summary = format!(
        "\nSummary: {} finding(s) ({} safe auto-fixable, {} diagnostic)",
        report.total_findings, report.safe_fixable, report.diagnostics
    );
    if report.files_skipped > 0 {
        summary.push_str(&format!("; {} file(s) skipped", report.files_skipped));
    }
    if total_warnings > 0 {
        summary.push_str(&format!("; {total_warnings} suppression warning(s)"));
    }
    summary.push('.');
    println!("{summary}");
    if report.total_findings > 0 {
        print_rule_breakdown(report);
    }
    if report.safe_fixable > 0 {
        println!(
            "Run `codechisel clean` to preview safe AST edits, or `codechisel clean --apply` to write them."
        );
    }
}

fn print_skipped_file(file: &codechisel_core::model::FileReport) {
    if let Some(ref err_span) = file.parse_error_span {
        println!(
            "\n{} [SKIPPED: {:?}, parse_errors={}, first at line {}, col {}]",
            file.path, file.status, file.parse_errors, err_span.start_line, err_span.start_col
        );
    } else {
        println!(
            "\n{} [SKIPPED: {:?}, parse_errors={}]",
            file.path, file.status, file.parse_errors
        );
    }
}

fn print_rule_breakdown(report: &ScanReport) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for file in &report.files {
        for f in &file.findings {
            *counts.entry(f.rule_id.as_str()).or_insert(0) += 1;
        }
    }
    if counts.len() > 1 {
        let mut sorted: Vec<(&str, usize)> = counts.into_iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let breakdown = sorted
            .into_iter()
            .map(|(rule, count)| format!("{rule} ({count})"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("Rules: {breakdown}");
    }
}

fn print_clean_report(report: &CleanReport) {
    let mode = if report.dry_run { "DRY-RUN" } else { "APPLIED" };
    println!(
        "codechisel clean [{}] | files: {} | edits: {} | rolled_back: {}",
        mode, report.files_modified, report.total_edits, report.rolled_back
    );

    for f in &report.files {
        if let Some(ref reason) = f.skipped_reason {
            println!("\n{} [SKIPPED: {}]", f.path, reason);
            continue;
        }
        if !f.diff.is_empty() {
            println!("\n{}", f.diff.trim_end());
        }
    }

    if let Some(ref vr) = report.verify {
        println!(
            "\nVerification: passed={} | syntax_ok={} | exports_preserved={}",
            vr.passed, vr.syntax_ok, vr.exports_preserved
        );
        if let Some(ref cmd) = vr.command {
            println!("  command `{cmd}` exited with {:?}", vr.command_exit_code);
        }
        if let Some(ref err) = vr.stderr_snippet {
            println!("  stderr: {err}");
        }
        if report.rolled_back {
            println!("All modified files were automatically rolled back to their original state.");
        } else if !report.rollback_errors.is_empty() {
            println!("WARNING: Rollback was INCOMPLETE; some files could not be restored:");
            for err in &report.rollback_errors {
                println!("  - {err}");
            }
        }
    } else if report.dry_run && report.total_edits > 0 {
        println!("\nDry run complete. Re-run with `--apply` to write these edits.");
    }
}

fn print_conventions(conv: &RepoConventions) {
    println!(
        "codechisel conventions | files sampled: {} | avg comment ratio: {:.2} | avg fn lines: {:.1}",
        conv.files_sampled, conv.avg_comment_ratio, conv.avg_function_lines
    );
    if let Some(semi) = conv.js_semicolon_rate {
        println!("  JS/TS semicolon rate: {:.0}%", semi * 100.0);
    }
    if let Some(ref q) = conv.js_quote_style {
        println!("  JS/TS dominant quotes: {q}");
    }
    if !conv.existing_utils.is_empty() {
        println!(
            "  Existing shared utilities ({}):",
            conv.existing_utils.len()
        );
        for u in conv.existing_utils.iter().take(25) {
            println!("    - {} ({}:{})", u.name, u.file, u.line);
        }
    }
}

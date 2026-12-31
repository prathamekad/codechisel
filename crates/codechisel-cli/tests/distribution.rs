use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;
use yaml_rust2::{Yaml, YamlLoader};

fn source(path: &str) -> String {
    fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(path),
    )
    .unwrap()
    .replace("\r\n", "\n")
}

#[test]
fn plugin_and_documented_hooks_match_the_host_protocols() {
    let manifest: Value = serde_json::from_str(&source("plugin/antigravity/hooks.json")).unwrap();
    let guard = &manifest["codechisel-stop-guard"];
    for (event, command, timeout) in [("PreInvocation", "baseline", 10), ("Stop", "stop", 15)] {
        assert_eq!(
            guard[event],
            json!([{"type":"command", "command":format!("codechisel hook {command}"), "timeout":timeout}])
        );
    }
    for file in ["README.md", "skills/codechisel/references/cli-and-mcp.md"] {
        let doc = source(file);
        assert!(doc.contains("PreInvocation"));
        let hooks = doc
            .split("```json")
            .skip(1)
            .filter_map(|block| {
                let config: Value = serde_json::from_str(block.split_once("```")?.0).ok()?;
                config.get("hooks").cloned()
            })
            .next()
            .expect("Claude Code settings");
        for (event, command) in [("UserPromptSubmit", "baseline"), ("Stop", "stop")] {
            let handler = &hooks[event][0]["hooks"][0];
            assert_eq!(handler["type"], "command");
            assert_eq!(
                handler["command"],
                format!("codechisel hook {command} --format claude-code")
            );
        }
    }
}

#[test]
fn installation_and_workspace_guidance_cover_actual_entrypoints() {
    let readme = source("README.md");
    assert!(readme.contains("zero Node/Python/LLM runtime dependencies (diff scoping uses `git`)"));
    assert!(
        readme.to_lowercase().contains("restart antigravity") && readme.contains("~/.cargo/bin")
    );
    assert!(
        source("CONTRIBUTING.md")
            .lines()
            .any(|l| l.contains("codechisel-cli") && l.contains("`hook`"))
    );
    let skill = source("skills/codechisel/SKILL.md");
    assert!(skill.split("\n\n").any(|p| {
        [
            "`root`",
            "repo_conventions",
            "scan_slop",
            "clean_safe",
            "verify_changes",
        ]
        .iter()
        .all(|name| p.contains(name))
    }));
}

#[test]
fn nesting_example_hits_the_rule_and_keeps_undefined_fallthrough() {
    let doc = source("skills/codechisel/references/anti-patterns.md");
    let snippet = doc
        .split_once("```ts")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let (before, after) = snippet.split_once("// Prefer").unwrap();
    for (body, should_flag) in [(before, true), (after, false)] {
        use codechisel_core::{lang::parse_source, model::Language, rules::analyze_tree};
        let src = format!("function example(user) {{\n{body}\n}}");
        let lang = Language::TypeScript;
        let parsed = parse_source(&src, lang).unwrap();
        assert_eq!(parsed.parse_errors, 0);
        let findings = analyze_tree("example.ts", &src, &parsed.tree, lang, &[]);
        assert_eq!(
            findings
                .iter()
                .any(|f| f.rule_id == "complexity/deep-nesting"),
            should_flag
        );
    }
    assert!(after.contains("return;") && !after.contains("return null;"));
    assert!(after.contains("return render(user);"));
}

#[test]
fn bundled_skill_matches_portable_skill_byte_for_byte() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for path in [
        "SKILL.md",
        "references/anti-patterns.md",
        "references/cli-and-mcp.md",
    ] {
        assert!(
            fs::read(root.join("skills/codechisel").join(path)).unwrap()
                == fs::read(root.join("plugin/antigravity/skills/codechisel").join(path)).unwrap(),
            "stale bundle: {path}"
        );
    }
}

#[test]
fn release_tests_before_packaging_and_builds_both_macs_locked() {
    let workflow = source(".github/workflows/release.yml");
    let tests = workflow
        .find("run: cargo test --all-targets --locked")
        .unwrap();
    let build = workflow
        .find("run: cargo build --release --locked --target ${{ matrix.target }}")
        .unwrap();
    assert!(tests < build && build < workflow.find("- name: Package").unwrap());
    for arch in ["aarch64", "x86_64"] {
        assert!(workflow.contains(&format!("os: macos-latest\n            target: {arch}-apple-darwin\n            asset: codechisel-{arch}-macos.tar.gz")));
    }
}

/// `(target, asset)` pairs from the release build matrix.
fn release_assets() -> Vec<(String, String)> {
    let workflow = source(".github/workflows/release.yml");
    let mut lines = workflow.lines().map(str::trim);
    let mut assets = Vec::new();
    while let Some(line) = lines.next() {
        if let Some(target) = line.strip_prefix("target: ").filter(|t| !t.contains("${{")) {
            let asset = lines
                .next()
                .and_then(|l| l.strip_prefix("asset: "))
                .unwrap();
            assets.push((target.to_string(), asset.to_string()));
        }
    }
    assets
}

#[test]
fn release_publishes_checksums_and_binstall_urls_for_every_archive() {
    let assets = release_assets();
    assert_eq!(assets.len(), 5, "{assets:?}");
    let workflow = source(".github/workflows/release.yml");
    let publish = workflow.split_once("\n  publish:\n").unwrap().1;
    assert!(publish.contains("needs: build"));
    assert!(publish.contains("sha256sum codechisel-*.tar.gz codechisel-*.zip > SHA256SUMS.txt"));
    assert!(publish.contains(&format!("-eq {}", assets.len())));
    assert!(publish.contains("dist/SHA256SUMS.txt"));
    assert!(workflow.contains("permissions:\n  contents: read"));

    let manifest: toml::Table =
        toml::from_str(&source("crates/codechisel-cli/Cargo.toml")).unwrap();
    let overrides = manifest["package"]["metadata"]["binstall"]["overrides"]
        .as_table()
        .unwrap();
    assert_eq!(overrides.len(), assets.len());
    for (target, asset) in &assets {
        let entry = &overrides[target.as_str()];
        assert_eq!(
            entry["pkg-url"].as_str().unwrap(),
            format!("{{ repo }}/releases/download/v{{ version }}/{asset}")
        );
        let format = if asset.ends_with(".zip") {
            "zip"
        } else {
            "tgz"
        };
        assert_eq!(entry["pkg-fmt"].as_str(), Some(format), "{target}");
    }
}
fn yaml(path: &str) -> Yaml {
    YamlLoader::load_from_str(&source(path))
        .unwrap_or_else(|err| panic!("{path}: {err}"))
        .remove(0)
}

fn keys(map: &Yaml) -> Vec<&str> {
    map.as_hash()
        .unwrap()
        .keys()
        .map(|k| k.as_str().unwrap())
        .collect()
}

fn workspace_version() -> String {
    let manifest: toml::Table = toml::from_str(&source("Cargo.toml")).unwrap();
    manifest["workspace"]["package"]["version"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Clap rejects unknown subcommands, flags, and enum values before it handles a trailing
/// `--help`, so this validates a documented command line without running it.
fn assert_cli_accepts(command: &str) {
    let words: Vec<&str> = command
        .split_whitespace()
        .map(|w| w.trim_matches(|c| c == '"' || c == '\''))
        .collect();
    assert_eq!(words[0], "codechisel", "{command}");
    let output = Command::new(env!("CARGO_BIN_EXE_codechisel"))
        .args(&words[1..])
        .arg("--help")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("Usage:"),
        "CLI rejects `{command}`: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pre_commit_hooks_run_real_cli_commands_on_supported_files() {
    use codechisel_core::model::Language;
    // pre-commit `identify` tags and the extensions each one matches.
    let tag_extensions = [
        ("ts", &["ts", "mts", "cts"][..]),
        ("tsx", &["tsx"]),
        ("javascript", &["js", "mjs", "cjs"]),
        ("jsx", &["jsx"]),
        ("python", &["py"]),
        ("go", &["go"]),
        ("rust", &["rs"]),
        ("java", &["java"]),
        ("kotlin", &["kt", "kts"]),
        ("c", &["c", "h"]),
        ("c++", &["cpp", "cc", "cxx", "hpp", "hh", "hxx"]),
        ("c#", &["cs"]),
    ];
    let mut covered = Vec::new();
    for (tag, extensions) in tag_extensions {
        for ext in extensions {
            let language = Language::from_path(Path::new(&format!("file.{ext}")))
                .unwrap_or_else(|| panic!("`{tag}` matches .{ext}, which the engine skips"));
            if !covered.contains(&language) {
                covered.push(language);
            }
        }
    }
    for language in [
        Language::TypeScript,
        Language::Tsx,
        Language::JavaScript,
        Language::Jsx,
        Language::Python,
        Language::Go,
        Language::Rust,
        Language::Java,
        Language::Kotlin,
        Language::C,
        Language::Cpp,
        Language::CSharp,
    ] {
        assert!(covered.contains(&language), "no hook tag for {language:?}");
    }
    let expected_tags: Vec<&str> = tag_extensions.iter().map(|(tag, _)| *tag).collect();

    let hooks = yaml(".pre-commit-hooks.yaml");
    let hooks = hooks.as_vec().unwrap();
    let ids: Vec<&str> = hooks.iter().map(|h| h["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["codechisel-scan", "codechisel-clean"]);
    for (hook, entry) in hooks.iter().zip([
        "codechisel scan --fail-on-findings",
        "codechisel clean --apply",
    ]) {
        assert_eq!(hook["entry"].as_str(), Some(entry));
        assert_eq!(hook["language"].as_str(), Some("system"));
        let types: Vec<&str> = hook["types_or"]
            .as_vec()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();
        assert_eq!(types, expected_tags);
        let description = hook["description"].as_str().unwrap();
        for name in [
            "TypeScript",
            "JavaScript",
            "Python",
            "Go",
            "Rust",
            "Java",
            "Kotlin",
            "C",
            "C++",
            "C#",
        ] {
            assert!(
                description.contains(name),
                "{entry}: description omits {name}"
            );
        }
        assert_cli_accepts(&format!("{entry} src/app.ts"));
    }
}

#[test]
fn composite_action_verifies_checksums_and_never_interpolates_inputs_into_scripts() {
    let action = yaml("action.yml");
    assert_eq!(action["runs"]["using"].as_str(), Some("composite"));
    assert_eq!(
        keys(&action["inputs"]),
        [
            "version",
            "base",
            "mode",
            "format",
            "fail-on-findings",
            "upload-sarif"
        ]
    );
    assert_eq!(
        keys(&action["outputs"]),
        [
            "total_findings",
            "safe_fixable",
            "diagnostics",
            "sarif_path"
        ]
    );
    assert_eq!(
        action["inputs"]["version"]["default"].as_str(),
        Some(workspace_version().as_str())
    );

    let steps = action["runs"]["steps"].as_vec().unwrap();
    let scripts: Vec<&str> = steps.iter().filter_map(|s| s["run"].as_str()).collect();
    for step in steps.iter().filter(|s| !s["run"].is_badvalue()) {
        assert_eq!(step["shell"].as_str(), Some("bash"), "{step:?}");
        let script = step["run"].as_str().unwrap();
        assert!(
            !script.contains("${{"),
            "use env: instead of expressions in scripts:\n{script}"
        );
    }
    let install = scripts[0];
    assert!(install.contains("SHA256SUMS.txt") && install.contains("refusing to run it"));
    assert!(install.contains("--proto '=https'"));
    for (_, asset) in release_assets() {
        assert!(install.contains(&format!("asset={asset} ;;")), "{asset}");
    }
    let run = scripts
        .iter()
        .find(|s| s.contains("codechisel scan"))
        .unwrap();
    for annotation in [
        r#"["warning", "SAFE-FIX"]"#,
        r#"["notice", "DIAGNOSTIC"]"#,
        r"::\($level) file=",
    ] {
        assert!(run.contains(annotation), "{annotation}");
    }
    assert!(run.contains("if .parse_error_span != null then"));
    let skipped_span_line = run
        .lines()
        .find(|l| l.contains(".parse_error_span.start_line"))
        .expect("action.yml missing .parse_error_span skipped-file annotation");
    assert!(
        skipped_span_line.contains(r"line=\(.parse_error_span.start_line)"),
        "expected line= in skipped-file annotation: {skipped_span_line}"
    );
    assert!(
        !skipped_span_line.contains("col="),
        "skipped-file annotation must not emit raw byte col=: {skipped_span_line}"
    );
    // Scanned source text must never be read as workflow commands.
    assert!(
        run.contains(r#"echo "::stop-commands::$token""#) && run.contains(r#"echo "::$token::""#)
    );
    for raw in [
        r#"codechisel scan "${scope[@]}" ;;"#,
        r#"cat "$out/scan.json""#,
        r#"cat "$sarif_path""#,
        r"jq -r '.files[].diff'",
    ] {
        let line = run
            .lines()
            .find(|l| l.contains(raw))
            .unwrap_or_else(|| panic!("{raw}"));
        assert!(
            line.contains("print_raw "),
            "unescaped report output: {line}"
        );
    }
    assert_cli_accepts("codechisel scan --base main --format json");
    assert_cli_accepts("codechisel clean --base main --format json");
    assert_cli_accepts("codechisel scan --all");
}

#[test]
fn wrapper_packages_and_action_pin_the_workspace_version() {
    let version = workspace_version();
    let package: Value = serde_json::from_str(&source("packages/npm/package.json")).unwrap();
    assert_eq!(package["version"], version.as_str());
    assert!(package.get("dependencies").is_none());
    let pyproject: toml::Table = toml::from_str(&source("packages/pypi/pyproject.toml")).unwrap();
    assert_eq!(
        pyproject["project"]["version"].as_str(),
        Some(version.as_str())
    );
    assert_eq!(
        pyproject["project"]["dependencies"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
    assert!(
        source("packages/pypi/codechisel_bin/__init__.py")
            .contains(&format!("__version__ = \"{version}\""))
    );
    let plugin: Value = serde_json::from_str(&source("plugin/antigravity/plugin.json")).unwrap();
    assert_eq!(plugin["version"], version.as_str());
    let lock = source("Cargo.lock");
    for krate in [
        "codechisel-cli",
        "codechisel-core",
        "codechisel-mcp",
        "codechisel-wasm",
    ] {
        assert!(
            lock.contains(&format!("name = \"{krate}\"\nversion = \"{version}\"\n")),
            "Cargo.lock pins a different {krate} version"
        );
    }
}

#[test]
fn release_renders_homebrew_formula_from_the_published_checksums() {
    let workflow = source(".github/workflows/release.yml");
    let publish = workflow.split_once("\n  publish:\n").unwrap().1;
    let sums = publish.find("> SHA256SUMS.txt").unwrap();
    let render = publish
        .find("render_formula.py --version \"$GITHUB_REF_NAME\" --checksums dist/SHA256SUMS.txt --output dist/codechisel.rb")
        .unwrap();
    assert!(sums < render && render < publish.find("dist/codechisel.rb\n").unwrap());
    let template = source("packaging/homebrew/codechisel.rb.tmpl");
    for (_, asset) in release_assets()
        .iter()
        .filter(|(_, a)| a.ends_with(".tar.gz"))
    {
        assert!(
            template.contains(&format!("{{{{sha256:{asset}}}}}")),
            "{asset}"
        );
    }
}
const AGENT_PLUGINS: [&str; 4] = ["kiro", "claude-code", "cursor", "codex"];

fn plugin_files(plugin: &str) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut pending = vec![root.join("plugin").join(plugin)];
    let mut files = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let rel = path.strip_prefix(&root).unwrap();
                files.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    files.sort();
    files
}

/// Every `codechisel ...` command line in a JSON document's `command`/`args` fields.
fn json_commands(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(command) = map.get("command").and_then(Value::as_str) {
                let args = map
                    .get("args")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten();
                let line = std::iter::once(command)
                    .chain(args.filter_map(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(line);
            }
            map.values().for_each(|v| json_commands(v, out));
        }
        Value::Array(items) => items.iter().for_each(|v| json_commands(v, out)),
        _ => {}
    }
}

fn split_front_matter(text: &str) -> (Yaml, &str) {
    let rest = text
        .strip_prefix("---\n")
        .expect("front matter must be first");
    let (front, body) = rest.split_once("\n---\n").unwrap();
    (YamlLoader::load_from_str(front).unwrap().remove(0), body)
}

#[test]
fn agent_plugin_files_parse_and_only_reference_real_cli_commands() {
    let agents_md = source("plugin/antigravity/rules/AGENTS.md");
    let mut commands = Vec::new();
    let mut rule_bodies = 0;
    for plugin in AGENT_PLUGINS {
        let files = plugin_files(plugin);
        assert!(files.iter().any(|f| f.ends_with("README.md")), "{plugin}");
        for file in files {
            let text = source(&file);
            if file.ends_with(".json") {
                let value: Value =
                    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{file}: {e}"));
                json_commands(&value, &mut commands);
            } else if file.ends_with(".toml") {
                let table: toml::Table =
                    toml::from_str(&text).unwrap_or_else(|e| panic!("{file}: {e}"));
                let server = &table["mcp_servers"]["codechisel"];
                let args = server["args"].as_array().unwrap().iter();
                let line = std::iter::once(server["command"].as_str().unwrap())
                    .chain(args.map(|a| a.as_str().unwrap()))
                    .collect::<Vec<_>>();
                commands.push(line.join(" "));
            } else if file.ends_with(".mdc") || file.contains("/steering/") {
                let (front, body) = split_front_matter(&text);
                assert!(!front.is_badvalue() && !front.is_null(), "{file}");
                assert_eq!(body, agents_md, "{file}: rules drifted from AGENTS.md");
                rule_bodies += 1;
            } else if file.ends_with("AGENTS.md") {
                assert_eq!(text, agents_md, "{file}: rules drifted from AGENTS.md");
                rule_bodies += 1;
            }
            if file.ends_with(".md") {
                commands.extend(
                    text.lines()
                        .filter(|line| line.starts_with("codechisel "))
                        .map(str::to_string),
                );
            }
        }
    }
    assert_eq!(rule_bodies, 3);
    let codechisel: Vec<_> = commands
        .iter()
        .filter(|c| c.starts_with("codechisel"))
        .collect();
    assert!(codechisel.len() >= 8, "{commands:?}");
    for command in codechisel {
        assert_cli_accepts(command);
    }
}

#[test]
fn agent_plugin_configs_match_each_host_schema() {
    let mcp = json!({"mcpServers": {"codechisel": {"command": "codechisel", "args": ["mcp"]}}});
    for file in [
        "plugin/kiro/settings/mcp.json",
        "plugin/claude-code/.mcp.json",
        "plugin/cursor/.cursor/mcp.json",
    ] {
        assert_eq!(
            serde_json::from_str::<Value>(&source(file)).unwrap(),
            mcp,
            "{file}"
        );
    }

    let kiro: Value = serde_json::from_str(&source("plugin/kiro/hooks/codechisel.json")).unwrap();
    assert_eq!(kiro["version"], "v1");
    let hooks = kiro["hooks"].as_array().unwrap();
    for (hook, (trigger, event, timeout)) in hooks
        .iter()
        .zip([("UserPromptSubmit", "baseline", 10), ("Stop", "stop", 15)])
    {
        assert_eq!(hook["trigger"], trigger);
        assert_eq!(hook["timeout"], timeout);
        assert_eq!(
            hook["action"],
            json!({"type": "command", "command": format!("codechisel hook {event} --format claude-code")})
        );
    }

    let claude: Value = serde_json::from_str(&source("plugin/claude-code/settings.json")).unwrap();
    for (event, command) in [("UserPromptSubmit", "baseline"), ("Stop", "stop")] {
        let handler = &claude["hooks"][event][0]["hooks"][0];
        assert_eq!(handler["type"], "command");
        assert_eq!(
            handler["command"],
            format!("codechisel hook {command} --format claude-code")
        );
    }

    let (cursor, _) = split_front_matter(&source("plugin/cursor/.cursor/rules/codechisel.mdc"));
    assert_eq!(cursor["alwaysApply"].as_bool(), Some(false));
    assert!(cursor["globs"].as_str().unwrap().contains("py"));
    assert!(!cursor["description"].as_str().unwrap().is_empty());
    let (steering, _) = split_front_matter(&source("plugin/kiro/steering/codechisel.md"));
    assert_eq!(steering["inclusion"].as_str(), Some("fileMatch"));
    let patterns = steering["fileMatchPattern"].as_vec().unwrap();
    assert!(patterns.iter().any(|p| p.as_str() == Some("**/*.py")));
}

#[test]
fn docs_and_agent_rules_list_every_supported_extension() {
    let mut expected: Vec<&str> = codechisel_core::lang::supported_extensions().collect();
    expected.sort_unstable();
    let sorted = |mut exts: Vec<String>| {
        exts.sort_unstable();
        exts
    };
    let code_spans = |text: &str| -> Vec<String> {
        text.split('`')
            .skip(1)
            .step_by(2)
            .map(|span| span.trim_start_matches('.').to_string())
            .collect()
    };

    let readme = source("README.md");
    let section = readme
        .split_once("## Supported Languages\n")
        .unwrap()
        .1
        .split_once("\n---")
        .unwrap()
        .0;
    assert_eq!(sorted(code_spans(section)), expected, "README.md");

    let reference = source("skills/codechisel/references/cli-and-mcp.md");
    let files = reference
        .split_once("## Supported Files\n\n")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap();
    assert_eq!(sorted(code_spans(files)), expected, "cli-and-mcp.md");

    let (steering, _) = split_front_matter(&source("plugin/kiro/steering/codechisel.md"));
    let patterns = steering["fileMatchPattern"].as_vec().unwrap();
    let kiro = patterns
        .iter()
        .map(|p| {
            p.as_str()
                .unwrap()
                .strip_prefix("**/*.")
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(sorted(kiro), expected, "Kiro steering");

    let (cursor, _) = split_front_matter(&source("plugin/cursor/.cursor/rules/codechisel.mdc"));
    let globs = cursor["globs"].as_str().unwrap();
    let cursor_exts = globs
        .strip_prefix("**/*.{")
        .and_then(|g| g.strip_suffix('}'))
        .unwrap()
        .split(',')
        .map(str::to_string)
        .collect();
    assert_eq!(sorted(cursor_exts), expected, "Cursor rule globs");

    let languages = [
        "TypeScript",
        "JavaScript",
        "Python",
        "Go",
        "Rust",
        "Java",
        "Kotlin",
        "C",
        "C++",
        "C#",
    ];
    let (skill, _) = split_front_matter(&source("skills/codechisel/SKILL.md"));
    let rules = source("plugin/antigravity/rules/AGENTS.md");
    for name in languages {
        assert!(rules.contains(name), "AGENTS.md omits {name}");
        assert!(
            skill["description"].as_str().unwrap().contains(name),
            "SKILL.md description omits {name}"
        );
        assert!(
            cursor["description"].as_str().unwrap().contains(name),
            "Cursor rule description omits {name}"
        );
    }
}

#[test]
fn playground_setup_snippets_reference_real_cli_commands() {
    let setup = source("playground/src/setup.js");
    let subcommands = ["scan", "clean", "mcp", "hook", "stats", "conventions"];
    let mut checked = 0;
    for line in setup.lines() {
        let Some(start) = subcommands
            .iter()
            .filter_map(|sub| line.find(&format!("codechisel {sub}")))
            .min()
        else {
            continue;
        };
        let command = line[start..].split(['\'', '`', '\\']).next().unwrap();
        assert_cli_accepts(command);
        checked += 1;
    }
    assert!(checked >= 5, "only {checked} commands found");
    for (id, path) in [
        ("codechisel-scan", ".pre-commit-hooks.yaml"),
        ("codechisel-clean", ".pre-commit-hooks.yaml"),
    ] {
        assert!(setup.contains(&format!("- id: {id}")) && source(path).contains(id));
    }
}

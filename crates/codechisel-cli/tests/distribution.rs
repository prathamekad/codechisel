use serde_json::{Value, json};
use std::fs;
use std::path::Path;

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

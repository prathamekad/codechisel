use codechisel_core::config::known_rule;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const SLOP_TS: &str = "\
// ==========
export function isAdult(age: number): boolean {
  // 🚀 Check the threshold
  if (age >= 18) {
    return true;
  } else {
    return false;
  }
}
";

const DEEP_TS: &str = "\
export function deep(a: number, b: number, c: number, d: number): number {
  if (a > 0) {
    if (b > 0) {
      if (c > 0) {
        if (d > 0) {
          return 1;
        }
      }
    }
  }
  return 0;
}
";

struct TempRepo(PathBuf);

impl TempRepo {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "codechisel-sarif-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, text: &str) -> &Self {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        self
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scan(root: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codechisel"))
        .args(["scan", "--format", "sarif", "--root"])
        .arg(root)
        .args(extra)
        .output()
        .unwrap()
}

fn sarif(out: &Output) -> Value {
    let log: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout is not JSON ({err}): {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_sarif_shape(&log);
    log
}

fn run(log: &Value) -> &Value {
    &log["runs"][0]
}

fn results(log: &Value) -> &Vec<Value> {
    run(log)["results"].as_array().unwrap()
}

fn uris(log: &Value) -> BTreeSet<String> {
    results(log)
        .iter()
        .map(|r| {
            r["locations"][0]["physicalLocation"]["artifactLocation"]["uri"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("expected an object, got {value}"))
        .keys()
        .map(String::as_str)
        .collect()
}

/// SARIF 2.1.0 forbids additional properties on these objects, so every key must be one
/// the schema defines and every required key must be present.
fn assert_object(value: &Value, what: &str, required: &[&str], optional: &[&str]) {
    let present = keys(value);
    for key in required {
        assert!(present.contains(key), "{what} is missing `{key}`: {value}");
    }
    for key in &present {
        assert!(
            required.contains(key) || optional.contains(key),
            "{what} has a key SARIF 2.1.0 does not define: `{key}`"
        );
    }
}

fn assert_message(value: &Value, what: &str) {
    assert_object(value, what, &["text"], &["markdown", "id", "arguments"]);
    assert!(!value["text"].as_str().unwrap().is_empty(), "{what}");
    if let Some(markdown) = value.get("markdown") {
        assert!(
            !markdown
                .as_str()
                .unwrap_or_else(|| panic!("{what}.markdown must be a string: {markdown}"))
                .is_empty(),
            "{what}.markdown must be non-empty"
        );
    }
}

fn assert_physical_location(value: &Value, with_region: bool) {
    let required: &[&str] = if with_region {
        &["artifactLocation", "region"]
    } else {
        &["artifactLocation"]
    };
    assert_object(value, "physicalLocation", required, &["region"]);
    let artifact = &value["artifactLocation"];
    assert_object(
        artifact,
        "artifactLocation",
        &["uri"],
        &["uriBaseId", "index"],
    );
    let uri = artifact["uri"].as_str().unwrap();
    assert!(!uri.contains('\\'), "{uri}");
    assert!(!uri.starts_with('/') && !uri.starts_with("./"), "{uri}");
    assert!(!uri.contains(':') && !uri.contains(' '), "{uri}");
    // Optional regions are checked as strictly as required ones.
    let Some(region) = value.get("region") else {
        return;
    };
    assert_object(
        region,
        "region",
        &["startLine", "startColumn", "endLine", "endColumn"],
        &[],
    );
    let field = |key: &str| region[key].as_u64().unwrap();
    assert!(field("startLine") >= 1 && field("startColumn") >= 1);
    assert!(field("endLine") >= field("startLine"));
    if field("endLine") == field("startLine") {
        assert!(field("endColumn") >= field("startColumn"));
    }
}

fn assert_sarif_shape(log: &Value) {
    assert_object(log, "sarifLog", &["version", "runs"], &["$schema"]);
    assert_eq!(
        log["$schema"],
        "https://json.schemastore.org/sarif-2.1.0.json"
    );
    assert_eq!(log["version"], "2.1.0");
    let runs = log["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_object(
        run,
        "run",
        &["tool"],
        &["invocations", "columnKind", "results"],
    );
    assert_eq!(run["columnKind"], "utf16CodeUnits");

    let driver = &run["tool"]["driver"];
    assert_object(&run["tool"], "tool", &["driver"], &[]);
    assert_object(
        driver,
        "driver",
        &["name"],
        &["version", "informationUri", "rules"],
    );
    assert_eq!(driver["name"], "CodeChisel");
    assert_eq!(driver["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        driver["informationUri"],
        "https://github.com/prathamekad/codechisel"
    );

    let rules = driver["rules"].as_array().unwrap();
    let ids: Vec<&str> = rules.iter().map(|r| r["id"].as_str().unwrap()).collect();
    let unique: BTreeSet<&str> = ids.iter().copied().collect();
    assert_eq!(
        unique.len(),
        ids.len(),
        "duplicate rule descriptors: {ids:?}"
    );
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "rules sorted by id");
    for rule in rules {
        assert_object(
            rule,
            "reportingDescriptor",
            &[
                "id",
                "shortDescription",
                "help",
                "defaultConfiguration",
                "properties",
            ],
            &["fullDescription"],
        );
        assert_message(&rule["shortDescription"], "shortDescription");
        if let Some(full_description) = rule.get("fullDescription") {
            assert_message(full_description, "fullDescription");
        }
        assert_message(&rule["help"], "help");
        assert_object(
            &rule["defaultConfiguration"],
            "defaultConfiguration",
            &["level"],
            &[],
        );
        let tier = rule["properties"]["tier"].as_str().unwrap();
        let tag = match tier {
            "safe" => "tier-1-safe",
            "diagnostic" => "tier-2-diagnostic",
            other => panic!("unknown tier {other}"),
        };
        assert_eq!(
            rule["properties"]["tags"],
            serde_json::json!(["ai-slop", tag])
        );
    }

    let results = run["results"]
        .as_array()
        .expect("results is always present");
    for result in results {
        assert_object(
            result,
            "result",
            &[
                "ruleId",
                "ruleIndex",
                "level",
                "message",
                "locations",
                "properties",
            ],
            &[],
        );
        let index = result["ruleIndex"].as_u64().unwrap() as usize;
        assert_eq!(
            rules[index]["id"], result["ruleId"],
            "ruleIndex must match ruleId"
        );
        assert!(matches!(
            result["level"].as_str().unwrap(),
            "error" | "warning" | "note"
        ));
        assert_message(&result["message"], "result.message");
        let locations = result["locations"].as_array().unwrap();
        assert_eq!(locations.len(), 1);
        assert_object(&locations[0], "location", &["physicalLocation"], &[]);
        assert_physical_location(&locations[0]["physicalLocation"], true);
    }

    let invocations = run["invocations"].as_array().unwrap();
    assert_eq!(invocations.len(), 1);
    let invocation = &invocations[0];
    assert_object(
        invocation,
        "invocation",
        &["executionSuccessful"],
        &["toolExecutionNotifications"],
    );
    for note in invocation["toolExecutionNotifications"]
        .as_array()
        .into_iter()
        .flatten()
    {
        assert_object(note, "notification", &["message"], &["level", "locations"]);
        assert_message(&note["message"], "notification.message");
        for location in note["locations"].as_array().unwrap() {
            assert_physical_location(&location["physicalLocation"], false);
        }
    }
}

#[test]
fn fixture_scan_emits_complete_sarif_with_deduplicated_rules() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = scan(&root, &["fixtures/ts_slop/sample.ts"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = sarif(&out);

    let rules = run(&log)["tool"]["driver"]["rules"].as_array().unwrap();
    let rule_ids: BTreeSet<&str> = rules.iter().map(|r| r["id"].as_str().unwrap()).collect();
    let result_ids: BTreeSet<&str> = results(&log)
        .iter()
        .map(|r| r["ruleId"].as_str().unwrap())
        .collect();
    assert_eq!(rule_ids, result_ids, "one descriptor per reported rule");
    assert!(
        results(&log).len() > rules.len(),
        "repeated rules are deduplicated"
    );
    assert_eq!(
        uris(&log),
        BTreeSet::from(["fixtures/ts_slop/sample.ts".to_string()])
    );

    let rule = |id: &str| rules.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(rule("comment/divider-banner")["properties"]["tier"], "safe");
    assert_eq!(
        rule("comment/divider-banner")["defaultConfiguration"]["level"],
        "note"
    );
    assert_eq!(
        rule("control/noop-try-catch")["properties"]["tier"],
        "diagnostic"
    );
    assert_eq!(
        rule("control/noop-try-catch")["defaultConfiguration"]["level"],
        "warning"
    );
    assert_eq!(run(&log)["invocations"][0]["executionSuccessful"], true);
}

#[test]
fn severity_maps_to_sarif_level() {
    let repo = TempRepo::new("levels");
    repo.write("deep.ts", DEEP_TS).write("slop.ts", SLOP_TS);
    let log = sarif(&scan(repo.path(), &["--all"]));
    for result in results(&log) {
        let expected = match result["ruleId"].as_str().unwrap() {
            "complexity/deep-nesting"
            | "control/noop-try-catch"
            | "duplication/reinvented-util" => "warning",
            _ => "note",
        };
        assert_eq!(result["level"], expected, "{result}");
    }
    assert!(
        results(&log)
            .iter()
            .any(|r| r["ruleId"] == "complexity/deep-nesting")
    );
}

#[test]
fn artifact_uris_are_relative_posix_paths_on_every_platform() {
    let repo = TempRepo::new("uris");
    repo.write("src/nested dir/app.ts", SLOP_TS)
        .write("src/ünï/côde#1.ts", SLOP_TS)
        .write("top.ts", SLOP_TS);

    let expected = BTreeSet::from([
        "src/nested%20dir/app.ts".to_string(),
        "src/%C3%BCn%C3%AF/c%C3%B4de%231.ts".to_string(),
        "top.ts".to_string(),
    ]);
    let all = sarif(&scan(repo.path(), &["--all"]));
    assert_eq!(uris(&all), expected);

    // Native separators and `./` prefixes on the command line normalize identically.
    let native = format!(
        ".{sep}src{sep}nested dir{sep}app.ts",
        sep = std::path::MAIN_SEPARATOR
    );
    let explicit = sarif(&scan(repo.path(), &[native.as_str(), "./top.ts"]));
    assert_eq!(
        uris(&explicit),
        BTreeSet::from(["src/nested%20dir/app.ts".to_string(), "top.ts".to_string()])
    );
}

#[test]
fn regions_are_one_based_utf16_columns() {
    let repo = TempRepo::new("columns");
    let src = "// 🚀 Fast path\nexport const x = 1;\n";
    repo.write("emoji.ts", src);
    let log = sarif(&scan(repo.path(), &["emoji.ts"]));
    let result = results(&log)
        .iter()
        .find(|r| r["ruleId"] == "comment/emoji-noise")
        .expect("emoji finding");
    let region = &result["locations"][0]["physicalLocation"]["region"];
    assert_eq!(region["startLine"], 1);
    assert_eq!(region["startColumn"], 1);
    assert_eq!(region["endLine"], 1);
    // The comment is 17 bytes but 15 UTF-16 code units; `endColumn` is exclusive.
    let units = "// 🚀 Fast path".encode_utf16().count() as u64;
    assert_eq!(region["endColumn"], units + 1);
}

#[test]
fn clean_repo_has_empty_results_and_exits_zero() {
    let repo = TempRepo::new("clean");
    repo.write("app.ts", "export const x = 1;\n");
    let out = scan(repo.path(), &["--all", "--fail-on-findings"]);
    assert_eq!(out.status.code(), Some(0));
    let log = sarif(&out);
    assert_eq!(run(&log)["results"], serde_json::json!([]));
    assert_eq!(run(&log)["tool"]["driver"]["rules"], serde_json::json!([]));
    assert_eq!(run(&log)["invocations"][0]["executionSuccessful"], true);
    assert!(
        run(&log)["invocations"][0]
            .get("toolExecutionNotifications")
            .is_none()
    );

    let empty = TempRepo::new("empty");
    let log = sarif(&scan(empty.path(), &["--all", "--fail-on-findings"]));
    assert!(results(&log).is_empty());
}

#[test]
fn fail_on_findings_exits_two_with_valid_sarif() {
    let repo = TempRepo::new("fail");
    repo.write("app.ts", SLOP_TS);
    let out = scan(repo.path(), &["--all", "--fail-on-findings"]);
    assert_eq!(out.status.code(), Some(2));
    let log = sarif(&out);
    assert!(!results(&log).is_empty());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let without = scan(repo.path(), &["--all"]);
    assert_eq!(without.status.code(), Some(0));
    assert_eq!(
        without.stdout, out.stdout,
        "the exit code never changes the log"
    );
}

#[test]
fn skipped_parse_errors_mark_execution_unsuccessful() {
    let repo = TempRepo::new("skipped");
    repo.write("broken.ts", "export function broken( { return ;;\n")
        .write("ok.ts", SLOP_TS);
    let out = scan(repo.path(), &["--all", "--fail-on-findings"]);
    assert_eq!(out.status.code(), Some(2));
    let log = sarif(&out);

    let invocation = &run(&log)["invocations"][0];
    assert_eq!(invocation["executionSuccessful"], false);
    let notes = invocation["toolExecutionNotifications"].as_array().unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["level"], "error");
    assert_eq!(
        notes[0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "broken.ts"
    );
    let text = notes[0]["message"]["text"].as_str().unwrap();
    assert!(text.contains("parse error"), "{}", notes[0]);
    assert!(
        text.contains("line ") && text.contains("col "),
        "{}",
        notes[0]
    );
    let region = &notes[0]["locations"][0]["physicalLocation"]["region"];
    assert!(region["startLine"].as_u64().unwrap() >= 1, "{}", notes[0]);
    assert!(region["startColumn"].as_u64().unwrap() >= 1, "{}", notes[0]);
    assert_eq!(uris(&log), BTreeSet::from(["ok.ts".to_string()]));

    // A parse error alone still fails the gate even though there are no results.
    let only_broken = TempRepo::new("only-broken");
    only_broken.write("broken.ts", "export function broken( { return ;;\n");
    let out = scan(only_broken.path(), &["--all", "--fail-on-findings"]);
    assert_eq!(out.status.code(), Some(2));
    let log = sarif(&out);
    assert!(results(&log).is_empty());
    assert_eq!(run(&log)["invocations"][0]["executionSuccessful"], false);
}

#[test]
fn parse_error_notification_text_and_region_count_utf16_columns() {
    let repo = TempRepo::new("error-columns");
    // The stray `)` is at byte column 24 but UTF-16 column 19.
    repo.write("broken.ts", "const s = \"é€😀\"; )\n");
    let log = sarif(&scan(repo.path(), &["--all"]));
    let notes = run(&log)["invocations"][0]["toolExecutionNotifications"]
        .as_array()
        .unwrap();
    assert_eq!(notes.len(), 1);
    let text = notes[0]["message"]["text"].as_str().unwrap();
    assert!(text.contains("first at line 1, col 19)"), "{text}");
    let region = &notes[0]["locations"][0]["physicalLocation"]["region"];
    assert_eq!(region["startLine"], 1, "{}", notes[0]);
    assert_eq!(region["startColumn"], 19, "{}", notes[0]);
}

#[test]
fn output_is_deterministic_and_honors_config() {
    let repo = TempRepo::new("config");
    repo.write("b.ts", SLOP_TS).write("a.ts", SLOP_TS);
    let first = scan(repo.path(), &["--all"]);
    let second = scan(repo.path(), &["--all"]);
    assert_eq!(first.stdout, second.stdout);
    let log = sarif(&first);
    let order: Vec<&str> = results(&log)
        .iter()
        .map(|r| {
            r["locations"][0]["physicalLocation"]["artifactLocation"]["uri"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert!(order.windows(2).all(|w| w[0] <= w[1]), "{order:?}");

    repo.write(
        ".codechisel.toml",
        "[rules]\n\"expr/redundant-bool\" = \"diagnostic\"\n\"comment/divider-banner\" = \"off\"\n",
    );
    let log = sarif(&scan(repo.path(), &["--all"]));
    let rules = run(&log)["tool"]["driver"]["rules"].as_array().unwrap();
    assert!(rules.iter().all(|r| r["id"] != "comment/divider-banner"));
    let bool_rule = rules
        .iter()
        .find(|r| r["id"] == "expr/redundant-bool")
        .unwrap();
    assert_eq!(bool_rule["properties"]["tier"], "diagnostic");
    assert_eq!(bool_rule["properties"]["tags"][1], "tier-2-diagnostic");

    repo.write(
        ".codechisel.toml",
        "[rules]\n\"complexity/deep-nesting\" = \"safe\"\n",
    );
    let out = scan(repo.path(), &["--all"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "no partial SARIF on a config error");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(".codechisel.toml"), "{stderr}");
    assert!(stderr.contains("complexity/deep-nesting"), "{stderr}");
}

#[test]
fn known_rules_emit_rich_descriptions_and_markdown_help() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let first = scan(&root, &["fixtures/ts_slop/sample.ts"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = scan(&root, &["fixtures/ts_slop/sample.ts"]);
    assert_eq!(
        first.stdout, second.stdout,
        "rich SARIF output must remain byte-identical across runs"
    );

    let log = sarif(&first);
    let rules = run(&log)["tool"]["driver"]["rules"].as_array().unwrap();
    assert!(!rules.is_empty());

    for descriptor in rules {
        let id = descriptor["id"].as_str().unwrap();
        let known = known_rule(id).unwrap_or_else(|| panic!("expected known rule `{id}`"));

        assert_eq!(descriptor["shortDescription"]["text"], known.summary);
        assert_eq!(descriptor["fullDescription"]["text"], known.why);
        assert!(descriptor["fullDescription"].get("markdown").is_none());
        assert_eq!(descriptor["help"]["text"], known.help);

        let markdown = descriptor["help"]["markdown"]
            .as_str()
            .unwrap_or_else(|| panic!("{id} is missing help.markdown"));
        assert!(!markdown.contains('\r'), "{id} markdown must use LF");
        assert!(markdown.contains(known.help), "{id} missing help");
        assert!(
            markdown.contains(&format!("**Why:** {}", known.why)),
            "{id} missing why"
        );
        assert!(
            markdown.contains(&format!("**Safety guards:** {}", known.safety_guards)),
            "{id} missing safety guards"
        );
        assert!(
            markdown.contains(&format!(
                "**Before:**\n```ts\n{}\n```",
                known.example_before
            )),
            "{id} missing Before block"
        );
        assert!(
            markdown.contains(&format!("**After:**\n```ts\n{}\n```", known.example_after)),
            "{id} missing After block"
        );
        assert!(
            markdown.contains(&format!("// codechisel-ignore-next-line {id} -- <reason>")),
            "{id} missing JS/TS suppression hint"
        );
        if known.languages.contains(&"python") {
            assert!(
                markdown.contains(&format!("# codechisel-ignore-next-line {id} -- <reason>")),
                "{id} missing Python suppression hint"
            );
        }
    }
}

#[test]
fn invalid_suppression_emits_warning_notification_with_execution_successful() {
    let repo = TempRepo::new("suppression-warn");
    repo.write(
        "src/app.ts",
        "// codechisel-ignore-next-line typo/rule\nexport const ok = 1;\n",
    );
    let out = scan(repo.path(), &["--all"]);
    assert!(out.status.success());
    let log = sarif(&out);
    let invocation = &run(&log)["invocations"][0];
    assert_eq!(invocation["executionSuccessful"], true);
    let notes = invocation["toolExecutionNotifications"].as_array().unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["level"], "warning");
    assert!(
        notes[0]["message"]["text"]
            .as_str()
            .unwrap()
            .contains("typo/rule")
    );
    let region = &notes[0]["locations"][0]["physicalLocation"]["region"];
    assert_eq!(region["startLine"], 1);
    assert_eq!(region["startColumn"], 1);
}

#[test]
fn sarif_is_rejected_where_it_does_not_apply() {
    for command in ["clean", "conventions"] {
        let out = Command::new(env!("CARGO_BIN_EXE_codechisel"))
            .args([command, "--format", "sarif"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{command}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("invalid value 'sarif'"), "{stderr}");
    }
}

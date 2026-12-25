use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_codechisel"))
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn fresh_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("codechisel-adv-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn run_runtime(file: &Path) -> Option<(Option<i32>, String, String)> {
    let ext = file.extension()?.to_str()?;
    let fname = file.file_name()?.to_str()?;
    let (program, args): (&str, Vec<&str>) = match ext {
        "js" => ("node", vec![fname]),
        "py" => {
            #[cfg(not(target_os = "windows"))]
            let py = if Command::new("python3").arg("--version").output().is_ok() {
                "python3"
            } else {
                "python"
            };
            #[cfg(target_os = "windows")]
            let py = "python";
            (py, vec!["-B", fname])
        }
        _ => return None,
    };
    let out = Command::new(program)
        .args(&args)
        .current_dir(file.parent()?)
        .output()
        .ok()?;
    Some((
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

fn assert_behavior_preserved(label: &str, filename: &str, src: &[u8]) -> Vec<u8> {
    let dir = fresh_dir(label);
    let path = dir.join(filename);
    fs::write(&path, src).unwrap();

    let before = run_runtime(&path);
    let out = Command::new(bin_path())
        .args([
            "clean",
            "--root",
            dir.to_str().unwrap(),
            "--apply",
            "--format",
            "json",
            filename,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{label}: clean failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let after = run_runtime(&path);
    assert_eq!(
        before,
        after,
        "{label}: runtime behavior changed!\nBEFORE: {before:?}\nAFTER:  {after:?}\nFILE:\n{}",
        fs::read_to_string(&path).unwrap_or_default()
    );
    let final_bytes = fs::read(&path).unwrap();
    let _ = fs::remove_dir_all(&dir);
    final_bytes
}

#[test]
fn tier1_preserves_runtime_behavior_across_all_adversarial_js_and_py_probes() {
    // 1. Multiline strings inside try & standalone files (no global blank-line corruption)
    assert_behavior_preserved(
        "py_try_mlstr",
        "a.py",
        b"def build():\n    try:\n        q = \"\"\"SELECT id\nFROM users\nWHERE active\n\"\"\"\n        return q\n    except Exception:\n        raise\n\nprint(repr(build()))\n",
    );
    let py_str = assert_behavior_preserved(
        "py_tidy_str",
        "a.py",
        b"# ==========\nT = \"\"\"a\n\n\n\nb\n   \nc\"\"\"\nprint(repr(T))\n",
    );
    assert!(String::from_utf8_lossy(&py_str).contains("a\n\n\n\nb\n   \nc"));

    let js_tpl = assert_behavior_preserved(
        "js_tidy_tpl",
        "a.js",
        b"// ==========\nconst T = `a\n\n\n\nb\n   \nc`;\nconsole.log(JSON.stringify(T));\n",
    );
    assert!(String::from_utf8_lossy(&js_tpl).contains("a\n\n\n\nb\n   \nc"));

    // 2. JS try/catch scoping, shadowing, braceless if, ASI, template literals
    assert_behavior_preserved(
        "js_two_try_const",
        "a.js",
        b"function load(g) {\n  try {\n    const res = g(1);\n    console.log(res);\n  } catch (e) {\n    throw e;\n  }\n  try {\n    const res = g(2);\n    console.log(res);\n  } catch (e) {\n    throw e;\n  }\n}\nload((x) => x);\n",
    );
    assert_behavior_preserved(
        "js_shadow_var",
        "a.js",
        b"const id = 7;\nfunction f() {\n  console.log(id);\n  try {\n    const id = 1;\n    console.log(id);\n  } catch (e) {\n    throw e;\n  }\n}\nf();\n",
    );
    assert_behavior_preserved(
        "js_braceless_if",
        "a.js",
        b"function f(ready) {\n  if (ready)\n    try {\n      console.log('a');\n      console.log('b');\n    } catch (e) {\n      throw e;\n    }\n}\nf(false);\n",
    );
    assert_behavior_preserved(
        "js_asi",
        "a.js",
        b"const log = (x) => { console.log(x); return () => ['hijack'] }\nfunction f() {\n  const a = log('x')\n  try {\n    [1, 2].forEach((n) => console.log(n))\n  } catch (e) {\n    throw e\n  }\n}\nf()\n",
    );

    // 3. Dangling else & braceless/semicolon-free `if` ASI hazards in JS
    assert_behavior_preserved(
        "js_dangling_else",
        "a.js",
        b"function f(a, b) {\n  if (a)\n    if (b) console.log('ab');\n    else {}\n  else console.log('not a');\n}\nf(false, true);\nf(true, false);\n",
    );
    assert_behavior_preserved(
        "js_empty_else_asi_iife",
        "a.js",
        b"function run(x) { console.log('run', x); return () => () => console.log('hijack') }\nconst a = true\nif (a) run(1)\nelse {}\n(() => console.log('iife'))()\n",
    );
    assert_behavior_preserved(
        "js_empty_else_asi_bracket",
        "a.js",
        b"function run(x) { return [x] }\nconst a = true\nif (a) run(0)\nelse {}\n[7].forEach((n) => console.log('each', n))\n",
    );
    // Terminated forms (`{}` block and explicit `;`) STILL simplify safely.
    let safe_braced = assert_behavior_preserved(
        "js_empty_else_braced_ok",
        "a.js",
        b"function run(x) { console.log('run', x); }\nconst a = true;\nif (a) { run(1) }\nelse {}\n(() => console.log('iife'))()\n",
    );
    assert!(!String::from_utf8_lossy(&safe_braced).contains("else"));
    let safe_semi = assert_behavior_preserved(
        "js_empty_else_semi_ok",
        "a.js",
        b"function run(x) { console.log('run', x); }\nconst a = true;\nif (a) run(1);\nelse {}\n(() => console.log('iife'))()\n",
    );
    assert!(!String::from_utf8_lossy(&safe_semi).contains("else"));

    // 4. Python custom __gt__ returning non-bool (NumPy analogue) + multiline conds + except* + traceback
    assert_behavior_preserved(
        "py_eq_nonbool",
        "a.py",
        b"import json\nclass NpBool:\n    def __init__(s, v): s.v = v\n    def __bool__(s): return s.v\nclass Scalar:\n    def __init__(s, v): s.v = v\n    def __gt__(s, o): return NpBool(s.v > o)\ndef hot(t):\n    if t > 30:\n        return True\n    else:\n        return False\nprint(json.dumps({'hot': hot(Scalar(40))}))\n",
    );
    assert_behavior_preserved(
        "py_multiline_cond",
        "a.py",
        b"def f(a, b, c):\n    if (a == b\n    - c):\n        return True\n    else:\n        return False\nprint(f(2, 5, 3))\n",
    );
    assert_behavior_preserved(
        "py_except_star",
        "a.py",
        b"def f():\n    try:\n        raise ValueError('x')\n    except* ValueError:\n        raise\ntry:\n    f()\nexcept Exception as e:\n    print(type(e).__name__)\n",
    );
    assert_behavior_preserved(
        "py_traceback",
        "a.py",
        b"import traceback\ndef g(): raise ValueError('x')\ndef f():\n    try:\n        g()\n    except ValueError as e:\n        raise e\ntry: f()\nexcept ValueError as e: print([t.lineno for t in traceback.extract_tb(e.__traceback__)])\n",
    );

    // 5. Python provably-boolean `is not` DOES simplify safely and preserves runtime behavior
    let py_safe = assert_behavior_preserved(
        "py_safe_is_not",
        "a.py",
        b"def has_val(x):\n    if x is not None:\n        return True\n    else:\n        return False\nprint(has_val(1), has_val(None))\n",
    );
    assert!(String::from_utf8_lossy(&py_safe).contains("return x is not None"));

    // 6. Mixed line endings & UTF-8 BOM preserved cleanly
    let mixed = assert_behavior_preserved(
        "mixed_eol",
        "a.js",
        b"// ==========\nconst a = 1;\nconst b = 2;\r\nconst c = 3;\nconsole.log(a);\n",
    );
    assert_eq!(
        mixed,
        b"const a = 1;\nconst b = 2;\r\nconst c = 3;\nconsole.log(a);\n"
    );

    let bom = assert_behavior_preserved(
        "bom",
        "a.js",
        b"\xef\xbb\xbf// ==========\nconsole.log(1);\n",
    );
    assert_eq!(bom, b"\xef\xbb\xbfconsole.log(1);\n");
}

#[test]
fn protects_comments_licenses_tables_and_human_rationale_with_zero_false_edits() {
    let cases = [
        (
            "py_cmt_if",
            "a.py",
            "def f(x):\n    if x is not None:  # type: ignore[operator]\n        return True\n    # NOTE: zero is deliberately excluded\n    else:  # pragma: no cover\n        return False\n",
        ),
        (
            "js_cmt_else",
            "a.js",
            "function f(x) {\n  if (x > 1) {\n    console.log(x);\n  } // TODO: handle negatives, see #42\n  else {\n  }\n  if (x > 2) /* istanbul ignore next */ {\n    return true;\n  } // SAFETY: must stay false for 2\n  else {\n    return false;\n  }\n}\n",
        ),
        (
            "license_box",
            "a.js",
            "// =====================================\n// Copyright (c) 2026 Example Corp.\n// Licensed under the Apache License 2.0\n// =====================================\nconsole.log(1);\n",
        ),
        (
            "tall_license_box",
            "a.js",
            "// =====================================\n// Project Name\n//\n// Component: core engine\n// Maintainer: team\n//\n// Copyright (c) 2026 Example Corp.\n// Licensed under the MIT License.\n// =====================================\nconsole.log(1);\n",
        ),
        (
            "emoji_pair_separated",
            "a.js",
            "// ✅ Good\nconst fast = new Map();\n// ❌ Bad\nconst slow = [];\nconsole.log(fast, slow);\n",
        ),
        (
            "numbered_protocol_steps",
            "a.py",
            "def handshake(pub, priv):\n    # Step 1: validate peer key curve\n    check(pub)\n    # Step 2: derive the shared secret\n    return derive(pub, priv)\n",
        ),
        (
            "fp_js",
            "a.js",
            "// Pricing table\n// tier    limit\n// ------  -----\n// free    10\n// pro     100\n\n// ✅ Good: keyed lookup\n// ❌ Bad: linear scan\nconst m = new Map();\n\n// return m.get(\"legacyKey\")\n\n// Convert minutes to milliseconds\nconst ms = 5 * 60 * 1000;\n\nfunction price(cents) {\n  // Convert cents to dollars, rounding half-even per finance policy\n  const dollars = cents / 100;\n  // Return null on cache miss, never undefined\n  return m.get(dollars) ?? null;\n}\n\nfunction up(x) {\n  // Check if user is over 18 (GDPR art. 8, not COPPA 13)\n  if (x > 18) console.log(\"a\");\n  // Validate before the DB lock is taken; reversing deadlocks\n  if (x > 19) console.log(\"b\");\n  // Initialize to -1: 0 is a valid index\n  let i = -1;\n  // Set timeout to 29s, API Gateway kills us at 30s\n  const timeout = 29000;\n  // Update balance before emitting event (reentrancy)\n  let balance = 1;\n  // Fetch timeout is in seconds, not ms\n  fetch_timeout(timeout);\n}\n// add handler once auth lands: app.use(handler)\nconst handler = 1;\n",
        ),
        (
            "fp_py",
            "a.py",
            "\"\"\"Sphinx-gallery example.\"\"\"\nimport math\n\n################################################################################\n# Plot the curve\n# --------------\n# Text cell.\nx = 1\n\n# Return code 2 means partial success (see runbook)\nreturned = 2\n\ndef f(rows):\n    # Return rows sorted newest-first; the UI relies on it\n    return rows[::-1]\n\ndef g(items):\n    # Iterate over a copy: callbacks mutate items\n    for i in list(items):\n        i()\n    # Set lr to 3e-4 (Karpathy constant, tuned on val)\n    lr = 3e-4\n    # return cached_lr(lr)\n    return lr\n",
        ),
    ];

    for (label, fname, src) in cases {
        let dir = fresh_dir(label);
        let p = dir.join(fname);
        fs::write(&p, src).unwrap();

        let out = Command::new(bin_path())
            .args([
                "clean",
                "--root",
                dir.to_str().unwrap(),
                "--apply",
                "--format",
                "json",
                fname,
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let after = fs::read_to_string(&p).unwrap();
        assert_eq!(
            after, src,
            "{label}: false positive edit occurred!\nAFTER:\n{after}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn git_diff_subdir_configs_unicode_drift_and_injection_security() {
    let slop = "function n(x) {\n  // Check if x is big\n  if (x > 1) {\n    return true;\n  } else {\n    return false;\n  }\n}\n";
    let leg = "function legacy(x) {\n  // Check if x is positive\n  if (x > 1) {\n    console.log(x);\n  }\n}\n";

    // 1. Subdir root works AND never edits wrong file when outside file changes
    let d = fresh_dir("wrongfile");
    run_git(&d, &["init", "-q", "-b", "main"]);
    fs::create_dir_all(d.join("src")).unwrap();
    fs::create_dir_all(d.join("pkg/src")).unwrap();
    fs::write(d.join("src/a.js"), leg).unwrap();
    fs::write(d.join("pkg/src/a.js"), leg).unwrap();
    run_git(&d, &["add", "."]);
    run_git(&d, &["commit", "-qm", "init"]);

    fs::write(
        d.join("src/a.js"),
        leg.replace("positive", "really positive"),
    )
    .unwrap();
    let out = Command::new(bin_path())
        .args([
            "clean",
            "--root",
            d.join("pkg").to_str().unwrap(),
            "--apply",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(fs::read_to_string(d.join("pkg/src/a.js")).unwrap(), leg);
    let _ = fs::remove_dir_all(&d);

    // 2. Git configs (noprefix, mnemonicPrefix, color.ui=always) + Unicode filename
    for (k, v) in [
        ("diff.noprefix", "true"),
        ("diff.mnemonicPrefix", "true"),
        ("color.ui", "always"),
    ] {
        let d = fresh_dir("gitcfg");
        run_git(&d, &["init", "-q", "-b", "main"]);
        run_git(&d, &["config", k, v]);
        fs::write(d.join("café.js"), "let q = 1;\n").unwrap();
        run_git(&d, &["add", "."]);
        run_git(&d, &["commit", "-qm", "init"]);
        fs::write(d.join("café.js"), format!("let q = 1;\n{slop}")).unwrap();

        let out = Command::new(bin_path())
            .args(["scan", "--root", d.to_str().unwrap(), "--fail-on-findings"])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "Failed with {k}={v}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let _ = fs::remove_dir_all(&d);
    }

    // 2b. diff.interHunkContext must NOT pull untouched legacy lines into scope
    let d = fresh_dir("interhunk");
    run_git(&d, &["init", "-q", "-b", "main"]);
    run_git(&d, &["config", "diff.interHunkContext", "50"]);
    let base_src = format!("let top = 1;\n{leg}\nlet mid = 2;\nlet bot = 3;\n");
    fs::write(d.join("a.js"), &base_src).unwrap();
    run_git(&d, &["add", "."]);
    run_git(&d, &["commit", "-qm", "init"]);
    let edited_src = format!("let top = 10;\n{leg}\nlet mid = 2;\nlet bot = 30;\n");
    fs::write(d.join("a.js"), &edited_src).unwrap();
    let out = Command::new(bin_path())
        .args(["clean", "--root", d.to_str().unwrap(), "--apply"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        fs::read_to_string(d.join("a.js")).unwrap(),
        edited_src,
        "interHunkContext must not pull untouched legacy block into diff scope"
    );
    let _ = fs::remove_dir_all(&d);

    // 3. Staged + unstaged drift must NOT leak onto untouched legacy lines
    let d = fresh_dir("drift");
    run_git(&d, &["init", "-q", "-b", "main"]);
    fs::write(d.join("a.js"), format!("{leg}\nlet z = 0;\n")).unwrap();
    run_git(&d, &["add", "."]);
    run_git(&d, &["commit", "-qm", "init"]);
    let staged = format!("{leg}\nlet z = 0;\nlet y1 = 0;\nlet y2 = 0;\nlet y3 = 0;\n");
    fs::write(d.join("a.js"), &staged).unwrap();
    run_git(&d, &["add", "."]);
    fs::write(
        d.join("a.js"),
        format!("let p1;\nlet p2;\nlet p3;\nlet p4;\nlet p5;\n{staged}"),
    )
    .unwrap();
    let out = Command::new(bin_path())
        .args(["clean", "--root", d.to_str().unwrap(), "--apply"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        fs::read_to_string(d.join("a.js"))
            .unwrap()
            .contains("// Check if x is positive"),
        "Staged/unstaged drift wrongly modified legacy comment"
    );
    let _ = fs::remove_dir_all(&d);

    // 4. --base captures staged changes AND untracked files
    let d = fresh_dir("base_untracked");
    run_git(&d, &["init", "-q", "-b", "main"]);
    fs::write(d.join("a.js"), "let q = 1;\n").unwrap();
    run_git(&d, &["add", "."]);
    run_git(&d, &["commit", "-qm", "init"]);
    run_git(&d, &["checkout", "-qb", "feat"]);
    fs::write(d.join("a.js"), format!("let q = 1;\n{slop}")).unwrap();
    run_git(&d, &["add", "."]);
    fs::write(d.join("new.js"), slop).unwrap();
    let out = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            d.to_str().unwrap(),
            "--base",
            "main",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["files_scanned"], 2);
    let _ = fs::remove_dir_all(&d);

    // 5. Git argument injection (`--base=--output=victim`) must fail safely without touching victim
    let d = fresh_dir("inj");
    run_git(&d, &["init", "-q", "-b", "main"]);
    fs::write(d.join("a.js"), "let q = 1;\n").unwrap();
    run_git(&d, &["add", "."]);
    run_git(&d, &["commit", "-qm", "init"]);
    fs::write(d.join("victim...HEAD"), "precious").unwrap();
    let out = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            d.to_str().unwrap(),
            "--base=--output=victim",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(d.join("victim...HEAD")).unwrap(),
        "precious"
    );
    let _ = fs::remove_dir_all(&d);

    // 6. Path traversal outside --root must be rejected
    let d = fresh_dir("trav");
    fs::create_dir_all(d.join("root")).unwrap();
    fs::write(d.join("outside.js"), "// ==========\nlet a = 1;\n").unwrap();
    let out = Command::new(bin_path())
        .args([
            "clean",
            "--root",
            d.join("root").to_str().unwrap(),
            "--apply",
            "../outside.js",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(d.join("outside.js")).unwrap(),
        "// ==========\nlet a = 1;\n"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn transactional_apply_windows_quoting_export_default_and_fail_closed() {
    let banner = "// ==========\nlet a = 1;\n";

    // 1. Export default object cleans cleanly alongside sibling files (no false export failure)
    let d = fresh_dir("export_default");
    fs::write(d.join("a.js"), banner).unwrap();
    fs::write(
        d.join("cfg.js"),
        "export default {\n  ok(n) {\n    if (n > 1) {\n      return true;\n    } else {\n      return false;\n    }\n  },\n};\n",
    )
    .unwrap();
    let out = Command::new(bin_path())
        .args(["clean", "--root", d.to_str().unwrap(), "--all", "--apply"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(fs::read_to_string(d.join("a.js")).unwrap(), "let a = 1;\n");
    assert!(
        fs::read_to_string(d.join("cfg.js"))
            .unwrap()
            .contains("return n > 1;")
    );
    let _ = fs::remove_dir_all(&d);

    // 2. Read-only second file rolls back first file (no partial writes)
    let d = fresh_dir("ro");
    fs::write(d.join("a.js"), banner).unwrap();
    fs::write(d.join("b.js"), banner).unwrap();
    let mut perms = fs::metadata(d.join("b.js")).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(d.join("b.js"), perms).unwrap();

    let out = Command::new(bin_path())
        .args(["clean", "--root", d.to_str().unwrap(), "--all", "--apply"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(d.join("a.js")).unwrap(),
        banner,
        "a.js must be rolled back when b.js write fails"
    );
    let mut perms_w = fs::metadata(d.join("b.js")).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms_w.set_readonly(false);
    let _ = fs::set_permissions(d.join("b.js"), perms_w);
    let _ = fs::remove_dir_all(&d);

    // 3. Quoting in --verify (both passing and failing quoted commands with spaces)
    for (cmd, expect_pass) in [
        (r#"node -e "process.exit(0)""#, true),
        (r#"node -e "const a = 1; process.exit(0)""#, true),
        (r#"node -e "process.exit(1)""#, false),
        (r#"node -e "if (1 > 0) { process.exit(1) }""#, false),
    ] {
        let d = fresh_dir("quote");
        fs::write(d.join("a.js"), banner).unwrap();
        let out = Command::new(bin_path())
            .args([
                "clean",
                "--root",
                d.to_str().unwrap(),
                "--all",
                "--apply",
                "--verify",
                cmd,
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            expect_pass,
            "cmd `{cmd}` expected pass={expect_pass}, got {:?}\nstdout:{}\nstderr:{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let content = fs::read_to_string(d.join("a.js")).unwrap();
        if expect_pass {
            assert_eq!(content, "let a = 1;\n");
        } else {
            assert_eq!(content, banner, "failing verify must roll back a.js");
        }
        let _ = fs::remove_dir_all(&d);
    }

    // 4. --fail-on-findings exits non-zero on skipped parse-error files
    let d = fresh_dir("pe");
    fs::write(d.join("bad.js"), "function ( {{{\n").unwrap();
    let out = Command::new(bin_path())
        .args([
            "scan",
            "--root",
            d.to_str().unwrap(),
            "--all",
            "--fail-on-findings",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let _ = fs::remove_dir_all(&d);

    // 5. Verify timeout kills entire process tree (even never-exiting child) promptly and rolls back
    let d = fresh_dir("timeout_forever");
    fs::write(d.join("a.js"), banner).unwrap();
    let t0 = Instant::now();
    let out = Command::new(bin_path())
        .args([
            "clean",
            "--root",
            d.to_str().unwrap(),
            "--all",
            "--apply",
            "--format",
            "json",
            "--verify-timeout",
            "1",
            "--verify",
            r#"node -e "setInterval(() => {}, 1000)""#,
        ])
        .output()
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(out.status.code(), Some(3));
    assert!(
        elapsed.as_secs_f64() < 4.5,
        "verify timeout took {elapsed:?} instead of killing child tree promptly"
    );
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["rolled_back"], true);
    assert_eq!(rep["verify"]["timed_out"], true);
    assert_eq!(fs::read_to_string(d.join("a.js")).unwrap(), banner);
    let _ = fs::remove_dir_all(&d);

    // 5b. Verify command that exits 0 while spawning an orphan background child must NOT hang
    let d = fresh_dir("bg_child");
    fs::write(d.join("a.js"), banner).unwrap();
    let bg_cmd = r#"node -e "require('child_process').spawn(process.execPath, ['-e', 'setTimeout(()=>{}, 10000)'], {stdio:'inherit'}); console.log('ok'); process.exit(0)""#;
    let t0 = Instant::now();
    let out = Command::new(bin_path())
        .args([
            "clean",
            "--root",
            d.to_str().unwrap(),
            "--all",
            "--apply",
            "--format",
            "json",
            "--verify-timeout",
            "2",
            "--verify",
            bg_cmd,
        ])
        .output()
        .unwrap();
    let elapsed = t0.elapsed();
    assert!(
        out.status.success(),
        "background-child verify failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed.as_secs_f64() < 4.5,
        "exited-0 verify with lingering background child hung for {elapsed:?}"
    );
    assert_eq!(fs::read_to_string(d.join("a.js")).unwrap(), "let a = 1;\n");
    let _ = fs::remove_dir_all(&d);

    // 5c. Concurrent edit made during verify is NOT silently clobbered on rollback
    let d = fresh_dir("concurrent_edit");
    fs::write(d.join("a.js"), banner).unwrap();
    let out = Command::new(bin_path())
        .args([
            "clean",
            "--root",
            d.to_str().unwrap(),
            "--all",
            "--apply",
            "--format",
            "json",
            "--verify",
            r#"node -e "require('fs').writeFileSync('a.js', 'let userEdit = 42;\n'); process.exit(1)""#,
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["rolled_back"], false);
    assert!(
        rep["rollback_errors"][0]
            .as_str()
            .unwrap_or("")
            .contains("modified externally"),
        "expected concurrent-edit warning, got: {rep}"
    );
    assert_eq!(
        fs::read_to_string(d.join("a.js")).unwrap(),
        "let userEdit = 42;\n"
    );
    let _ = fs::remove_dir_all(&d);

    // 6. Rollback write failure is reported honestly (never falsely claims rolled_back=true)
    #[cfg(target_os = "windows")]
    {
        let d = fresh_dir("rbfail");
        fs::write(d.join("a.js"), banner).unwrap();
        let out = Command::new(bin_path())
            .args([
                "clean",
                "--root",
                d.to_str().unwrap(),
                "--all",
                "--apply",
                "--format",
                "json",
                "--verify",
                "attrib +R a.js & exit /b 1",
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rep["rolled_back"], false);
        assert!(
            !rep["rollback_errors"].as_array().unwrap().is_empty(),
            "expected explicit rollback_errors, got: {rep}"
        );
        let mut perms = fs::metadata(d.join("a.js")).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(d.join("a.js"), perms);
        let _ = fs::remove_dir_all(&d);
    }

    // 7. Spawn failure during verify (NUL byte in MCP) still rolls back modified files
    let d = fresh_dir("spawn_nul");
    fs::write(d.join("a.js"), banner).unwrap();
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "clean_safe",
            "arguments": {
                "root": d.to_str().unwrap(),
                "scope": "all",
                "dry_run": false,
                "verify_command": "npm test\u{0000}"
            }
        }
    });
    let mut child = Command::new(bin_path())
        .args(["mcp", "--root", d.to_str().unwrap(), "--allow-exec"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.as_mut().unwrap(), "{msg}").unwrap();
    let mcp_out = child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    assert_eq!(
        fs::read_to_string(d.join("a.js")).unwrap(),
        banner,
        "a.js must be rolled back when verify command fails to spawn"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn deep_ast_does_not_overflow_stack_and_mcp_paths_and_concurrent_ping_work() {
    // 1. 10,000-term concat + 1,000-branch else-if + 5,000-term chained || and Python `or`
    let d = fresh_dir("deep_ast");
    let concat = format!(
        "const s = {};\n",
        (0..10_000)
            .map(|i| format!("\"l{i}\""))
            .collect::<Vec<_>>()
            .join(" +\n  ")
    );
    let elifs = format!(
        "function f(x) {{\n{}{{ h(); }}\n}}\n",
        (0..1_000)
            .map(|i| format!("if (x === {i}) {{ g({i}); }} else "))
            .collect::<String>()
    );
    let js_or_chain = format!(
        "function b(x) {{\n  if ({}) {{ return true; }} else {{ return false; }}\n}}\n",
        (0..5_000)
            .map(|i| format!("x === {i}"))
            .collect::<Vec<_>>()
            .join(" || ")
    );
    let py_or_chain = format!(
        "def b(x):\n    if {}:\n        return True\n    else:\n        return False\n",
        (0..5_000)
            .map(|i| format!("x is {i}"))
            .collect::<Vec<_>>()
            .join(" or ")
    );
    fs::write(d.join("concat.js"), concat).unwrap();
    fs::write(d.join("elifs.js"), elifs).unwrap();
    fs::write(d.join("or_chain.js"), js_or_chain).unwrap();
    fs::write(d.join("or_chain.py"), py_or_chain).unwrap();
    let out = Command::new(bin_path())
        .args(["scan", "--root", d.to_str().unwrap(), "--all"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "deep AST scan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&d);

    // 2. MCP `paths` without `scope` only modifies requested file; never touches sibling file
    let d = fresh_dir("mcp_scope");
    run_git(&d, &["init", "-q", "-b", "main"]);
    run_git(&d, &["commit", "-q", "--allow-empty", "-m", "i"]);
    let banner = "// ==========\nlet a = 1;\n";
    fs::write(d.join("a.js"), banner).unwrap();
    fs::write(d.join("b.js"), banner).unwrap();

    let mut child = Command::new(bin_path())
        .args([
            "mcp",
            "--root",
            d.to_str().unwrap(),
            "--allow-exec",
            "--verify-timeout",
            "10",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"clean_safe","arguments":{"paths":["a.js"],"dry_run":false}}})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut line1 = String::new();
    reader.read_line(&mut line1).unwrap();
    assert_eq!(fs::read_to_string(d.join("a.js")).unwrap(), "let a = 1;\n");
    assert_eq!(
        fs::read_to_string(d.join("b.js")).unwrap(),
        banner,
        "b.js must remain untouched when only paths=['a.js'] was passed"
    );

    // 3. Ping must reply promptly while a slow verify_changes command is running
    let slow_cmd = r#"node -e "setTimeout(() => process.exit(0), 2500)""#;
    let start = Instant::now();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"verify_changes","arguments":{"paths":["a.js"],"command":slow_cmd}}})
    )
    .unwrap();
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":3,"method":"ping"})).unwrap();
    stdin.flush().unwrap();

    let mut first_reply = String::new();
    reader.read_line(&mut first_reply).unwrap();
    let ping_elapsed = start.elapsed();
    let first_json: Value = serde_json::from_str(&first_reply).unwrap();
    assert_eq!(
        first_json["id"], 3,
        "ping (id=3) should return ahead of slow verify (id=2), got: {first_json}"
    );
    assert!(
        ping_elapsed.as_secs_f64() < 1.5,
        "ping waited {ping_elapsed:?} behind slow verify"
    );

    let mut second_reply = String::new();
    reader.read_line(&mut second_reply).unwrap();
    let second_json: Value = serde_json::from_str(&second_reply).unwrap();
    assert_eq!(second_json["id"], 2);

    // 4. Pinned `--root` rejects tool calls attempting to target an external directory
    let outside = fresh_dir("mcp_outside");
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"scan_slop","arguments":{"root":outside.to_str().unwrap(),"scope":"all"}}})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut escape_reply = String::new();
    reader.read_line(&mut escape_reply).unwrap();
    let escape_json: Value = serde_json::from_str(&escape_reply).unwrap();
    assert_eq!(
        escape_json["error"]["code"], -32602,
        "pinned --root must reject outside root, got: {escape_json}"
    );
    let _ = fs::remove_dir_all(&outside);

    drop(stdin);
    let _ = child.wait();
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn readme_before_and_after_example_matches_actual_clean_output() {
    let readme = fs::read_to_string(workspace_root().join("README.md"))
        .unwrap()
        .replace("\r\n", "\n");
    let blocks: Vec<&str> = readme.split("```ts\n").skip(1).collect();
    assert!(blocks.len() >= 2);
    let before = blocks[0]
        .split("```")
        .next()
        .unwrap()
        .strip_prefix("// Before\n")
        .unwrap();
    let expected_after = blocks[1]
        .split("```")
        .next()
        .unwrap()
        .strip_prefix("// After `codechisel clean --apply`\n")
        .unwrap();

    let d = fresh_dir("readme");
    fs::write(d.join("a.ts"), before).unwrap();
    let out = Command::new(bin_path())
        .args(["clean", "--root", d.to_str().unwrap(), "--apply", "a.ts"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let actual_after = fs::read_to_string(d.join("a.ts")).unwrap();
    assert_eq!(actual_after.trim(), expected_after.trim());
    let _ = fs::remove_dir_all(&d);
}
#[test]
fn git_scans_ignore_drivers_and_leave_the_index_untouched() {
    let dir = fresh_dir("git-read-only");
    run_git(&dir, &["init", "-q", "-b", "main"]);
    fs::write(dir.join(".gitattributes"), "a.ts -diff\nb.ts diff=probe\n").unwrap();
    for name in ["a.ts", "b.ts", "same.ts"] {
        fs::write(dir.join(name), "export const x = 1;\n").unwrap();
    }
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-qm", "initial"]);
    for name in ["a.ts", "b.ts"] {
        fs::write(dir.join(name), "// ==========\nexport const x = 1;\n").unwrap();
    }
    // Force a stat-cache miss without changing the tracked contents.
    fs::File::options()
        .write(true)
        .open(dir.join("same.ts"))
        .unwrap()
        .set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
        )
        .unwrap();
    run_git(
        &dir,
        &[
            "config",
            "diff.probe.textconv",
            "echo called > converted; cat",
        ],
    );
    run_git(
        &dir,
        &["config", "core.fsmonitor", "echo called > monitored; echo"],
    );
    let index = dir.join(".git/index");
    let original = fs::read(&index).unwrap();
    for args in [vec!["scan"], vec!["scan", "--base", "HEAD"]] {
        let out = Command::new(bin_path())
            .current_dir(&dir)
            .args(args)
            .args(["--format", "json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!dir.join("monitored").exists(), "ran fsmonitor");
        assert!(!dir.join("converted").exists(), "ran textconv");
        assert_eq!(report["safe_fixable"], 2, "{report}");
        assert_eq!(
            fs::read(&index).unwrap(),
            original,
            "scan rewrote the index"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

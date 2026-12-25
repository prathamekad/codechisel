use codechisel_core::{get_repo_conventions, model::ScanScope, scan_repo};
use std::{fs, path::PathBuf};

struct Repo(PathBuf);

impl Repo {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("codechisel-{label}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, file: &str, source: &str) {
        let path = self.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn excludes_test_paths_and_generic_directories() {
    let repo = Repo::new("util-paths");
    let py = "def load_data():\n    return 1\n";
    for path in [
        "test/utils.py",
        "tests/utils.py",
        "src/__tests__/utils.py",
        "spec/utils.py",
        "fixtures/utils.py",
        "test_utils.py",
        "utils/data_test.py",
        "lib/app.py",
        "scripts/app.py",
        "utils/__init__.py",
    ] {
        repo.write(path, py);
    }
    let ts = "export function loadData() { return 1; }\n";
    for path in [
        "utils/data.test.ts",
        "helpers/data.spec.tsx",
        "lib/route.ts",
        "utils/routes.ts",
        "utils/index.ts",
        "helpers/main.ts",
        "scripts/route.ts",
    ] {
        repo.write(path, ts);
    }
    repo.write(
        "lib/dateUtils.ts",
        "export function formatDate() { return 1; }\n",
    );
    repo.write("report.py", py);
    repo.write("report.ts", ts);
    let scope = ScanScope::Paths(vec!["report.py".into(), "report.ts".into()]);
    let report = scan_repo(&repo.0, &scope).unwrap();
    assert_eq!(report.files_scanned, 2);
    assert_eq!(report.diagnostics, 0, "{:?}", report.files);
    let profile = get_repo_conventions(&repo.0).unwrap();
    assert_eq!(
        profile.existing_utils.len(),
        1,
        "{:?}",
        profile.existing_utils
    );
    assert_eq!(profile.existing_utils[0].name, "formatDate");
}

#[test]
fn excludes_generic_entrypoint_lifecycle_and_http_names() {
    let repo = Repo::new("util-names");
    let source: String = [
        "main", "Init", "setup", "teardown", "run", "handler", "index", "render", "get", "POST",
        "Put", "patch", "delete", "HEAD", "options", "pOsT",
    ]
    .iter()
    .map(|name| format!("def {name}():\n    return 1\n"))
    .collect();
    repo.write("utils.py", &source);
    repo.write("app.py", &source);
    let report = scan_repo(&repo.0, &ScanScope::Paths(vec!["app.py".into()])).unwrap();
    assert_eq!(report.files_scanned, 1);
    assert_eq!(report.diagnostics, 0);
    assert!(
        get_repo_conventions(&repo.0)
            .unwrap()
            .existing_utils
            .is_empty()
    );
}

#[test]
fn utility_budget_is_independent_of_style_sample() {
    let repo = Repo::new("late-util");
    for n in 0..450 {
        repo.write(&format!("app/{n}.ts"), "export const x = 1;\n");
    }
    let source = "export function formatDate(d: Date) { return d.toISOString(); }\n";
    repo.write("utils/date.ts", source);
    repo.write("report.ts", source);

    let report = scan_repo(&repo.0, &ScanScope::Paths(vec!["report.ts".into()])).unwrap();
    assert!(report.files[0].findings.iter().any(|f| f.rule_id == "duplication/reinvented-util" && f.message.contains("formatDate")));
    let profile = get_repo_conventions(&repo.0).unwrap();
    assert_eq!(profile.files_sampled, 400);
    assert_eq!(profile.existing_utils.len(), 1);
    assert_eq!(profile.existing_utils[0].name, "formatDate");
}

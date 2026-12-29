use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

struct Session<'a> {
    root: &'a Path,
    runtime: TempDir,
}

impl<'a> Session<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            runtime: TempDir::new().unwrap(),
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cljember"));
        cmd.current_dir(self.root)
            .env("XDG_RUNTIME_DIR", self.runtime.path());
        cmd
    }

    fn run(&self, args: &[&str]) -> Value {
        let out = self
            .command()
            .args(args)
            .args(["--output", "json"])
            .output()
            .unwrap();
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        let expected = if report["Status"] == "OK" { 0 } else { 254 };
        assert_eq!(out.status.code(), Some(expected), "{report}");
        report
    }

    fn changed(&self, scope: &str) -> Value {
        self.run(&["test", "run-changed", "--no-lint", "--scope", scope])
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let _ = self.command().args(["repl", "stop-session"]).output();
    }
}

fn failures(report: &Value) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for result in report["TestResults"].as_array().unwrap() {
        if let Some(sources) = result["FailingTestSources"].as_array() {
            for source in sources {
                names.insert(format!(
                    "{}/{}",
                    result["Namespace"].as_str().unwrap(),
                    source["TestName"].as_str().unwrap()
                ));
            }
        }
    }
    names
}

fn compare(warm: &Session, pid: &Value, status: &str, expected: &[&str]) {
    let actual = warm.changed("affected");
    let fresh = Session::new(warm.root).changed("affected");
    assert_eq!(actual["Session"]["Pid"], *pid, "{actual}");
    assert_eq!(fresh["Session"]["ColdStarted"], true, "{fresh}");
    assert_eq!(fresh["Status"], status, "{fresh}");
    assert_eq!(
        failures(&fresh),
        expected.iter().map(|s| s.to_string()).collect(),
        "{fresh}"
    );
    assert_eq!(actual["Status"], fresh["Status"], "{actual}");
    assert_eq!(failures(&actual), failures(&fresh), "{actual}");
}

#[test]
#[ignore = "starts multiple Clojure JVMs"]
fn recover_after_partial_reload_and_remove_vars() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    let write = |path: &str, body: &str| fs::write(root.join(path), body).unwrap();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    write(
        "deps.edn",
        r#"{:paths ["src"] :aliases {:test {:extra-paths ["test"]}}}"#,
    );
    let core = "(ns demo.core)\n(defn value [] 2)\n(defn obsolete [] true)\n";
    let mid = "(ns demo.mid (:require [demo.core :as c]))\n(defn value [] (c/value))";
    let leaf_test = "(ns demo.leaf-test (:require [clojure.test :refer [deftest is]] [demo.leaf :as l]))\n(deftest result (is (= 2 (l/value))))\n";
    write("src/demo/core.clj", core);
    write("src/demo/mid.clj", mid);
    write(
        "src/demo/leaf.clj",
        "(ns demo.leaf (:require [demo.mid :as m]))\n(defn value [] (m/value))",
    );
    write(
        "test/demo/core_test.clj",
        "(ns demo.core-test (:require [clojure.test :refer [deftest is]] [demo.core :as c]))\n(deftest positive (is (pos? (c/value))))",
    );
    write(
        "test/demo/leaf_test.clj",
        &format!("{leaf_test}(deftest obsolete-test (is true))"),
    );
    for args in [
        &["init"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "Baseline",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    let warm = Session::new(root);
    let initial = warm.run(&["test", "run-namespaces", "--all"]);
    assert_eq!(initial["TotalTests"], 3, "{initial}");
    assert_eq!(initial["Status"], "OK");
    let pid = &initial["Session"]["Pid"];
    assert!(pid.is_number());
    let edited = core.replace("[] 2", "[] 1");
    write("src/demo/core.clj", &edited);
    let smart = warm.changed("smart");
    assert_eq!(smart["TotalPass"], 1, "{smart}");
    assert_eq!(
        smart["SkippedTestNamespaces"],
        json!(["demo.leaf-test"]),
        "{smart}"
    );
    write("src/demo/core.clj", core);
    assert_eq!(warm.changed("affected")["TotalPass"], 3);

    // The compiler installs value before a later form aborts the load.
    for (bad_form, replacement) in [
        ("(defn broken [] missing)", "(inc (c/value))"),
        ("(defn broken []", "(+ 2 (c/value))"),
    ] {
        write("src/demo/core.clj", &format!("{edited}{bad_form}"));
        assert_eq!(warm.changed("affected")["Status"], "COMPILE_ERROR");
        write("src/demo/mid.clj", &mid.replace("(c/value)", replacement));
        assert_eq!(warm.changed("affected")["Status"], "COMPILE_ERROR");
        write("src/demo/core.clj", core);
        compare(&warm, pid, "TEST_FAILED", &["demo.leaf-test/result"]);
    }

    write(
        "src/demo/mid.clj",
        &mid.replace("(c/value)", "(inc (c/value))"),
    );
    write("src/demo/core.clj", "(ns demo.core)\n(defn value [] 1)");
    write("test/demo/leaf_test.clj", leaf_test);
    compare(&warm, pid, "OK", &[]);
    let probe = warm.run(&["repl", "eval-code", "--code", "(mapv #(boolean (resolve %)) '[demo.core/obsolete demo.leaf-test/obsolete-test demo.core/broken])"]);
    assert_eq!(probe["Values"], json!(["[false false false]"]), "{probe}");
}

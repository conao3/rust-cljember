use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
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

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cljember"));
        cmd.env("XDG_RUNTIME_DIR", self.runtime.path())
            .args(args)
            .arg("--project-dir")
            .arg(self.root);
        cmd
    }

    fn run(&self, args: &[&str], status: &str) -> Value {
        let out = self.command(args).output().unwrap();
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        assert_eq!(report["Status"], status, "{report}");
        assert_eq!(
            out.status.code(),
            Some(if status == "OK" { 0 } else { 254 }),
            "{report}"
        );
        report
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let _ = self.command(&["repl", "stop-session"]).output();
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

#[test]
#[ignore = "starts multiple managed Clojure JVMs"]
fn affected_matches_clean_sessions_after_failed_reloads_and_var_removal() {
    // Outside Git the warm session must detect changes from its own sync state.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join("test")).unwrap();
    let write = |path: &str, body: &str| fs::write(root.join(path), body).unwrap();
    write(
        "deps.edn",
        r#"{:paths ["src"] :aliases {:test {:extra-paths ["test"]}}}"#,
    );
    let core = |value: i32, tail: &str| {
        write(
            "src/core.clj",
            &format!("(ns core)\n(defn v [] {value})\n{tail}\n"),
        )
    };
    let gone = "(defn gone [] true)";
    core(1, gone);
    write(
        "src/mid.clj",
        "(ns mid (:require [core :as c])) (defn v [] (c/v))",
    );
    write(
        "src/leaf.clj",
        "(ns leaf (:require [mid :as m])) (defn v [] (m/v))",
    );
    write(
        "test/core_test.clj",
        "(ns core-test (:require [core :as c] [clojure.test :refer :all])) (deftest positive (is (pos? (c/v))))",
    );
    let leaf_tests = |body: &str| {
        write(
            "test/leaf_test.clj",
            &format!("(ns leaf-test (:require [leaf :as l] [clojure.test :refer :all]))\n{body}\n"),
        )
    };
    leaf_tests("(deftest original (is (= 1 (l/v))))\n(deftest obsolete (is (< (l/v) 4)))");
    let warm = Session::new(root);
    let baseline = warm.run(&["test", "run-namespaces", "--all"], "OK");
    let pid = baseline["Session"]["Pid"].as_u64().unwrap();
    let changed = |scope: &str, status: &str| {
        let report = warm.run(
            &["test", "run-changed", "--no-lint", "--scope", scope],
            status,
        );
        assert_eq!(report["Session"]["Pid"], pid);
        report
    };
    core(2, gone);
    assert_eq!(changed("smart", "OK")["TotalTests"], 1);
    core(2, "(defn broken []");
    changed("affected", "COMPILE_ERROR");
    core(99, "(defn broken [] (missing))");
    changed("affected", "COMPILE_ERROR");
    write(
        "src/mid.clj",
        "(ns mid (:require [core :as c])) (defn v [] (inc (c/v)))",
    );
    changed("affected", "COMPILE_ERROR");
    // Restore exactly the last synced bytes after the failed load has redefined v.
    core(2, gone);
    let compare = |status: &str, expected: &[&str]| {
        let actual = changed("affected", status);
        let clean = Session::new(root).run(
            &[
                "test",
                "run-changed",
                "--no-lint",
                "--scope",
                "affected",
                "--paths",
                "src,test",
            ],
            status,
        );
        assert_ne!(clean["Session"]["Pid"], pid);
        assert_eq!(actual["TotalTests"], clean["TotalTests"], "{actual}");
        assert_eq!(failures(&actual), failures(&clean));
        assert_eq!(
            failures(&actual),
            expected.iter().map(|s| s.to_string()).collect()
        );
    };
    compare("TEST_FAILED", &["leaf-test/original"]);
    core(2, "");
    leaf_tests(
        "(deftest current (is (= 3 (l/v))) (is (nil? (ns-resolve 'core 'gone))) (is (nil? (ns-resolve 'leaf-test 'obsolete))))",
    );
    compare("OK", &[]);
}

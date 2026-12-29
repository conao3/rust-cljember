//! Differential checks against a fresh clojure.test process at every valid edit.

use std::collections::BTreeSet;
use std::fs;
use std::process::Command;

use cljember::code_intel::failing_test_names;
use serde_json::Value;
use tempfile::TempDir;

const CORE: &str = "src/demo/core.clj";
const MID: &str = "src/demo/mid.clj";
const TEST: &str = "test/demo/leaf_test.clj";
const ORIGINAL: &str = "(ns demo.core) (defn old [] 1) (defn value [] (old))";
const MIDDLE: &str = "(ns demo.mid (:require [demo.core :as c])) (defn value [] (c/value))";
const ALL: &[&str] = &["test", "run-namespaces", "--all"];
const AFFECTED: &[&str] = &[
    "test",
    "run-changed",
    "--scope",
    "affected",
    "--no-lint",
    "--no-fail-fast",
];

struct Workspace {
    project: TempDir,
    runtime: TempDir,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = self.cli().args(["repl", "stop-session"]).output();
    }
}

impl Workspace {
    fn new() -> Self {
        let w = Self {
            project: TempDir::new().unwrap(),
            runtime: TempDir::new().unwrap(),
        };
        // Initialize the user manifest before the daemon hashes it at startup.
        let config = w.runtime.path().join("config");
        fs::create_dir(&config).unwrap();
        fs::write(config.join("deps.edn"), "{}").unwrap();
        for dir in ["src/demo", "test/demo"] {
            fs::create_dir_all(w.project.path().join(dir)).unwrap();
        }
        w.write(
            "deps.edn",
            r#"{:paths ["src" "test"] :deps {org.clojure/clojure {:mvn/version "1.12.0"}}}"#,
        );
        w.write(CORE, ORIGINAL);
        w.write(MID, MIDDLE);
        w.write(
            "src/demo/leaf.clj",
            "(ns demo.leaf (:require [demo.mid :as m])) (defn value [] (m/value))",
        );
        for ns in ["core", "mid", "leaf"] {
            w.write(
                &format!("test/demo/{ns}_test.clj"),
                &format!(
                "(ns demo.{ns}-test (:require [clojure.test :refer [deftest is]] [demo.{ns} :as s]))
                 (deftest original (is (= 1 (s/value))))"),
            );
        }
        w.git(&["init", "-q"]);
        w.git(&["add", "src", "test", "deps.edn"]);
        w.git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Baseline",
        ]);
        w
    }

    fn git(&self, args: &[&str]) {
        assert!(
            Command::new("git")
                .current_dir(self.project.path())
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }

    fn write(&self, path: &str, content: &str) {
        fs::write(self.project.path().join(path), content).unwrap();
    }

    fn command(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        // Concurrent first launches must not race to initialize the same user deps.edn.
        c.current_dir(self.project.path())
            .env("CLJ_CONFIG", self.runtime.path().join("config"));
        c
    }

    fn cli(&self) -> Command {
        let mut c = self.command(env!("CARGO_BIN_EXE_cljember"));
        c.env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("CLJEMBER_FAST_BOOT", "1");
        c
    }

    fn run(&self, args: &[&str]) -> Value {
        let out = self.cli().args(args).output().unwrap();
        let j: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?}: {out:?}"));
        assert_eq!(
            out.status.code(),
            Some(if j["Status"] == "OK" { 0 } else { 254 }),
            "{args:?}: {j}"
        );
        j
    }

    fn compare(&self) {
        // The fixture has one assertion per test. Qualify names since different suites
        // deliberately use the same test name.
        let out = self.command("clojure")
            .args(["-J-XX:TieredStopAtLevel=1", "-M", "-e", r#"
            (require '[clojure.test :as t] 'demo.core-test 'demo.mid-test 'demo.leaf-test)
            (let [report t/report
                  failures (atom #{})
                  result (with-redefs [t/report
                          (fn [event]
                            (when (#{:fail :error} (:type event))
                              (swap! failures conj (str (symbol (first t/*testing-vars*)))))
                            (report event))]
                           (t/run-tests 'demo.core-test 'demo.mid-test 'demo.leaf-test))]
              (println "RESULT" (:test result) (+ (:fail result) (:error result)) (apply str (interpose " " @failures))))"#])
            .output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let mut fields = stdout.lines().last().unwrap().split_whitespace();
        assert_eq!(fields.next(), Some("RESULT"), "{stdout}");
        let count = fields.next().unwrap().parse::<u64>().unwrap();
        let failed = fields.next().unwrap().parse::<usize>().unwrap();
        let expected: BTreeSet<_> = fields.map(str::to_owned).collect();
        assert_eq!(failed, expected.len(), "{stdout}");
        assert!(count >= 3);
        for args in [AFFECTED, ALL] {
            let j = self.run(args);
            assert_eq!(
                j["Status"],
                if failed == 0 { "OK" } else { "TEST_FAILED" },
                "{args:?}: {j} vs {stdout}"
            );
            assert_eq!(j["TotalTests"], count, "{args:?}: {j}");
            let mut actual = BTreeSet::new();
            for r in j["TestResults"].as_array().unwrap() {
                let ns = r["Namespace"].as_str().unwrap();
                for name in failing_test_names(r["Output"].as_str().unwrap()) {
                    actual.insert(format!("{ns}/{name}"));
                }
            }
            assert_eq!(actual, expected, "{args:?}: {j}");
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Edit {
    Break(bool),
    ChangeOther,
    Repair,
    RenameTest,
    Protocol,
    ChangeProtocol,
    Multi,
    Restore,
}

fn exercise(first: usize) {
    use Edit::*;
    let w = Workspace::new();
    // Mixed radix enumeration covers both broken files, both error kinds, three
    // repairs, and six tails. A shard keeps one daemon alive across restores.
    for seed in (first..72).step_by(2) {
        let core = seed % 2 == 0;
        let syntax = seed / 2 % 2 == 0;
        let repair = seed / 4 % 3;
        let mut edits = vec![Break(syntax), ChangeOther, Repair];
        edits.extend_from_slice(match seed / 12 {
            0 => &[],
            1 if repair == 0 => &[Multi],
            1 => &[Restore],
            2 => &[RenameTest, Restore],
            3 => &[Protocol, Restore],
            4 => &[Multi, Restore],
            _ => &[Protocol, ChangeProtocol],
        });
        eprintln!("seed={seed} core={core} repair={repair} edits={edits:?}");
        w.git(&["restore", "src", "test"]);
        let baseline = w.run(ALL);
        assert!(baseline["Session"]["Pid"].is_u64(), "{baseline}");
        assert_eq!(baseline["TotalPass"], 3, "{baseline}");
        for edit in edits {
            match edit {
                Break(reader) => {
                    let (path, src) = if core {
                        (CORE, ORIGINAL)
                    } else {
                        (MID, MIDDLE)
                    };
                    let error = if reader {
                        "(def broken"
                    } else {
                        "(def broken missing)"
                    };
                    w.write(path, &format!("{src} (defn value [] 99) {error}"));
                }
                ChangeOther if core => w.write(MID, &format!("{MIDDLE} (defn extra [] 0)")),
                ChangeOther => w.write(CORE, "(ns demo.core) (defn value [] 42)"),
                Repair => {
                    if !core {
                        w.git(&["restore", MID]);
                    }
                    w.write(
                        CORE,
                        match repair {
                            0 => ORIGINAL,
                            1 => "(ns demo.core) (defn renamed [] 2) (defn value [] (renamed))",
                            _ => {
                                "(ns demo.core) (defn value [] (if (resolve 'demo.core/old) 99 1))"
                            }
                        },
                    );
                }
                RenameTest => {
                    w.write(TEST, "(ns demo.leaf-test (:require [clojure.test :refer [deftest is]] [demo.leaf :as s]))
                                   (deftest renamed (is (= 2 (s/value))))");
                    // Keep core in the Git diff so affected must cover every test.
                    let src = fs::read_to_string(w.project.path().join(CORE)).unwrap();
                    w.write(CORE, &format!("{src}\n"));
                }
                Protocol => w.write(
                    CORE,
                    "(ns demo.core) (defprotocol P (read-it [x]))
                    (defrecord Box [v] P (read-it [_] v)) (defn value [] (read-it (->Box 1)))",
                ),
                ChangeProtocol => w.write(
                    CORE,
                    "(ns demo.core) (defprotocol P (read-it [x y]))
                    (defrecord Box [v offset] P (read-it [_ y] (+ v offset y)))
                    (defn value [] (read-it (->Box 1 1) 0))",
                ),
                Multi => w.write(
                    CORE,
                    "(ns demo.core) (defmulti pick identity)
                    (defmethod pick :x [_] 2) (defn value [] (pick :x))",
                ),
                Restore => w.git(&["restore", "src", "test"]),
            }
            if matches!(edit, Break(_) | ChangeOther) {
                for args in [AFFECTED, &["repl", "eval-code", "--code", "1"]] {
                    let j = w.run(args);
                    assert_eq!(j["Session"]["Pid"], baseline["Session"]["Pid"], "{j}");
                    assert_eq!(j["Status"], "COMPILE_ERROR", "{args:?}: {j}");
                }
            } else {
                w.compare();
            }
        }
    }
}

#[test]
#[ignore = "starts fresh reference JVMs"]
fn recover_core() {
    exercise(0);
}

#[test]
#[ignore = "starts fresh reference JVMs"]
fn recover_mid() {
    exercise(1);
}

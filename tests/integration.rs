use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use cljember::bencode::{Value, decode_from_reader};
use cljember::code_intel::{
    analyze_source, failing_test_names, failing_test_snippets, find_refs, outline_namespace,
    show_defs,
};
use cljember::daemon::{
    TreeSyncDiff, diff_workspace_hashes, is_pid_alive, parse_port_from_log,
    should_recycle_on_tree_change,
};
use cljember::deps_edn::{build_nrepl_spawn_args, resolve_project_config};
use cljember::ns_graph::{diff_defs, parse_clojure_file};
use cljember::planner::{PlanError, plan_reload};
use cljember::runner::partition_direct_tests;
use tempfile::TempDir;

#[test]
fn bencode_roundtrip() {
    let mut dict = BTreeMap::new();
    dict.insert("op".to_string(), Value::str_val("eval"));
    dict.insert("code".to_string(), Value::str_val("(+ 1 2)"));
    dict.insert("n".to_string(), Value::Int(-42));
    dict.insert(
        "status".to_string(),
        Value::List(vec![Value::str_val("done")]),
    );
    let val = Value::Dict(dict);
    let mut encoded = Vec::new();
    val.encode(&mut encoded);
    let mut cur = Cursor::new(encoded);
    let decoded = decode_from_reader(&mut cur).unwrap();
    assert_eq!(decoded, val);
}

#[test]
fn planner_multi_hop_reverse_closure_and_topo_order() {
    let all: BTreeSet<String> = ["a", "b", "b-test", "unrelated", "unrelated-test"]
        .into_iter()
        .map(String::from)
        .collect();
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    deps.insert("b".to_string(), ["a".to_string()].into_iter().collect());
    deps.insert(
        "b-test".to_string(),
        ["b".to_string()].into_iter().collect(),
    );
    deps.insert(
        "unrelated-test".to_string(),
        ["unrelated".to_string()].into_iter().collect(),
    );
    let tests: BTreeSet<String> = ["b-test", "unrelated-test"]
        .into_iter()
        .map(String::from)
        .collect();
    let changed: BTreeSet<String> = ["a".to_string()].into_iter().collect();

    let plan = plan_reload(&all, &deps, &tests, &changed).unwrap();
    assert_eq!(plan.affected_tests, vec!["b-test".to_string()]);
    assert_eq!(
        plan.reload_order,
        vec!["a".to_string(), "b".to_string(), "b-test".to_string()]
    );
}

#[test]
fn planner_detects_cycles() {
    let all: BTreeSet<String> = ["x", "y"].into_iter().map(String::from).collect();
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    deps.insert("x".to_string(), ["y".to_string()].into_iter().collect());
    deps.insert("y".to_string(), ["x".to_string()].into_iter().collect());
    let changed: BTreeSet<String> = ["x".to_string()].into_iter().collect();
    let err = plan_reload(&all, &deps, &BTreeSet::new(), &changed).unwrap_err();
    assert!(matches!(err, PlanError::CycleDetected { .. }));
}

#[test]
fn ns_graph_prunes_cljs_reader_conditionals_and_parses_prefix_lists() {
    let src = r#"
(ns malli.clj-kondo
  #?(:cljs (:require-macros [malli.clj-kondo]))
  (:require [fipp.edn :as fipp]
            [clojure.tools [cli :as cli] [reader :as r]]
            #?(:clj [clojure.java.io :as io]
               :cljs [cljs.analyzer :as ana])))

(defprotocol Descriptor (-accept [this children options]))
(defn linter-config [xs] xs)
"#;
    let info = parse_clojure_file(Path::new("src/malli/clj_kondo.cljc"), src)
        .unwrap()
        .unwrap();
    assert_eq!(info.ns_name, "malli.clj-kondo");
    assert!(!info.requires.contains("malli.clj-kondo"));
    assert!(!info.requires.contains("cljs.analyzer"));
    assert!(info.requires.contains("clojure.java.io"));
    assert!(info.requires.contains("clojure.tools.cli"));
    assert!(info.requires.contains("clojure.tools.reader"));
    assert!(info.requires.contains("fipp.edn"));
    assert!(!info.has_tests);

    // Editing defn without touching defprotocol should NOT flag protocol_or_type_changed
    let src2 = src.replace(
        "(defn linter-config [xs] xs)",
        "(defn linter-config [xs] (vec xs))",
    );
    let info2 = parse_clojure_file(Path::new("src/malli/clj_kondo.cljc"), &src2)
        .unwrap()
        .unwrap();
    let diff = diff_defs(&info.defs, &info2.defs);
    assert!(!diff.protocol_or_type_changed);
    assert!(diff.unmap_syms.is_empty());

    // Deleting a defn should schedule ns-unmap
    let src3 = src.replace("(defn linter-config [xs] xs)", "");
    let info3 = parse_clojure_file(Path::new("src/malli/clj_kondo.cljc"), &src3)
        .unwrap()
        .unwrap();
    let diff3 = diff_defs(&info.defs, &info3.defs);
    assert_eq!(diff3.unmap_syms, vec!["linter-config".to_string()]);

    // Metadata on ns symbol (`^:no-doc`, `^{:deprecated true}`) must be stripped from ns_name
    let meta_src = r#"
(ns ^:no-doc malli.dev.cljs-kondo-preload
  (:require [malli.core :as m]))
(defn ^:private helper [] :ok)
"#;
    let meta_info =
        parse_clojure_file(Path::new("src/malli/dev/cljs_kondo_preload.cljc"), meta_src)
            .unwrap()
            .unwrap();
    assert_eq!(meta_info.ns_name, "malli.dev.cljs-kondo-preload");
    assert!(meta_info.defs.contains_key("helper"));

    let meta_map_src = "(ns ^{:deprecated true} malli.instrument.cljs (:require [malli.core]))";
    let meta_map_info =
        parse_clojure_file(Path::new("src/malli/instrument/cljs.clj"), meta_map_src)
            .unwrap()
            .unwrap();
    assert_eq!(meta_map_info.ns_name, "malli.instrument.cljs");
}

#[test]
fn deps_edn_alias_selection_handles_real_repo_shapes() {
    // 1. babashka/fs shape: no :test alias, only :test-runner with :main-opts + :clj-1.12
    let td = TempDir::new().unwrap();
    fs::write(
        td.path().join("deps.edn"),
        r#"{:deps {}
            :aliases {:clj-1.11 {:extra-deps {org.clojure/clojure {:mvn/version "1.11.4"}}}
                      :clj-1.12 {:extra-deps {org.clojure/clojure {:mvn/version "1.12.6"}}}
                      :test-runner {:extra-paths ["test"]
                                    :extra-deps {nubank/matcher-combinators {:mvn/version "3.11.0"}}
                                    :main-opts ["-m" "cognitect.test-runner"]}
                      :cljs-test {:extra-paths ["test"]
                                  :extra-deps {olical/cljs-test-runner {:mvn/version "3.8.1"}}}}}"#,
    )
    .unwrap();
    let cfg = resolve_project_config(td.path(), &[], &[]).unwrap();
    assert_eq!(cfg.aliases, vec!["clj-1.12", "test-runner"]);
    assert!(cfg.active_paths.contains(&"test".to_string()));
    let spawn = build_nrepl_spawn_args(&cfg.aliases);
    assert_eq!(
        spawn.last().unwrap(),
        "-M:clj-1.12:test-runner:__cljember_nrepl"
    );

    // 2. edamame shape: :test (1.10.3) and :dev (1.10.0) -> must NOT merge :dev!
    let td2 = TempDir::new().unwrap();
    fs::write(
        td2.path().join("deps.edn"),
        r#"{:paths ["src"]
            :deps {org.clojure/tools.reader {:mvn/version "1.5.2"}}
            :aliases {:test {:extra-paths ["test"]
                             :extra-deps {org.clojure/clojure {:mvn/version "1.10.3"}}}
                      :dev {:extra-deps {org.clojure/clojure {:mvn/version "1.10.0"}}}
                      :cljd {:extra-paths ["test"]
                             :extra-deps {tensegritics/clojuredart {:git/url "x" :git/sha "y"}}}}}"#,
    )
    .unwrap();
    let cfg2 = resolve_project_config(td2.path(), &[], &[]).unwrap();
    assert_eq!(cfg2.aliases, vec!["test"]);
}

#[test]
fn cli_help_version_and_syntax_exit_252() {
    let bin = env!("CARGO_BIN_EXE_cljember");
    let ver = Command::new(bin).arg("--version").output().unwrap();
    assert!(ver.status.success());

    let bad = Command::new(bin)
        .args(["test", "run-changed", "--unknown-flag"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(252));

    let init = Command::new(bin)
        .args([
            "agent",
            "init-config",
            "--target",
            "claude",
            "--output",
            "table",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());
    let stdout = String::from_utf8_lossy(&init.stdout);
    assert!(stdout.contains("cljember test run-changed --output table"));
    assert!(stdout.contains("cljember repl eval-code"));
    assert!(stdout.contains("cljember code outline"));
    assert!(stdout.contains("cljember code show-def"));
    assert!(stdout.contains("cljember code find-refs"));
    assert!(stdout.contains("cljember test run-changed --scope direct"));
    assert!(stdout.contains("SessionStart"));
    assert!(stdout.contains("cljember repl warm-up --context"));

    let init_json = Command::new(bin)
        .args(["agent", "init-config", "--target", "claude"])
        .output()
        .unwrap();
    let j: serde_json::Value = serde_json::from_slice(&init_json.stdout).unwrap();
    assert_eq!(
        j["SessionStartHook"]["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        "cljember repl warm-up --context"
    );
    let codex = Command::new(bin)
        .args(["agent", "init-config", "--target", "codex"])
        .output()
        .unwrap();
    let jc: serde_json::Value = serde_json::from_slice(&codex.stdout).unwrap();
    assert!(jc.get("SessionStartHook").is_none());

    let help = Command::new(bin)
        .args(["repl", "warm-up", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("--quiet") && help_out.contains("--wait"));
    assert!(help_out.contains("--context") && help_out.contains("--max-chars"));
}

#[test]
fn spawn_args_default_to_full_jit_with_fast_boot_opt_in() {
    let spawn = build_nrepl_spawn_args(&["test".to_string()]);
    if std::env::var("CLJEMBER_FAST_BOOT").as_deref() == Ok("1") {
        assert_eq!(spawn[0], "-J-XX:TieredStopAtLevel=1");
        assert_eq!(spawn[1], "-Sdeps");
    } else {
        assert!(!spawn.iter().any(|a| a.contains("TieredStopAtLevel")));
        assert_eq!(spawn[0], "-Sdeps");
    }
    assert_eq!(spawn.last().unwrap(), "-M:test:__cljember_nrepl");
}

#[test]
fn daemon_log_port_parsing() {
    assert_eq!(
        parse_port_from_log("WARNING: x\nnREPL server started on port 45123 on host 127.0.0.1\n"),
        Some(45123)
    );
    assert_eq!(
        parse_port_from_log("CLJEMBER_NREPL_PORT=4000\n"),
        Some(4000)
    );
    assert_eq!(parse_port_from_log("Downloading: nrepl/nrepl\n"), None);
    assert_eq!(
        parse_port_from_log("nREPL server started on port 0\n"),
        None
    );
}

#[test]
fn direct_tests_partition_preserves_order() {
    let affected: Vec<String> = [
        "a.core-test",
        "a.mid-test",
        "a.util-tests",
        "a.changed",
        "b.x-test",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let changed: BTreeSet<String> = ["a.core", "a.util", "a.changed"]
        .into_iter()
        .map(String::from)
        .collect();
    let (direct, indirect) = partition_direct_tests(&affected, &changed);
    assert_eq!(direct, vec!["a.core-test", "a.util-tests", "a.changed"]);
    assert_eq!(indirect, vec!["a.mid-test", "b.x-test"]);
}

#[test]
fn end_to_end_live_clojure_warm_nrepl_and_selective_tests() {
    // Skip gracefully inside network-isolated Nix sandbox where `clojure` cannot fetch Maven deps
    if std::env::var_os("NIX_BUILD_TOP").is_some() {
        return;
    }
    if Command::new("clojure").arg("--version").output().is_err() {
        return;
    }

    let bin = env!("CARGO_BIN_EXE_cljember");
    let td = TempDir::new().unwrap();
    let root = td.path();
    let runtime = TempDir::new().unwrap();

    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();

    // Intentionally put :main-opts on :test-runner to verify trailing :__cljember_nrepl override!
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"]
            :deps {org.clojure/clojure {:mvn/version "1.12.0"}}
            :aliases {:test-runner {:extra-paths ["test"]
                                    :main-opts ["-e" "(System/exit 99)"]}}}"#,
    )
    .unwrap();

    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 1))\n(defn ghost-fn [] :still-here)\n",
    )
    .unwrap();
    fs::write(
        root.join("src/demo/mid.clj"),
        "(ns demo.mid (:require [demo.core :as c]))\n(defn double-inc [x] (* 2 (c/inc-val x)))\n",
    )
    .unwrap();
    // Unloaded optional namespace (with metadata and missing optional dep like cljs.analyzer)
    // must NOT crash reload when demo.core changes.
    fs::write(
        root.join("src/demo/cljs_helper.cljc"),
        "(ns ^:no-doc demo.cljs-helper (:require [demo.core :as c] [nonexistent.cljs.analyzer]))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/mid_test.clj"),
        "(ns demo.mid-test (:require [clojure.test :refer [deftest is]] [demo.mid :as m]))\n(deftest double-inc-test (is (= 6 (m/double-inc 2))) (is (not (.contains (pr-str (range 50)) \"...\"))))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/unrelated_test.clj"),
        "(ns demo.unrelated-test (:require [clojure.test :refer [deftest is]]))\n(deftest always-fails-if-run (is (= 1 2)))\n",
    )
    .unwrap();

    // Initialize git repo
    assert!(
        Command::new("git")
            .args(["init", "-q", "-b", "master"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "user.name", "test"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["add", "-A"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-q", "--no-verify", "-m", "init"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );

    // Edit demo.core (leaves demo.unrelated-test untouched — it would fail if erroneously selected!)
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 1))\n",
    )
    .unwrap();

    // 1st call: cold-starts managed nREPL, reloads demo.core -> demo.mid -> demo.mid-test, passes!
    let out1 = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "test",
            "run-changed",
            "--project-dir",
            root.to_str().unwrap(),
            "--no-lint",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    let s1 = String::from_utf8_lossy(&out1.stdout);
    let e1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        out1.status.success(),
        "1st run failed:\nstdout={s1}\nstderr={e1}"
    );
    let j1: serde_json::Value = serde_json::from_str(&s1).unwrap();
    assert_eq!(j1["Status"], "OK");
    assert_eq!(j1["Session"]["ColdStarted"], true);
    assert_eq!(
        j1["ReloadedNamespaces"],
        serde_json::json!(["demo.core", "demo.cljs-helper", "demo.mid", "demo.mid-test"])
    );
    assert_eq!(
        j1["AffectedTestNamespaces"],
        serde_json::json!(["demo.mid-test"])
    );
    // Managed daemon must NOT pollute repo with .nrepl-port
    assert!(!root.join(".nrepl-port").exists());

    // 2nd call: break demo.core -> warm nREPL (0 cold starts!), exit 254, TEST_FAILED!
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 99))\n",
    )
    .unwrap();
    let out2 = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "test",
            "run-changed",
            "--project-dir",
            root.to_str().unwrap(),
            "--no-lint",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(254));
    let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(j2["Status"], "TEST_FAILED");
    assert_eq!(j2["Session"]["ColdStarted"], false);

    // 3rd call: warm eval-code supports sequential top-level forms (require alias then call!)
    let out3 = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--code",
            "(require '[demo.core :as dc] :reload) (dc/inc-val 41)",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert!(out3.status.success());
    let j3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_eq!(j3["Status"], "OK");
    assert_eq!(j3["Values"], serde_json::json!(["140"]));
    assert_eq!(j3["Session"]["ColdStarted"], false);

    // Stop managed daemon cleanly
    let stop = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "stop-session",
            "--project-dir",
            root.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(stop.status.success());
    let jstop: serde_json::Value = serde_json::from_slice(&stop.stdout).unwrap();
    assert_eq!(jstop["Stopped"], true);
}

fn git(root: &Path, args: &[&str]) {
    assert!(
        Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn end_to_end_live_warm_up_attach_and_direct_first_tests() {
    if std::env::var_os("NIX_BUILD_TOP").is_some() {
        return;
    }
    if Command::new("clojure").arg("--version").output().is_err() {
        return;
    }

    let bin = env!("CARGO_BIN_EXE_cljember");
    let td = TempDir::new().unwrap();
    let root = td.path();
    let runtime = TempDir::new().unwrap();
    let pdir = root.to_str().unwrap();
    let run = |args: &[&str]| {
        Command::new(bin)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(args)
            .output()
            .unwrap()
    };

    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"]
            :deps {org.clojure/clojure {:mvn/version "1.12.0"}}
            :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 1))\n",
    )
    .unwrap();
    fs::write(
        root.join("src/demo/mid.clj"),
        "(ns demo.mid (:require [demo.core :as c]))\n(defn double-inc [x] (* 2 (c/inc-val x)))\n",
    )
    .unwrap();
    fs::write(
        root.join("src/demo/mid2.clj"),
        "(ns demo.mid2 (:require [demo.core :as c]))\n(defn triple-inc [x] (* 3 (c/inc-val x)))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/core_test.clj"),
        "(ns demo.core-test (:require [clojure.test :refer [deftest is]] [demo.core :as c]))\n(deftest inc-val-test (is (= 3 (c/inc-val 2))))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/mid_test.clj"),
        "(ns demo.mid-test (:require [clojure.test :refer [deftest is]] [demo.mid :as m]))\n(deftest double-inc-test (Thread/sleep 300) (is (= 6 (m/double-inc 2))))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/mid2_test.clj"),
        "(ns demo.mid2-test (:require [clojure.test :refer [deftest is]] [demo.mid2 :as m]))\n(deftest triple-inc-test (Thread/sleep 300) (is (= 9 (m/triple-inc 2))))\n",
    )
    .unwrap();
    git(root, &["init", "-q", "-b", "master"]);
    git(root, &["config", "user.name", "test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "--no-verify", "-m", "init"]);

    // 1. Non-blocking warm-up: spawns the detached JVM and returns while it is still booting.
    let wu = run(&["repl", "warm-up", "--project-dir", pdir]);
    assert!(
        wu.status.success(),
        "warm-up failed: {}",
        String::from_utf8_lossy(&wu.stderr)
    );
    let jwu: serde_json::Value = serde_json::from_slice(&wu.stdout).unwrap();
    assert_eq!(jwu["Status"], "OK");
    assert_eq!(jwu["Action"], "spawned");
    assert_eq!(jwu["Port"], 0);
    let pid = jwu["Pid"].as_u64().unwrap();
    eprintln!("warm-up spawn returned in {} ms", jwu["ElapsedMs"]);
    assert!(jwu["ElapsedMs"].as_u64().unwrap() < 2000);

    // 2. A second warm-up while booting must not spawn another JVM; --quiet prints nothing.
    let wu2 = run(&["repl", "warm-up", "--project-dir", pdir]);
    let jwu2: serde_json::Value = serde_json::from_slice(&wu2.stdout).unwrap();
    assert_eq!(jwu2["Action"], "booting");
    assert_eq!(jwu2["Pid"].as_u64().unwrap(), pid);
    let wuq = run(&["repl", "warm-up", "--quiet", "--project-dir", pdir]);
    assert!(wuq.status.success());
    assert!(wuq.stdout.is_empty());

    // 3. run-changed immediately attaches to the SAME booting JVM; direct test runs first,
    //    the two indirect tests run in parallel.
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 1)) ; edited\n",
    )
    .unwrap();
    let out = run(&["test", "run-changed", "--project-dir", pdir, "--no-lint"]);
    let so = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "run-changed failed:\n{so}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let j: serde_json::Value = serde_json::from_str(&so).unwrap();
    assert_eq!(j["Status"], "OK");
    assert_eq!(j["Session"]["Pid"].as_u64().unwrap(), pid);
    assert_eq!(
        j["DirectTestNamespaces"],
        serde_json::json!(["demo.core-test"])
    );
    let ran: Vec<&str> = j["TestResults"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["Namespace"].as_str().unwrap())
        .collect();
    assert_eq!(ran.len(), 3);
    assert_eq!(ran[0], "demo.core-test");
    let mut rest = ran[1..].to_vec();
    rest.sort();
    assert_eq!(rest, vec!["demo.mid-test", "demo.mid2-test"]);
    assert_eq!(j["TotalTests"], 3);
    // Parallel runs bind an isolated *test-out* per namespace.
    assert_eq!(j["Warnings"], serde_json::json!([]));
    for r in j["TestResults"].as_array().unwrap() {
        let output = r["Output"].as_str().unwrap();
        match r["Namespace"].as_str().unwrap() {
            "demo.mid-test" => assert!(
                output.contains("Testing demo.mid-test") && !output.contains("demo.mid2-test"),
                "{output}"
            ),
            "demo.mid2-test" => assert!(
                output.contains("Testing demo.mid2-test") && !output.contains("demo.mid-test"),
                "{output}"
            ),
            _ => {}
        }
    }
    assert_eq!(j["TotalPass"], 3);

    // 4. warm-up on a ready daemon reuses it.
    let wu3 = run(&["repl", "warm-up", "--project-dir", pdir]);
    let jwu3: serde_json::Value = serde_json::from_slice(&wu3.stdout).unwrap();
    assert_eq!(jwu3["Action"], "reused");
    assert_eq!(jwu3["Pid"].as_u64().unwrap(), pid);
    assert!(jwu3["Port"].as_u64().unwrap() > 0);

    // 5. --scope direct runs only the direct test namespace.
    let outd = run(&[
        "test",
        "run-changed",
        "--project-dir",
        pdir,
        "--no-lint",
        "--scope",
        "direct",
    ]);
    assert!(outd.status.success());
    let jd: serde_json::Value = serde_json::from_slice(&outd.stdout).unwrap();
    assert_eq!(jd["Session"]["Pid"].as_u64().unwrap(), pid);
    assert_eq!(jd["TestResults"].as_array().unwrap().len(), 1);
    assert_eq!(jd["TestResults"][0]["Namespace"], "demo.core-test");
    assert_eq!(
        jd["SkippedTestNamespaces"].as_array().unwrap().len(),
        2,
        "{jd}"
    );

    // 6. Broken change: fail-fast stops after the failing direct test.
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 99))\n",
    )
    .unwrap();
    let outf = run(&["test", "run-changed", "--project-dir", pdir, "--no-lint"]);
    assert_eq!(outf.status.code(), Some(254));
    let jf: serde_json::Value = serde_json::from_slice(&outf.stdout).unwrap();
    assert_eq!(jf["Status"], "TEST_FAILED");
    assert_eq!(jf["TestResults"].as_array().unwrap().len(), 1);
    assert_eq!(jf["TestResults"][0]["Namespace"], "demo.core-test");
    assert_eq!(jf["SkippedTestNamespaces"].as_array().unwrap().len(), 2);

    // 7. --no-fail-fast runs everything (genuine parallel failures are confirmed serially).
    let outn = run(&[
        "test",
        "run-changed",
        "--project-dir",
        pdir,
        "--no-lint",
        "--no-fail-fast",
    ]);
    assert_eq!(outn.status.code(), Some(254));
    let jn: serde_json::Value = serde_json::from_slice(&outn.stdout).unwrap();
    let results = jn["TestResults"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["Namespace"], "demo.core-test");
    for r in results {
        assert_eq!(r["Status"], "failed", "{r}");
        let output = r["Output"].as_str().unwrap();
        match r["Namespace"].as_str().unwrap() {
            "demo.mid-test" => {
                assert!(output.contains("double-inc-test") && !output.contains("triple-inc-test"))
            }
            "demo.mid2-test" => {
                assert!(output.contains("triple-inc-test") && !output.contains("double-inc-test"))
            }
            _ => {}
        }
    }

    let stop = run(&["repl", "stop-session", "--project-dir", pdir]);
    assert!(stop.status.success());
}

#[test]
fn tree_sync_recycles_only_on_structural_source_tree_switches() {
    let files = |n: usize| (0..n).map(|i| format!("src/f{i}.clj")).collect::<Vec<_>>();

    // `git commit` of already-tested edits: HEAD moves, bytes identical -> keep the warm JVM.
    let commit = TreeSyncDiff {
        head_changed: true,
        ..Default::default()
    };
    assert_eq!(should_recycle_on_tree_change(&commit), None);

    // `git restore` of one file: incremental reload.
    let restore = TreeSyncDiff {
        changed_files: files(1),
        ..Default::default()
    };
    assert_eq!(should_recycle_on_tree_change(&restore), None);

    // Normal edits of several files on the same HEAD (below the bulk threshold).
    let edits = TreeSyncDiff {
        changed_files: files(9),
        ..Default::default()
    };
    assert_eq!(should_recycle_on_tree_change(&edits), None);

    // `git checkout` removing a namespace.
    let removed = TreeSyncDiff {
        deleted_files: files(1),
        head_changed: true,
        ..Default::default()
    };
    assert!(should_recycle_on_tree_change(&removed).is_some());

    // Bulk change (>= 10 files), even without a HEAD move (e.g. `git stash`).
    let bulk = TreeSyncDiff {
        changed_files: files(10),
        ..Default::default()
    };
    assert!(should_recycle_on_tree_change(&bulk).is_some());

    // `git checkout` modifying a defprotocol.
    let proto = TreeSyncDiff {
        changed_files: files(1),
        head_changed: true,
        protocol_or_type_changed: true,
        ..Default::default()
    };
    assert!(should_recycle_on_tree_change(&proto).is_some());

    // Hash diff: empty previous state means "never synced" -> no diff.
    let curr: BTreeMap<String, String> = [
        ("src/a.clj".to_string(), "h1".to_string()),
        ("src/b.clj".to_string(), "h2".to_string()),
    ]
    .into();
    assert_eq!(
        diff_workspace_hashes(&BTreeMap::new(), &curr, None, Some("x")),
        TreeSyncDiff::default()
    );
    let prev: BTreeMap<String, String> = [
        ("src/a.clj".to_string(), "h0".to_string()),
        ("src/c.clj".to_string(), "h3".to_string()),
    ]
    .into();
    let d = diff_workspace_hashes(&prev, &curr, Some("x"), Some("y"));
    assert_eq!(d.changed_files, vec!["src/a.clj", "src/b.clj"]);
    assert_eq!(d.deleted_files, vec!["src/c.clj"]);
    assert!(d.head_changed);
    let same = diff_workspace_hashes(&curr, &curr, Some("x"), Some("y"));
    assert!(same.changed_files.is_empty() && same.deleted_files.is_empty() && same.head_changed);
    assert_eq!(should_recycle_on_tree_change(&same), None);
}

#[test]
fn end_to_end_live_git_restore_commit_and_checkout_safety() {
    if std::env::var_os("NIX_BUILD_TOP").is_some() {
        return;
    }
    if Command::new("clojure").arg("--version").output().is_err() {
        return;
    }

    let bin = env!("CARGO_BIN_EXE_cljember");
    let td = TempDir::new().unwrap();
    let root = td.path();
    let runtime = TempDir::new().unwrap();
    let pdir = root.to_str().unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(bin)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(args)
            .output()
            .unwrap();
        let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "bad json ({e}) for {args:?}:\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code(), j)
    };
    let run_changed = || {
        run(&[
            "test",
            "run-changed",
            "--project-dir",
            pdir,
            "--no-lint",
            "--output",
            "json",
        ])
    };
    let eval_inc = || {
        run(&[
            "repl",
            "eval-code",
            "--project-dir",
            pdir,
            "--code",
            "(require 'demo.core) (demo.core/inc-val 1)",
            "--output",
            "json",
        ])
    };
    let pid_of = |j: &serde_json::Value| j["Session"]["Pid"].as_u64().unwrap();

    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"]
            :deps {org.clojure/clojure {:mvn/version "1.12.0"}}
            :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    let core_v1 = "(ns demo.core)\n(defn inc-val [x] (+ x 1))\n";
    fs::write(root.join("src/demo/core.clj"), core_v1).unwrap();
    for i in 0..9 {
        fs::write(
            root.join(format!("src/demo/n{i}.clj")),
            format!("(ns demo.n{i})\n(defn v [] {i})\n"),
        )
        .unwrap();
    }
    fs::write(
        root.join("test/demo/core_test.clj"),
        "(ns demo.core-test (:require [clojure.test :refer [deftest is]] [demo.core :as c]))\n(deftest inc-val-test (is (= 3 (c/inc-val 2))))\n",
    )
    .unwrap();
    git(root, &["init", "-q", "-b", "master"]);
    git(root, &["config", "user.name", "test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "--no-verify", "-m", "init"]);

    // Branch `other`: 10 modified source files, identical deps.edn.
    git(root, &["checkout", "-q", "-b", "other"]);
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 2))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/core_test.clj"),
        "(ns demo.core-test (:require [clojure.test :refer [deftest is]] [demo.core :as c]))\n(deftest inc-val-test (is (= 4 (c/inc-val 2))))\n",
    )
    .unwrap();
    for i in 0..8 {
        fs::write(
            root.join(format!("src/demo/n{i}.clj")),
            format!("(ns demo.n{i})\n(defn v [] {})\n", i + 100),
        )
        .unwrap();
    }
    git(root, &["commit", "-q", "--no-verify", "-am", "other"]);
    git(root, &["checkout", "-q", "master"]);

    // 1. Broken edit: tests fail, eval sees the edited var.
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 100))\n",
    )
    .unwrap();
    let (code, j) = run_changed();
    assert_eq!(code, Some(254), "{j}");
    assert_eq!(j["Status"], "TEST_FAILED");
    assert_eq!(j["Session"]["ColdStarted"], true);
    let pid = pid_of(&j);
    let (code, j) = eval_inc();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Values"], serde_json::json!(["101"]));
    assert_eq!(pid_of(&j), pid);

    // 2a. `git checkout -- file` leaves a clean tree; run-changed still reloads and re-tests it.
    git(root, &["checkout", "--", "src/demo/core.clj"]);
    let (code, j) = run_changed();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Status"], "OK");
    assert_eq!(pid_of(&j), pid);
    assert_eq!(j["ChangedFiles"], serde_json::json!(["src/demo/core.clj"]));
    assert_eq!(j["TotalPass"], 1);
    let (_, j) = eval_inc();
    assert_eq!(j["Values"], serde_json::json!(["2"]), "{j}");

    // 2b. Edit again, observe it in eval, restore, and eval immediately: no stale var.
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 100))\n",
    )
    .unwrap();
    let (_, j) = eval_inc();
    assert_eq!(j["Values"], serde_json::json!(["101"]), "{j}");
    git(root, &["checkout", "--", "src/demo/core.clj"]);
    let (code, j) = eval_inc();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Values"], serde_json::json!(["2"]), "{j}");
    assert_eq!(pid_of(&j), pid);
    assert_eq!(j["Session"]["ColdStarted"], false);
    let (code, j) = run_changed();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Status"], "OK");
    assert_eq!(pid_of(&j), pid);

    // 3. Passing edit, tested, then committed: same JVM, no reload needed.
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n;; helper comment\n(defn inc-val [x] (+ x 1))\n(defn helper [] :ok)\n",
    )
    .unwrap();
    let (code, j) = run_changed();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(pid_of(&j), pid);
    git(root, &["commit", "-q", "--no-verify", "-am", "update"]);
    let (code, j) = eval_inc();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Values"], serde_json::json!(["2"]));
    assert_eq!(pid_of(&j), pid);
    assert_eq!(j["Session"]["ColdStarted"], false);
    assert_eq!(j["ReloadedNamespaces"], serde_json::json!([]));
    assert_eq!(j["Warnings"], serde_json::json!([]));
    let (code, j) = run_changed();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(pid_of(&j), pid);
    assert_eq!(j["Session"]["ColdStarted"], false);
    assert_eq!(j["ChangedFiles"], serde_json::json!([]));

    // 4. Branch switch touching 10 source files: the managed JVM is recycled.
    git(root, &["checkout", "-q", "other"]);
    let (code, j) = eval_inc();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Values"], serde_json::json!(["3"]));
    assert_eq!(j["Session"]["ColdStarted"], true);
    let new_pid = pid_of(&j);
    assert_ne!(new_pid, pid);
    assert!(
        j["Warnings"][0].as_str().unwrap().contains("Auto-recycled"),
        "{j}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while is_pid_alive(pid as u32) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        !is_pid_alive(pid as u32),
        "old JVM {pid} still alive after recycle"
    );
    let (_, j) = run(&[
        "repl",
        "eval-code",
        "--project-dir",
        pdir,
        "--code",
        "(require 'demo.n0) (demo.n0/v)",
        "--output",
        "json",
    ]);
    assert_eq!(j["Values"], serde_json::json!(["100"]), "{j}");
    assert_eq!(pid_of(&j), new_pid);
    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--project-dir",
        pdir,
        "--namespaces",
        "demo.core-test",
        "--output",
        "json",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Status"], "OK");
    assert_eq!(pid_of(&j), new_pid);
    let (code, j) = run_changed();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Status"], "OK");
    assert_eq!(pid_of(&j), new_pid);
    assert_eq!(j["Session"]["ColdStarted"], false);

    let stop = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "stop-session", "--project-dir", pdir])
        .output()
        .unwrap();
    assert!(stop.status.success());
}

// ---------------------------------------------------------------------------------------------
// code intelligence (tree-sitter, no JVM)
// ---------------------------------------------------------------------------------------------

const PROTO_SRC: &str = r#"(ns demo.proto)

(defprotocol Visitor
  "Visits things."
  (-accept [this v] "accept a visitor")
  (-validate [this]))

(defmulti area :shape)

(defmethod area :square [{:keys [s]}] (* s s))

(defmethod area ::circle [{:keys [r]}]
  (* 3 r r))

(defrecord Point [x y]
  Visitor
  (-accept [this v] (v this))
  (-validate [_] true))

#?(:cljs (defn cljs-only [] 1))
"#;

const CORE_SRC: &str = r#"(ns demo.core
  (:require [demo.proto :as p]))

(defn inc-val
  "Increment (with a ) paren in the docstring)."
  {:added "1.0"}
  [x]
  (+ x 1))

(defn multi
  ([x] (multi x {}))
  ([x opts] (assoc opts :x (inc-val x))))

(defmacro twice [x] `(do ~x ~x))

(def answer 42)

(extend-type String
  p/Visitor
  (-accept [this v] (v this))
  (-validate [_] (seq "x")))

(defn use-kw [] ::p/circle)
"#;

const USER_SRC: &str = r#"(ns demo.user
  (:require [demo.core :as dc]
            [demo [proto :as dp]]
            [demo.other :refer [helper]]))

(defn run [x] (dc/inc-val (helper x)))

(defmethod dp/area :triangle [{:keys [b h]}] (/ (* b h) 2))

(defn kw [] :demo.proto/circle)
"#;

const OTHER_SRC: &str = r#"(ns demo.other
  (:require [demo.core :refer [inc-val]]))

(defn helper [x] (inc-val x))
"#;

const CORE_TEST_SRC: &str = r#"(ns demo.core-test
  (:require [clojure.test :refer [deftest is testing]]
            [demo.core :as c]))

(deftest inc-val-test
  (testing "increments"
    (is (= 2 (c/inc-val 1)))))
"#;

fn write_intel_fixture(root: &Path) {
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"] :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::write(root.join("src/demo/proto.cljc"), PROTO_SRC).unwrap();
    fs::write(root.join("src/demo/core.clj"), CORE_SRC).unwrap();
    fs::write(root.join("src/demo/user.clj"), USER_SRC).unwrap();
    fs::write(root.join("src/demo/other.clj"), OTHER_SRC).unwrap();
    fs::write(root.join("test/demo/core_test.clj"), CORE_TEST_SRC).unwrap();
}

#[test]
fn code_outline_extracts_rich_definitions() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    write_intel_fixture(root);
    let cfg = resolve_project_config(root, &[], &[]).unwrap();

    let proto = outline_namespace(root, &cfg, "demo.proto")
        .unwrap()
        .unwrap();
    assert_eq!(proto.file, "src/demo/proto.cljc");
    let kinds: Vec<(&str, &str, &str)> = proto
        .defs
        .iter()
        .map(|d| (d.kind.as_str(), d.name.as_str(), d.signature.as_str()))
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("defprotocol", "Visitor", "(-accept, -validate)"),
            ("defmulti", "area", ":shape"),
            ("defmethod", "area", ":square"),
            ("defmethod", "area", "::circle"),
            ("defrecord", "Point", "[x y]"),
        ],
        "CLJS-only branch must be pruned"
    );
    let visitor = &proto.defs[0];
    assert_eq!((visitor.start_line, visitor.end_line), (3, 6));
    assert_eq!(proto.defs[3].dispatch.as_deref(), Some("::circle"));
    assert_eq!((proto.defs[3].start_line, proto.defs[3].end_line), (12, 13));

    let core = outline_namespace(root, &cfg, "demo.core").unwrap().unwrap();
    let sig = |name: &str| {
        core.defs
            .iter()
            .find(|d| d.name == name)
            .map(|d| d.signature.clone())
            .unwrap()
    };
    assert_eq!(sig("inc-val"), "[x]", "docstring and attr-map are skipped");
    assert_eq!(sig("multi"), "([x] [x opts])");
    assert_eq!(sig("twice"), "[x]");
    assert_eq!(core.requires, vec!["demo.proto :as p".to_string()]);

    let user = outline_namespace(root, &cfg, "src/demo/user.clj")
        .unwrap()
        .unwrap();
    assert_eq!(user.namespace, "demo.user");
    assert!(
        user.requires
            .contains(&"demo.other :refer [helper]".to_string())
    );
    assert!(user.requires.contains(&"demo.proto :as dp".to_string()));

    let test_outline = outline_namespace(root, &cfg, "test/demo/core_test.clj")
        .unwrap()
        .unwrap();
    assert_eq!(test_outline.defs[0].kind, "deftest");
    assert_eq!(test_outline.defs[0].name, "inc-val-test");
    assert!(
        outline_namespace(root, &cfg, "no.such.ns")
            .unwrap()
            .is_none()
    );

    // CLI: compact text output and JSON
    let bin = env!("CARGO_BIN_EXE_cljember");
    let out = Command::new(bin)
        .args(["code", "outline", "--ns", "demo.core", "--output", "text"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("demo.core src/demo/core.clj 23L\n"),
        "{text}"
    );
    assert!(text.contains("L4-8 defn inc-val [x]\n"), "{text}");
    assert!(
        text.contains("L10-12 defn multi ([x] [x opts])\n"),
        "{text}"
    );
    assert!(
        !text.contains('+') || !text.contains("+--"),
        "no ASCII boxes"
    );

    let out = Command::new(bin)
        .args(["code", "outline", "--file", "src/demo/proto.cljc"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["Namespace"], "demo.proto");
    assert_eq!(j["Defs"][3]["Dispatch"], "::circle");

    let missing = Command::new(bin)
        .args(["code", "outline", "--ns", "no.such.ns"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(254));
    let neither = Command::new(bin)
        .args(["code", "outline"])
        .output()
        .unwrap();
    assert_eq!(neither.status.code(), Some(252));
}

#[test]
fn code_show_def_batches_symbols_and_protocol_methods() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    write_intel_fixture(root);
    let cfg = resolve_project_config(root, &[], &[]).unwrap();

    let targets: Vec<String> = [
        "demo.core/inc-val",
        "-accept",
        "demo.proto/area:::circle",
        "area:triangle",
        "demo.core/missing",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let r = show_defs(root, &cfg, &targets, 24576).unwrap();
    assert_eq!(r.status, "OK");
    assert_eq!(r.not_found, vec!["demo.core/missing".to_string()]);
    let locs: Vec<&str> = r.defs.iter().map(|d| d.location.as_str()).collect();
    assert_eq!(
        locs,
        vec![
            "src/demo/core.clj:L4-L8 (demo.core/inc-val [defn])",
            "src/demo/proto.cljc:L3-L6 (demo.proto/Visitor [defprotocol])",
            "src/demo/proto.cljc:L12-L13 (demo.proto/area ::circle [defmethod])",
            "src/demo/user.clj:L8-L8 (demo.proto/area :triangle [defmethod])",
        ]
    );
    // Exact verbatim balanced S-expressions (a `)` inside the docstring does not end the form).
    let inc = &r.defs[0].source;
    assert!(CORE_SRC.contains(inc.as_str()));
    assert!(inc.starts_with("(defn inc-val") && inc.ends_with("(+ x 1))"));
    assert_eq!(
        r.defs[2].source,
        "(defmethod area ::circle [{:keys [r]}]\n  (* 3 r r))"
    );

    // Byte cap: later matches are listed as omitted rather than cut mid-form silently.
    let capped = show_defs(root, &cfg, &targets, 200).unwrap();
    assert!(!capped.omitted.is_empty());
    let total: usize = capped
        .defs
        .iter()
        .map(|d| d.source.len() + d.location.len())
        .sum();
    assert!(total <= 200, "{total}");

    // CLI: comma-separated and repeated --symbols, compact text
    let bin = env!("CARGO_BIN_EXE_cljember");
    let out = Command::new(bin)
        .args([
            "code",
            "show-def",
            "--symbols",
            "demo.core/inc-val,demo.core/answer",
            "--symbols",
            "demo.proto/Point",
            "--output",
            "text",
        ])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(";; src/demo/core.clj:L16-L16 (demo.core/answer [def])\n(def answer 42)\n")
    );
    assert!(text.contains("(defrecord Point [x y]"));
    assert!(text.contains("(defn inc-val"));

    let none = Command::new(bin)
        .args(["code", "show-def", "--symbols", "nope/nothing"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(none.status.code(), Some(254));
}

#[test]
fn code_find_refs_resolves_aliases_refers_defmethods_and_impls() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    write_intel_fixture(root);
    let cfg = resolve_project_config(root, &[], &[]).unwrap();

    let hits = |sym: &str| -> Vec<(String, String, usize, String)> {
        find_refs(root, &cfg, sym, 60)
            .unwrap()
            .refs
            .into_iter()
            .map(|h| (h.kind, h.file, h.line, h.enclosing_def))
            .collect()
    };
    let s = |k: &str, f: &str, l: usize, e: &str| (k.to_string(), f.to_string(), l, e.to_string());

    assert_eq!(
        hits("demo.core/inc-val"),
        vec![
            s("def", "src/demo/core.clj", 4, "defn inc-val"),
            s("ref", "src/demo/core.clj", 12, "defn multi"),
            s("ref", "src/demo/other.clj", 2, "ns"),
            s("ref", "src/demo/other.clj", 4, "defn helper"),
            s("ref", "src/demo/user.clj", 6, "defn run"),
            s("ref", "test/demo/core_test.clj", 7, "deftest inc-val-test"),
        ]
    );
    // Bare names resolve to their defining namespace.
    assert_eq!(hits("inc-val"), hits("demo.core/inc-val"));

    assert_eq!(
        hits("demo.proto/-accept"),
        vec![
            s("def", "src/demo/proto.cljc", 5, "defprotocol Visitor"),
            s("impl", "src/demo/core.clj", 20, "extend-type String"),
            s("impl", "src/demo/proto.cljc", 17, "defrecord Point"),
        ]
    );
    assert_eq!(
        hits("demo.proto/area"),
        vec![
            s("def", "src/demo/proto.cljc", 8, "defmulti area"),
            s(
                "defmethod",
                "src/demo/proto.cljc",
                10,
                "defmethod area :square"
            ),
            s(
                "defmethod",
                "src/demo/proto.cljc",
                12,
                "defmethod area ::circle"
            ),
            s(
                "defmethod",
                "src/demo/user.clj",
                8,
                "defmethod area :triangle"
            ),
        ]
    );
    // `::circle`, `::p/circle` and `:demo.proto/circle` are the same keyword.
    let kw: Vec<(String, usize)> = hits(":demo.proto/circle")
        .into_iter()
        .map(|(_, f, l, _)| (f, l))
        .collect();
    assert_eq!(
        kw,
        vec![
            ("src/demo/core.clj".to_string(), 23),
            ("src/demo/proto.cljc".to_string(), 12),
            ("src/demo/user.clj".to_string(), 10),
        ]
    );
    // `dc/inc-val` must not match a same-named var in an unrelated namespace.
    fs::write(
        root.join("src/demo/shadow.clj"),
        "(ns demo.shadow)\n(defn inc-val [y] y)\n(defn z [] (inc-val 1))\n",
    )
    .unwrap();
    assert!(
        hits("demo.core/inc-val")
            .iter()
            .all(|(_, f, _, _)| f != "src/demo/shadow.clj")
    );
    // A plain defn sharing a name with an impl method is not matched by unrelated impls.
    fs::write(
        root.join("src/demo/plain.clj"),
        "(ns demo.plain)\n(defn -validate [x] x)\n",
    )
    .unwrap();
    assert_eq!(
        hits("demo.plain/-validate"),
        vec![s("def", "src/demo/plain.clj", 2, "defn -validate")]
    );
    let capped = find_refs(root, &cfg, "demo.core/inc-val", 2).unwrap();
    assert!(capped.truncated && capped.refs.len() == 2 && capped.total == 6);

    let bin = env!("CARGO_BIN_EXE_cljember");
    let out = Command::new(bin)
        .args([
            "code",
            "find-refs",
            "--symbol",
            "demo.core/inc-val",
            "--output",
            "table",
        ])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("6 refs to demo.core/inc-val (demo.core)\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "ref src/demo/user.clj:6 [defn run] (defn run [x] (dc/inc-val (helper x)))\n"
        )
    );
}

#[test]
fn failing_deftest_names_and_snippets() {
    let out = "FAIL in (inc-val-test) (core_test.clj:7)\nincrements\nexpected: 2\n\nERROR in (outer-test inner-test) (x.clj:3)\nFAIL in (inc-val-test) (core_test.clj:8)\n";
    assert_eq!(
        failing_test_names(out),
        vec!["inc-val-test".to_string(), "inner-test".to_string()]
    );
    let file = analyze_source("test/demo/core_test.clj", CORE_TEST_SRC)
        .unwrap()
        .unwrap();
    let snips = failing_test_snippets(&file, out);
    assert_eq!(snips.len(), 1);
    assert_eq!(snips[0].test_name, "inc-val-test");
    assert_eq!((snips[0].start_line, snips[0].end_line), (5, 7));
    assert!(snips[0].source.contains("(is (= 2 (c/inc-val 1)))"));

    let long_body: String = (0..60).map(|i| format!("  (is (= {i} {i}))\n")).collect();
    let long_src = format!(
        "(ns t.long-test (:require [clojure.test :refer [deftest is]]))\n(deftest big\n{long_body})\n"
    );
    let f = analyze_source("test/t/long_test.clj", &long_src)
        .unwrap()
        .unwrap();
    let s = failing_test_snippets(&f, "FAIL in (big) (long_test.clj:5)");
    assert_eq!(s[0].source.lines().count(), 41);
    assert!(s[0].source.ends_with(";; ... [22 more lines]"));
}

#[test]
fn repl_warm_up_context_emits_compact_repo_map_quickly() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    write_intel_fixture(root);
    let runtime = TempDir::new().unwrap();
    let bin = env!("CARGO_BIN_EXE_cljember");
    let run = |fmt: &str| {
        let t = std::time::Instant::now();
        let out = Command::new(bin)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(["repl", "warm-up", "--context", "--output", fmt])
            .arg("--project-dir")
            .arg(root)
            .output()
            .unwrap();
        (out, t.elapsed())
    };
    let mut best = std::time::Duration::MAX;
    let mut text = String::new();
    for _ in 0..3 {
        let (out, elapsed) = run("text");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        best = best.min(elapsed);
        text = String::from_utf8_lossy(&out.stdout).into_owned();
    }
    // Stop any JVM spawned by the warm-up before asserting.
    let _ = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "stop-session", "--project-dir"])
        .arg(root)
        .output();
    assert!(best.as_millis() < 50, "warm-up --context took {best:?}");
    assert!(text.starts_with("cljember project map ("), "{text}");
    assert!(text.contains("aliases: :test | paths: src,test)"));
    assert!(text.contains("demo.core (src/demo/core.clj, 23L) [test: demo.core-test] — defs: 5\n"));
    assert!(text.contains(
        "demo.proto (src/demo/proto.cljc, 20L) — protocols: Visitor | multimethods: area | defs: 3\n"
    ));
    assert!(
        !text.contains("demo.core-test ("),
        "test namespaces are not listed"
    );
    for cmd in [
        "code outline",
        "code show-def",
        "code find-refs",
        "test run-changed",
        "repl eval-code",
    ] {
        assert!(text.contains(cmd), "missing {cmd}");
    }
    assert!(text.contains("warm nREPL: ") || text.contains("warm nREPL unavailable"));
    assert!(text.chars().count() <= 3500);

    // JSON output is a Claude Code SessionStart hook object.
    let (out, _) = run("json");
    let _ = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "stop-session", "--project-dir"])
        .arg(root)
        .output();
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["hookSpecificOutput"]["hookEventName"], "SessionStart");
    assert!(
        j["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("demo.proto")
    );

    // Many namespaces: the map stays within --max-chars and summarizes the rest.
    for i in 0..80 {
        fs::write(
            root.join(format!("src/demo/gen{i}.clj")),
            format!(
                "(ns demo.gen{i} (:require [demo.core :as c]))\n(defn f{i} [x] (c/inc-val x))\n"
            ),
        )
        .unwrap();
    }
    let out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "warm-up",
            "--context",
            "--max-chars",
            "2000",
            "--output",
            "text",
        ])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    let _ = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "stop-session", "--project-dir"])
        .arg(root)
        .output();
    let big = String::from_utf8_lossy(&out.stdout);
    assert!(big.chars().count() <= 2000, "{}", big.chars().count());
    assert!(big.contains("more src ns: "), "{big}");
    assert!(
        big.contains("demo.proto (src/demo/proto.cljc"),
        "protocol ns prioritized: {big}"
    );
    assert!(
        big.contains("demo.core (src/demo/core.clj"),
        "most-depended ns prioritized"
    );
}

#[test]
fn end_to_end_live_failing_deftest_source_is_inlined() {
    if std::env::var_os("NIX_BUILD_TOP").is_some() {
        return;
    }
    if Command::new("clojure").arg("--version").output().is_err() {
        return;
    }
    let bin = env!("CARGO_BIN_EXE_cljember");
    let td = TempDir::new().unwrap();
    let root = td.path();
    let runtime = TempDir::new().unwrap();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"]
            :deps {org.clojure/clojure {:mvn/version "1.12.0"}}
            :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 2))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/core_test.clj"),
        "(ns demo.core-test\n  (:require [clojure.test :refer [deftest is testing]]\n            [demo.core :as c]))\n\n(deftest passing-test (is (= 1 1)))\n\n(deftest inc-val-test\n  (testing \"increments by one\"\n    (is (= 2 (c/inc-val 1)))))\n\n(deftest throws-test\n  (is (= 1 (/ 1 0))))\n",
    )
    .unwrap();
    git(root, &["init", "-q", "-b", "master"]);
    git(root, &["config", "user.name", "test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "--no-verify", "-m", "init"]);

    let run = |fmt: &str| {
        Command::new(bin)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args([
                "test",
                "run-changed",
                "--paths",
                "src/demo/core.clj",
                "--no-lint",
                "--output",
                fmt,
                "--project-dir",
            ])
            .arg(root)
            .output()
            .unwrap()
    };
    let out = run("json");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let table = run("table");
    let _ = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "stop-session", "--project-dir"])
        .arg(root)
        .output();

    assert_eq!(out.status.code(), Some(254), "{stdout}");
    let j: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(j["Status"], "TEST_FAILED");
    let tr = &j["TestResults"][0];
    assert_eq!(tr["Namespace"], "demo.core-test");
    let snips = tr["FailingTestSources"].as_array().unwrap();
    let names: Vec<&str> = snips
        .iter()
        .map(|s| s["TestName"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["inc-val-test", "throws-test"], "{stdout}");
    assert_eq!(snips[0]["File"], "test/demo/core_test.clj");
    assert_eq!(snips[0]["StartLine"], 7);
    assert_eq!(snips[0]["EndLine"], 9);
    assert!(
        snips[0]["Source"]
            .as_str()
            .unwrap()
            .contains("(is (= 2 (c/inc-val 1)))")
    );
    let t = String::from_utf8_lossy(&table.stdout);
    assert!(
        t.contains("Failing deftest demo.core-test/inc-val-test (test/demo/core_test.clj:L7-L9):\n(deftest inc-val-test"),
        "{t}"
    );
}

#[test]
fn pre_bash_hook_redirects_cold_test_runners_only() {
    use cljember::cli::evaluate_pre_bash_hook;

    // Focused kaocha run -> run-namespaces
    let kaocha = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {
            "command": "clojure -M:test -m kaocha.runner --focus malli.transform-test"
        }
    })
    .to_string();
    let res = evaluate_pre_bash_hook(&kaocha).expect("should deny cold kaocha");
    let v: serde_json::Value = serde_json::from_str(&res).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(
        v["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains(
                "cljember test run-namespaces --namespaces malli.transform-test --output table"
            )
    );

    // Unfocused cognitect test runner after cd -> run-changed --scope direct
    let cognitect = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {
            "command": "cd /tmp/repo && clojure -M:test -m cognitect.test-runner"
        }
    })
    .to_string();
    let res = evaluate_pre_bash_hook(&cognitect).expect("should deny cold cognitect");
    assert!(res.contains("cljember test run-changed --scope direct --output table"));

    // Bypass via CLJEMBER_ALLOW_COLD_TEST=1
    let bypass = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {
            "command": "CLJEMBER_ALLOW_COLD_TEST=1 clojure -M:test -m kaocha.runner"
        }
    })
    .to_string();
    assert!(evaluate_pre_bash_hook(&bypass).is_none());

    // Non-test commands, cljember commands, nrepl.cmdline, and heredocs pass through
    for cmd in [
        "cljember test run-changed --scope direct --output table",
        "clojure -Spath",
        "clojure -M:test -m nrepl.cmdline --port 0",
        "cat <<'EOF'\nclojure -M:test -m kaocha.runner\nEOF",
        "git status && grep -n clojure deps.edn",
    ] {
        let p =
            serde_json::json!({"tool_name": "Bash", "tool_input": {"command": cmd}}).to_string();
        assert!(
            evaluate_pre_bash_hook(&p).is_none(),
            "should allow command: {cmd}"
        );
    }
}

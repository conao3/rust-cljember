use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use cljember::bencode::{Value, decode_from_reader};
use cljember::cli::evaluate_post_edit_hook;
use cljember::code_intel::{
    KeyRole, SliceOptions, TraceKeyOptions, analyze_source, delimiter_balance, failing_test_names,
    failing_test_snippets, hub_namespaces, render_repo_context, render_slice_text,
    render_trace_key_text, scan_project, slice_in, trace_key,
};
use cljember::daemon::{
    TreeSyncDiff, diff_workspace_hashes, is_pid_alive, parse_port_from_log,
    should_recycle_on_tree_change,
};
use cljember::deps_edn::{build_nrepl_spawn_args, resolve_project_config};
use cljember::ns_graph::{diff_defs, parse_clojure_file};
use cljember::planner::{PlanError, plan_reload};
use cljember::runner::{TestScope, partition_direct_tests, select_scoped_tests};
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
    for cmd in [
        "cljember code slice --query",
        "cljember code trace-key --key",
        "cljember repl trace --vars",
        "cljember repl eval-code --code",
        "cljember test run-namespaces --namespaces",
    ] {
        assert!(stdout.contains(cmd), "missing {cmd}: {stdout}");
    }
    for removed in [
        "code search",
        "code outline",
        "code show-def",
        "code find-refs",
        "code replace-def",
    ] {
        assert!(!stdout.contains(removed), "stale {removed}");
    }
    assert!(stdout.contains("--vars <ns/test>"));
    assert!(stdout.contains("hook-post-edit"));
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
    assert_eq!(
        j["SessionStartHook"]["hooks"]["PostToolUse"][0]["matcher"],
        "Write|Edit"
    );
    assert_eq!(
        j["SessionStartHook"]["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
        "cljember agent hook-post-edit"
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

    // The `code` group exposes exactly `slice` and `trace-key`; pruned commands are gone.
    let code_help = Command::new(bin).args(["code", "--help"]).output().unwrap();
    assert!(code_help.status.success());
    let code_help = String::from_utf8_lossy(&code_help.stdout);
    assert!(code_help.contains("slice") && code_help.contains("trace-key"));
    for removed in ["search", "outline", "show-def", "find-refs", "replace-def"] {
        let out = Command::new(bin).args(["code", removed]).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(252),
            "code {removed} must be removed"
        );
        assert!(!code_help.contains(removed), "{code_help}");
    }
    let repl_help = Command::new(bin).args(["repl", "--help"]).output().unwrap();
    assert!(String::from_utf8_lossy(&repl_help.stdout).contains("trace"));
    let trace_help = Command::new(bin)
        .args(["repl", "trace", "--help"])
        .output()
        .unwrap();
    let trace_help = String::from_utf8_lossy(&trace_help.stdout);
    for flag in [
        "--vars",
        "--code",
        "--max-calls",
        "--max-length",
        "--max-depth",
    ] {
        assert!(trace_help.contains(flag), "missing {flag}");
    }
    // `repl trace` requires --vars; `code slice` needs a target; both exit 252.
    let out = Command::new(bin)
        .args(["repl", "trace", "--code", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(252));
    let out = Command::new(bin)
        .args(["repl", "trace", "--vars", "not-qualified", "--code", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(252));
    let out = Command::new(bin).args(["code", "slice"]).output().unwrap();
    assert_eq!(out.status.code(), Some(252));
    let out = Command::new(bin)
        .args(["code", "slice", "--query", "  "])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(252));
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

    // 3. run-changed immediately attaches to the SAME booting JVM; with --scope affected the
    //    direct test runs first, the two indirect tests run in parallel.
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 1)) ; edited\n",
    )
    .unwrap();
    let out = run(&[
        "test",
        "run-changed",
        "--project-dir",
        pdir,
        "--no-lint",
        "--scope",
        "affected",
    ]);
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

    // 5a. Default smart scope: only the direct test runs, indirect ones are reported skipped.
    let outs = run(&["test", "run-changed", "--project-dir", pdir, "--no-lint"]);
    assert!(outs.status.success());
    let js: serde_json::Value = serde_json::from_slice(&outs.stdout).unwrap();
    assert_eq!(js["TestResults"].as_array().unwrap().len(), 1, "{js}");
    assert_eq!(js["TestResults"][0]["Namespace"], "demo.core-test");
    let mut skipped: Vec<&str> = js["SkippedTestNamespaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    skipped.sort();
    assert_eq!(skipped, vec!["demo.mid-test", "demo.mid2-test"]);
    assert_eq!(js["Warnings"], serde_json::json!([]));

    // 5b. --scope direct runs only the direct test namespace.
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
        "--scope",
        "affected",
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

fn intel_cfg(root: &Path) -> cljember::deps_edn::ProjectConfig {
    resolve_project_config(root, &[], &[]).unwrap()
}

#[test]
fn clj_kondo_exports_do_not_shadow_src_namespaces() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("resources/clj-kondo.exports/demo/demo")).unwrap();
    fs::create_dir_all(root.join("resources/demo")).unwrap();
    fs::write(root.join("deps.edn"), r#"{:paths ["src" "resources"]}"#).unwrap();
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn real-fn \"The real one.\" [x] (inc x))\n(defn caller [] (real-fn 1))\n",
    )
    .unwrap();
    fs::write(
        root.join("resources/clj-kondo.exports/demo/demo/core.clj"),
        "(ns demo.core)\n(defn stub-fn [])\n",
    )
    .unwrap();
    // A plain duplicate under `resources/` (alphabetically before `src/`) must rank after src.
    fs::write(
        root.join("resources/demo/core.clj"),
        "(ns demo.core)\n(defn dup-fn [])\n",
    )
    .unwrap();
    let cfg = intel_cfg(root);
    let intel = scan_project(root, &cfg).unwrap();
    assert!(
        intel
            .files
            .iter()
            .all(|f| !f.rel_path.contains("clj-kondo.exports")),
        "kondo export stubs are skipped"
    );
    assert_eq!(
        intel.file_for_ns("demo.core").unwrap().rel_path,
        "src/demo/core.clj"
    );
    let ctx = render_repo_context(root, &cfg, &intel, 4000);
    assert!(ctx.contains("demo.core (src/demo/core.clj, 3L)"), "{ctx}");
    assert!(!ctx.contains("resources/demo/core.clj"), "{ctx}");

    let ns_slice = slice_in(
        &intel,
        &SliceOptions {
            ns_prefix: Some("demo.core".to_string()),
            max_defs: 10,
            max_bytes: 24576,
            depth: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let names: Vec<&str> = ns_slice.graph.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, vec!["real-fn", "caller"]);
    assert!(ns_slice.graph.iter().all(|n| n.file == "src/demo/core.clj"));

    let bin = env!("CARGO_BIN_EXE_cljember");
    let out = Command::new(bin)
        .args(["code", "slice", "--symbols", "demo.core/real-fn"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["Graph"][0]["File"], "src/demo/core.clj");
    assert_eq!(j["Graph"][0]["Callers"][0], "demo.core/caller");
    let stub = Command::new(bin)
        .args(["code", "slice", "--symbols", "demo.core/stub-fn"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(stub.status.code(), Some(254));
}

const FLOW_SRC: &str = r#"(ns demo.flow
  (:require [demo.core :as c]))

(defn make [x]
  {:callstack [x] :depth 0})

(defn push [ctx f]
  (-> ctx
      (update :callstack conj f)
      (assoc :last f)))

(defn deep [ctx]
  (assoc-in ctx [:frame :callstack] []))

(defn top [ctx]
  (first (:callstack ctx)))

(defn size [{:keys [callstack]}]
  (count callstack))

(defn size2 [ctx]
  (let [{cs :callstack} ctx] (count cs)))

(defn peek-it [ctx]
  (get ctx :callstack))

(defn path [ctx]
  (get-in ctx [:callstack 0]))

(defn thread [ctx]
  (-> ctx :callstack first))

(defmulti handle :type)

(defmethod handle :callstack [m] (dissoc m :callstack))

(defn route [k]
  (case k
    :callstack 1
    (:other :more) 2
    3))

(defn same? [k] (= :callstack k))

(defn each [xs] (for [{:keys [callstack]} xs] callstack))

(defn qualified [m]
  {:demo.flow/callstack 1 ::callstack 2})

(defn qk [{:demo.flow/keys [callstack]}] callstack)

(defn body-vec [x] [x :callstack-not])
"#;

#[test]
fn code_trace_key_classifies_writes_reads_dispatches_and_destructuring() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    write_intel_fixture(root);
    fs::write(root.join("src/demo/flow.clj"), FLOW_SRC).unwrap();
    fs::write(
        root.join("test/demo/flow_test.clj"),
        "(ns demo.flow-test (:require [clojure.test :refer [deftest is]]))\n(deftest t (is (= 1 (:callstack {:callstack 1}))))\n",
    )
    .unwrap();
    let cfg = intel_cfg(root);
    let opts = |key: &str| TraceKeyOptions {
        key: key.to_string(),
        limit: 60,
        max_bytes: 24576,
        ..Default::default()
    };
    let t = std::time::Instant::now();
    let r = trace_key(root, &cfg, &opts(":callstack")).unwrap();
    let elapsed = t.elapsed();
    let roles: Vec<(&str, &str)> = r
        .hits
        .iter()
        .map(|h| (h.role.as_str(), h.def_name.as_str()))
        .collect();
    assert_eq!(
        roles,
        vec![
            ("write", "make"),
            ("write", "push"),
            ("write", "deep"),
            ("write", "handle :callstack"),
            ("read", "top"),
            ("read", "size"),
            ("read", "size2"),
            ("read", "peek-it"),
            ("read", "path"),
            ("read", "thread"),
            ("read", "each"),
            ("dispatch", "handle :callstack"),
            ("dispatch", "route"),
            ("other", "same?"),
        ],
        "{r:#?}"
    );
    assert_eq!(
        (r.write_count, r.read_count, r.dispatch_count, r.other_count),
        (4, 7, 2, 1)
    );
    assert_eq!(r.total_hits, 14);
    assert_eq!(r.key, ":callstack");
    assert!(!r.truncated);
    assert!(r.hits.iter().all(|h| h.namespace == "demo.flow"));
    assert!(elapsed.as_millis() < 500, "trace-key took {elapsed:?}");
    let size = r.hits.iter().find(|h| h.def_name == "size").unwrap();
    assert_eq!(
        (size.line, size.snippet.as_str()),
        (18, "(defn size [{:keys [callstack]}]")
    );

    // Bare names normalize to the same keyword; tests are opt-in.
    let bare = trace_key(root, &cfg, &opts("callstack")).unwrap();
    assert_eq!(bare.total_hits, 14);
    let with_tests = trace_key(root, &cfg, &{
        let mut o = opts(":callstack");
        o.include_tests = true;
        o
    })
    .unwrap();
    assert_eq!(with_tests.total_hits, 16);
    assert!(
        with_tests
            .hits
            .iter()
            .any(|h| h.namespace == "demo.flow-test")
    );

    // Qualified keys: `:demo.flow/callstack`, `::callstack`, and `{:demo.flow/keys [..]}`.
    let q = trace_key(root, &cfg, &opts(":demo.flow/callstack")).unwrap();
    let q_roles: Vec<(&str, &str)> = q
        .hits
        .iter()
        .map(|h| (h.role.as_str(), h.def_name.as_str()))
        .collect();
    assert_eq!(q_roles, vec![("write", "qualified"), ("read", "qk")]);
    assert_eq!(
        trace_key(root, &cfg, &opts("demo.flow/callstack"))
            .unwrap()
            .total_hits,
        2
    );

    // Role filter keeps the per-role counts; limit truncates.
    let w = trace_key(root, &cfg, &{
        let mut o = opts(":callstack");
        o.role = Some(KeyRole::Write);
        o
    })
    .unwrap();
    assert_eq!(w.hits.len(), 4);
    assert!(w.hits.iter().all(|h| h.role == "write"));
    assert_eq!(w.read_count, 7);
    let lim = trace_key(root, &cfg, &{
        let mut o = opts(":callstack");
        o.limit = 2;
        o
    })
    .unwrap();
    assert_eq!(lim.hits.len(), 2);
    assert!(lim.truncated);
    let ns = trace_key(root, &cfg, &{
        let mut o = opts(":callstack");
        o.ns_prefix = Some("demo.core".to_string());
        o
    })
    .unwrap();
    assert_eq!(ns.total_hits, 0);

    let text = render_trace_key_text(&r);
    assert!(
        text.starts_with("# trace-key :callstack | 14 hits (write 4, read 7, dispatch 2, other 1)")
    );
    assert!(text.contains("\n## write (4)\ndemo.flow/make (src/demo/flow.clj:L4-L5)\n  L5: {:callstack [x] :depth 0})\n"), "{text}");
    assert!(
        text.contains(
            "\n## dispatch (2)\ndemo.flow/handle :callstack (src/demo/flow.clj:L35-L35)\n  L35: "
        ),
        "{text}"
    );

    let bin = env!("CARGO_BIN_EXE_cljember");
    let out = Command::new(bin)
        .args([
            "code",
            "trace-key",
            "--key",
            ":callstack",
            "--role",
            "read",
            "--output",
            "text",
        ])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success());
    let t = String::from_utf8_lossy(&out.stdout);
    assert!(t.contains("## read (7)") && !t.contains("## write"), "{t}");
    let out = Command::new(bin)
        .args(["code", "trace-key", "--key", "callstack"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["Key"], ":callstack");
    assert_eq!(j["WriteCount"], 4);
    assert_eq!(j["Hits"][0]["Role"], "write");
    assert_eq!(j["Hits"][0]["DefName"], "make");
    assert!(j["Hits"][0].get("DefStartLine").is_none());
    let bad = Command::new(bin)
        .args(["code", "trace-key", "--key", ":"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(252));
}

#[test]
fn code_slice_bundles_cross_file_call_graph_defs_and_tests() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    write_intel_fixture(root);
    fs::write(
        root.join("test/demo/user_test.clj"),
        "(ns demo.user-test (:require [clojure.test :refer [deftest is]] [demo.core :refer [inc-val]]))\n(deftest refer-test (is (= 2 (inc-val 1))))\n(deftest unrelated-test (is (= :inc-val :inc-val)))\n",
    )
    .unwrap();
    fs::write(
        root.join("src/demo/shadow.clj"),
        "(ns demo.shadow)\n(defn opts [] {})\n(defn answer [] 1)\n(defn h [] 2)\n(defn g [opts {:keys [answer]}] (let [[x] opts] (fn [y] (+ x y answer (h)))))\n",
    )
    .unwrap();
    // One large file with many strong hits and a second file with one strong hit.
    let big: String = (0..8)
        .map(|i| {
            format!(
                "(defn parse-token-{i}\n  \"Parse one token.\"\n  [s]\n  (str \"token\" s {i}))\n\n"
            )
        })
        .collect();
    fs::write(
        root.join("src/demo/big.clj"),
        format!("(ns demo.big)\n\n{big}"),
    )
    .unwrap();
    fs::write(
        root.join("src/demo/lexer.clj"),
        "(ns demo.lexer)\n(defn lex [s] (re-seq #\"\\w+\" s))\n(defn tokenize-and-parse [s] (map str (lex s)))\n",
    )
    .unwrap();
    let giant_body: String = (0..300).map(|i| format!("  (println {i})\n")).collect();
    fs::write(
        root.join("src/demo/huge.clj"),
        format!("(ns demo.huge)\n(defn giant []\n{giant_body})\n(defn small [] (giant))\n"),
    )
    .unwrap();
    let cfg = intel_cfg(root);
    let intel = scan_project(root, &cfg).unwrap();
    let base = SliceOptions {
        depth: 1,
        max_defs: 10,
        max_bytes: 24576,
        with_tests: true,
        ..Default::default()
    };
    let syms = |s: &[&str]| SliceOptions {
        symbols: s.iter().map(|x| x.to_string()).collect(),
        ..base.clone()
    };

    // --symbols: cross-file callees through an alias and a :refer, sources bundled.
    let r = slice_in(&intel, &syms(&["demo.user/run"])).unwrap();
    assert_eq!(r.status, "OK");
    assert_eq!(r.graph.len(), 1);
    assert_eq!(
        r.graph[0].callees,
        vec![
            "demo.core/inc-val".to_string(),
            "demo.other/helper".to_string()
        ]
    );
    assert!(r.graph[0].callers.is_empty());
    let defs: Vec<(&str, &str)> = r
        .defs
        .iter()
        .map(|d| (d.relation.as_str(), d.name.as_str()))
        .collect();
    assert_eq!(
        defs,
        vec![("seed", "run"), ("callee", "inc-val"), ("callee", "helper")]
    );
    assert!(r.defs[1].source.contains("(+ x 1)"));

    // Callers across files (alias, :refer, same ns) and related deftests (counterpart first;
    // a keyword `:inc-val` is not a reference).
    let r = slice_in(&intel, &syms(&["demo.core/inc-val"])).unwrap();
    let callers: BTreeSet<&str> = r.graph[0].callers.iter().map(String::as_str).collect();
    assert_eq!(
        callers,
        BTreeSet::from(["demo.core/multi", "demo.user/run", "demo.other/helper"])
    );
    let tests: Vec<&str> = r.tests.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tests, vec!["inc-val-test", "refer-test"]);
    assert!(r.tests.iter().all(|t| t.relation == "test"));
    let no_tests = slice_in(
        &intel,
        &SliceOptions {
            with_tests: false,
            ..syms(&["demo.core/inc-val"])
        },
    )
    .unwrap();
    assert!(no_tests.tests.is_empty());

    // Shadowed params/locals are not callees; self-references are not callees.
    let r = slice_in(&intel, &syms(&["demo.shadow/g"])).unwrap();
    assert_eq!(r.graph[0].callees, vec!["demo.shadow/h".to_string()]);
    let r = slice_in(&intel, &syms(&["demo.core/multi"])).unwrap();
    assert_eq!(r.graph[0].callees, vec!["demo.core/inc-val".to_string()]);

    // defmethods are callers of their defmulti; records and extend-type impls of a protocol.
    let r = slice_in(&intel, &syms(&["demo.proto/area"])).unwrap();
    let area = r.graph.iter().find(|n| n.kind == "defmulti").unwrap();
    assert!(
        area.callers
            .contains(&"demo.proto/area :triangle".to_string()),
        "{area:?}"
    );
    assert!(
        area.callers
            .contains(&"demo.proto/area :square".to_string())
    );
    let r = slice_in(&intel, &syms(&["demo.proto/Visitor"])).unwrap();
    assert!(
        r.graph[0].callers.contains(&"demo.proto/Point".to_string()),
        "{r:?}"
    );
    assert!(
        r.graph[0]
            .callers
            .contains(&"demo.core:(extend-type String)".to_string()),
        "{:?}",
        r.graph[0].callers
    );

    // --query: one large file cannot crowd out a second file with a strong hit.
    let q = slice_in(
        &intel,
        &SliceOptions {
            query: Some("parse token".to_string()),
            max_defs: 4,
            with_tests: false,
            ..base.clone()
        },
    )
    .unwrap();
    assert_eq!(q.terms, vec!["parse", "token"]);
    assert_eq!(q.graph.len(), 4);
    assert!(q.total_matched >= 9);
    assert!(q.truncated);
    let files: Vec<&str> = q.graph.iter().map(|n| n.file.as_str()).collect();
    assert_eq!(
        files.iter().filter(|f| **f == "src/demo/big.clj").count(),
        3,
        "{files:?}"
    );
    assert!(files.contains(&"src/demo/lexer.clj"), "{files:?}");
    let lexer = q
        .graph
        .iter()
        .find(|n| n.name == "tokenize-and-parse")
        .unwrap();
    assert_eq!(lexer.callees, vec!["demo.lexer/lex".to_string()]);

    // --query scoped by --ns; `:kw` terms are matched as text.
    let scoped = slice_in(
        &intel,
        &SliceOptions {
            query: Some(":inc".to_string()),
            ns_prefix: Some("demo.other".to_string()),
            ..base.clone()
        },
    )
    .unwrap();
    let names: Vec<&str> = scoped.graph.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, vec!["helper"]);

    // --ns alone: the namespace's definitions with signatures; bodies by relevance.
    let ns = slice_in(
        &intel,
        &SliceOptions {
            ns_prefix: Some("demo.core".to_string()),
            with_tests: false,
            ..base.clone()
        },
    )
    .unwrap();
    let names: Vec<&str> = ns.graph.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, vec!["inc-val", "multi", "twice", "answer", "use-kw"]);
    assert_eq!(ns.total_matched, 5);
    assert_eq!(ns.graph[0].params, "[x]");
    assert_eq!(ns.defs[0].name, "inc-val");

    // Oversized definitions are cut at a line boundary with the full range noted.
    let huge = slice_in(
        &intel,
        &SliceOptions {
            max_bytes: 6000,
            ..syms(&["demo.huge/small"])
        },
    )
    .unwrap();
    let giant = huge.defs.iter().find(|d| d.name == "giant").unwrap();
    assert_eq!(giant.relation, "callee");
    assert!(giant.truncated);
    assert!(giant.source.len() <= 2048, "{}", giant.source.len());
    assert!(
        giant.source.ends_with(";; ... [truncated, full L2-L303]"),
        "{}",
        giant.source
    );
    assert!(huge.truncated);

    // Text output: compact call graph first, then sources, then tests.
    let text = render_slice_text(&slice_in(&intel, &syms(&["demo.user/run"])).unwrap());
    assert!(
        text.starts_with("# slice symbols=demo.user/run | matched 1, graph 1, defs 3, tests 0\n"),
        "{text}"
    );
    assert!(text.contains("## Call Graph\ndemo.user/run (src/demo/user.clj:L6-L6) [x] | calls: demo.core/inc-val, demo.other/helper | called-by: -\n"), "{text}");
    assert!(
        text.contains(
            "## Definitions\n;; demo.user/run (src/demo/user.clj:L6-L6) defn\n(defn run [x]"
        ),
        "{text}"
    );
    assert!(
        text.contains(";; demo.core/inc-val (src/demo/core.clj:L4-L8) defn [callee]\n"),
        "{text}"
    );
    assert!(!text.contains('│') && !text.contains("+---"));

    let bin = env!("CARGO_BIN_EXE_cljember");
    let out = Command::new(bin)
        .args([
            "code",
            "slice",
            "--symbols",
            "demo.core/inc-val",
            "--output",
            "text",
        ])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success());
    let t = String::from_utf8_lossy(&out.stdout);
    let (g, d, ts) = (
        t.find("## Call Graph").unwrap(),
        t.find("## Definitions").unwrap(),
        t.find("## Related Tests").unwrap(),
    );
    assert!(g < d && d < ts, "{t}");
    let out = Command::new(bin)
        .args([
            "code",
            "slice",
            "--query",
            "parse token",
            "--max-defs",
            "4",
            "--no-tests",
        ])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["Query"], "parse token");
    assert_eq!(j["Graph"].as_array().unwrap().len(), 4);
    for k in ["Terms", "TotalMatched", "Truncated", "Defs", "Tests"] {
        assert!(j.get(k).is_some(), "missing {k}");
    }
    for k in [
        "Namespace",
        "Name",
        "Kind",
        "Params",
        "File",
        "StartLine",
        "EndLine",
        "Score",
        "Callees",
        "Callers",
    ] {
        assert!(j["Graph"][0].get(k).is_some(), "missing Graph.{k}");
    }
    let nf = Command::new(bin)
        .args(["code", "slice", "--symbols", "nope/nothing"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(nf.status.code(), Some(254));
    let nfj: serde_json::Value = serde_json::from_slice(&nf.stdout).unwrap();
    assert_eq!(nfj["Status"], "NOT_FOUND");
    assert_eq!(nfj["NotFound"][0], "nope/nothing");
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
    assert!(text.starts_with("cljember workflow (5 commands"), "{text}");
    let map_at = text.find("cljember project map (").unwrap();
    for cmd in [
        "1. Explore (1 call, no JVM): `cljember code slice --query",
        "2. Keyword dataflow (no JVM): `cljember code trace-key --key",
        "3. Live runtime trace: `cljember repl trace --vars",
        "4. Warm REPL eval: `cljember repl eval-code --code",
        "5. Verify (warm nREPL, never cold `clojure -M:test`): `cljember test run-changed",
    ] {
        let at = text
            .find(cmd)
            .unwrap_or_else(|| panic!("missing {cmd}: {text}"));
        assert!(at < map_at, "workflow must precede the namespace list");
    }
    assert!(text.contains("aliases: :test | paths: src,test)"));
    assert!(text.contains("demo.core (src/demo/core.clj, 23L) [test: demo.core-test] — defs: 5\n"));
    assert!(text.contains(
        "demo.proto (src/demo/proto.cljc, 20L) — protocols: Visitor | multimethods: area | defs: 3\n"
    ));
    assert!(
        !text.contains("demo.core-test ("),
        "test namespaces are not listed"
    );
    for removed in [
        "code outline",
        "code show-def",
        "code find-refs",
        "code search",
    ] {
        assert!(!text.contains(removed), "stale {removed}");
    }
    assert!(text.contains("warm nREPL: ") || text.contains("warm nREPL unavailable"));
    assert!(text.chars().count() <= 4000);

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
    assert!(big.starts_with("cljember workflow (5 commands"), "{big}");
    // Hub namespaces list their key public defs on large repos.
    assert!(
        big.contains("defs: 5 (top: inc-val, multi, "),
        "hub ns lists top defs: {big}"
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

    // Unfocused cognitect test runner after cd -> run-changed (smart scope)
    let cognitect = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {
            "command": "cd /tmp/repo && clojure -M:test -m cognitect.test-runner"
        }
    })
    .to_string();
    let res = evaluate_pre_bash_hook(&cognitect).expect("should deny cold cognitect");
    assert!(res.contains("cljember test run-changed --output table"));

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

// ---------------------------------------------------------------------------------------------
// v0.4: callee expansion, search, structural edits, post-edit hook, smart scope, preload
// ---------------------------------------------------------------------------------------------

#[test]
fn post_edit_hook_reports_only_clojure_syntax_errors() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    let ok = root.join("ok.clj");
    fs::write(&ok, "(ns ok)\n(defn f [x] (str \")\" \\( x))\n").unwrap();
    let bad = root.join("bad.cljc");
    fs::write(&bad, "(ns bad)\n(defn f [x]\n  (let [y x]\n    y)\n").unwrap();
    let md = root.join("notes.md");
    fs::write(&md, "(((").unwrap();
    let payload = |p: &Path| {
        serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_input": {"file_path": p.to_str().unwrap()}
        })
        .to_string()
    };
    assert_eq!(evaluate_post_edit_hook(&payload(&ok)), None);
    assert_eq!(evaluate_post_edit_hook(&payload(&md)), None);
    assert_eq!(
        evaluate_post_edit_hook(&payload(&root.join("missing.clj"))),
        None
    );
    assert_eq!(evaluate_post_edit_hook("not json"), None);
    let res = evaluate_post_edit_hook(&payload(&bad)).expect("diagnostic");
    let v: serde_json::Value = serde_json::from_str(&res).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    let ctx = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.starts_with("Syntax/paren error in "), "{ctx}");
    assert!(ctx.contains("unclosed `(` opened at 2:1"), "{ctx}");
    assert!(
        ctx.contains("balance: ( 3 vs ) 2, [ 2 vs ] 2, { 0 vs } 0"),
        "{ctx}"
    );
    assert!(ctx.ends_with("Fix parentheses before running tests."));

    let bal = delimiter_balance("(a \"(\" ; (\n [b \\] {c}])");
    assert_eq!(bal.counts, [(1, 1), (1, 1), (1, 1)]);
    assert!(bal.unclosed.is_empty() && bal.unexpected.is_empty());

    // CLI: empty stdout (0 tokens) for valid files.
    let bin = env!("CARGO_BIN_EXE_cljember");
    let run = |input: String| {
        use std::io::Write;
        let mut child = Command::new(bin)
            .args(["agent", "hook-post-edit"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let out = run(payload(&ok));
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    let out = run(payload(&bad));
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
}

#[test]
fn smart_scope_selection_and_hub_namespaces() {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(
        select_scoped_tests(TestScope::Smart, s(&["a-test"]), s(&["b-test"])),
        (s(&["a-test"]), s(&[]), s(&["b-test"]))
    );
    assert_eq!(
        select_scoped_tests(TestScope::Smart, s(&[]), s(&["b-test", "c-test"])),
        (s(&[]), s(&["b-test", "c-test"]), s(&[]))
    );
    assert_eq!(
        select_scoped_tests(TestScope::Direct, s(&[]), s(&["b-test"])),
        (s(&[]), s(&[]), s(&["b-test"]))
    );
    assert_eq!(
        select_scoped_tests(TestScope::Affected, s(&["a-test"]), s(&["b-test"])),
        (s(&["a-test"]), s(&["b-test"]), s(&[]))
    );

    let td = TempDir::new().unwrap();
    let root = td.path();
    write_intel_fixture(root);
    let cfg = resolve_project_config(root, &[], &[]).unwrap();
    // demo.core: required by user, other, core-test; demo.proto: by core, user.
    assert_eq!(
        hub_namespaces(root, &cfg, 2),
        vec!["demo.core".to_string(), "demo.proto".to_string()]
    );
    let expr = cljember::daemon::preload_expr(&["demo.core".to_string(), "bad ns)".to_string()]);
    assert!(expr.contains("'[demo.core]"), "{expr}");
    assert!(expr.starts_with("(defonce __cljember-preload (future"));
}

struct StopGuard<'a> {
    bin: &'a str,
    runtime: &'a Path,
    pdir: &'a str,
}

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        let _ = Command::new(self.bin)
            .env("XDG_RUNTIME_DIR", self.runtime)
            .args(["repl", "stop-session", "--project-dir", self.pdir])
            .output();
    }
}

#[test]
fn end_to_end_live_preload_vars_and_smart_fallback() {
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
    let _guard = StopGuard {
        bin,
        runtime: runtime.path(),
        pdir,
    };
    let run = |args: &[&str]| {
        let out = Command::new(bin)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(args)
            .arg("--project-dir")
            .arg(pdir)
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
    fs::write(
        root.join("src/demo/impl.clj"),
        "(ns demo.impl)\n(defn base [] 10)\n",
    )
    .unwrap();
    fs::write(
        root.join("src/demo/mid.clj"),
        "(ns demo.mid (:require [demo.core :as c] [demo.impl :as i]))\n(defn f [x] (+ (i/base) (c/inc-val x)))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/core_test.clj"),
        "(ns demo.core-test (:require [clojure.test :refer [deftest is use-fixtures]] [demo.core :as c]))\n(def fixture-runs (atom 0))\n(use-fixtures :each (fn [t] (swap! fixture-runs inc) (t)))\n(deftest inc-val-test (is (= 2 (c/inc-val 1))))\n(deftest other-test (is (= 1 2)))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/mid_test.clj"),
        "(ns demo.mid-test (:require [clojure.test :refer [deftest is]] [demo.mid :as m]))\n(deftest f-test (is (= 12 (m/f 1))))\n",
    )
    .unwrap();
    git(root, &["init", "-q", "-b", "master"]);
    git(root, &["config", "user.name", "test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "--no-verify", "-m", "init"]);

    // 1. Boot; the daemon preloads the hub namespace `demo.core` in the background.
    let (code, j) = run(&["repl", "warm-up", "--wait", "--timeout-ms", "120000"]);
    assert_eq!(code, Some(0), "{j}");
    let pid = j["Pid"].as_u64().unwrap();
    let port = j["Port"].as_u64().unwrap().to_string();
    // An external (--port) eval awaits the preload without recording a workspace sync, so
    // the hub is provably loaded with the OLD code before the edit below.
    let (_, j) = run(&[
        "repl",
        "eval-code",
        "--port",
        &port,
        "--code",
        "[(contains? (loaded-libs) 'demo.core) (demo.core/inc-val 1)]",
    ]);
    assert_eq!(j["Values"], serde_json::json!(["[true 2]"]), "{j}");

    // 2. Edit the preloaded hub before any other command: --vars must see the NEW code
    //    (first sync reloads files modified after spawn), and run only the named var.
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn inc-val [x] (+ x 100))\n",
    )
    .unwrap();
    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--vars",
        "demo.core-test/inc-val-test",
    ]);
    assert_eq!(code, Some(254), "{j}");
    assert_eq!(j["Session"]["Pid"].as_u64().unwrap(), pid);
    assert_eq!(j["TotalTests"], 1, "{j}");
    assert_eq!(j["TotalFail"], 1, "{j}");
    assert_eq!(
        j["TestResults"][0]["FailingTestSources"][0]["TestName"],
        "inc-val-test"
    );
    assert!(
        j["TestResults"][0]["Output"]
            .as_str()
            .unwrap()
            .contains("Ran 1 tests"),
        "{j}"
    );
    let (_, j) = run(&[
        "repl",
        "eval-code",
        "--code",
        "[(realized? @(resolve 'user/__cljember-preload)) (contains? (loaded-libs) 'demo.core) @demo.core-test/fixture-runs]",
    ]);
    assert_eq!(j["Values"], serde_json::json!(["[true true 1]"]), "{j}");

    // 3. Restore; --vars with several vars runs exactly those (fixtures included).
    fs::write(root.join("src/demo/core.clj"), core_v1).unwrap();
    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--vars",
        "demo.core-test/inc-val-test,demo.core-test/other-test",
    ]);
    assert_eq!(code, Some(254), "{j}");
    assert_eq!(j["TotalTests"], 2, "{j}");
    assert_eq!(j["TotalPass"], 1, "{j}");
    assert_eq!(j["TotalFail"], 1, "{j}");
    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--vars",
        "demo.core-test/inc-val-test",
    ]);
    assert_eq!(code, Some(0), "{j}");
    let (code, j) = run(&["test", "run-namespaces", "--vars", "demo.core-test/nope"]);
    assert_eq!(code, Some(254), "{j}");
    assert!(
        j["TestResults"][0]["Output"]
            .as_str()
            .unwrap()
            .contains("No such test var(s): demo.core-test/nope")
    );

    // 4. Smart default with no direct test (`demo.impl` has no `-test`): falls back to the
    //    affected reverse-dependent tests.
    fs::write(
        root.join("src/demo/impl.clj"),
        "(ns demo.impl)\n(defn base [] 10) ; edited\n",
    )
    .unwrap();
    let (code, j) = run(&["test", "run-changed", "--no-lint"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["ChangedNamespaces"], serde_json::json!(["demo.impl"]));
    assert_eq!(j["DirectTestNamespaces"], serde_json::json!([]));
    assert_eq!(j["SkippedTestNamespaces"], serde_json::json!([]));
    assert_eq!(j["TestResults"][0]["Namespace"], "demo.mid-test");
    assert_eq!(j["TotalPass"], 1);
    // ... while --scope direct stays strict.
    let (code, j) = run(&["test", "run-changed", "--no-lint", "--scope", "direct"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["TestResults"], serde_json::json!([]));
    assert_eq!(
        j["SkippedTestNamespaces"],
        serde_json::json!(["demo.mid-test"])
    );
    assert_eq!(j["Session"]["Pid"].as_u64().unwrap(), pid);
}

#[test]
fn unquote_clojure_string_handles_escapes_and_raw_control_chars() {
    use cljember::runner::{test_wire_budget, unquote_clojure_string};

    let raw = "\"failed\\t1\\t0\\t1\\t0\\n\\u0041 \x1b[31mRED\x1b[0m \\\"quoted\\\" \\\\slash\"";
    assert_eq!(
        unquote_clojure_string(raw),
        "failed\t1\t0\t1\t0\nA \x1b[31mRED\x1b[0m \"quoted\" \\slash"
    );
    assert_eq!(unquote_clojure_string("plain"), "plain");
    // Worst-case pr-str expansion of 8192 UTF-16 chars (quotes/newlines/multibyte) fits comfortably.
    assert!(test_wire_budget(8192, 1) >= 8192 * 4);
    assert!(test_wire_budget(8192, 10) >= 8192 * 4 * 10);
}

#[test]
fn end_to_end_live_verbose_quoted_and_ansi_test_output() {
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
    let _guard = StopGuard {
        bin,
        runtime: runtime.path(),
        pdir,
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
        "(ns demo.core)\n(defn ok? [] true)\n",
    )
    .unwrap();
    // Prints >10 KB of heavily-quoted EDN maps + newlines + raw ANSI escapes to *test-out*.
    // Before v0.4.1, pr-str escaping expanded this past NreplClient's max_bytes+512 wire cap
    // (dropping the nREPL value into a phantom empty error: 1) and serde_json rejected \x1b.
    fs::write(
        root.join("test/demo/verbose_test.clj"),
        r#"(ns demo.verbose-test
  (:require [clojure.test :refer [deftest is with-test-out]]
            [demo.core :as core]))

(deftest verbose-pass-test
  (with-test-out
    (dotimes [i 250]
      (println (str "\u001b[32m{:file \"<stdin>\" :i " i " :msg \"quoted \\\"ok\\\"\"}\u001b[0m"))))
  (is (core/ok?)))
"#,
    )
    .unwrap();
    fs::write(
        root.join("test/demo/verbose_fail_test.clj"),
        r#"(ns demo.verbose-fail-test
  (:require [clojure.test :refer [deftest is with-test-out]]))

(deftest verbose-fail-test
  (with-test-out
    (dotimes [i 250]
      (println (str "\u001b[31m{:file \"<stdin>\" :i " i " :msg \"quoted \\\"err\\\"\"}\u001b[0m"))))
  (is (= 1 2)))
"#,
    )
    .unwrap();

    let run = |args: &[&str]| -> (Option<i32>, String) {
        let out = Command::new(bin)
            .args(args)
            .arg("--project-dir")
            .arg(pdir)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        (out.status.code(), stdout)
    };

    // 1. Passing verbose namespace with quotes + ANSI must NOT become a phantom error.
    let (code, stdout) = run(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "demo.verbose-test",
        "--max-bytes",
        "2048",
    ]);
    let j: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Status"], "OK", "{j}");
    assert_eq!(j["TotalTests"], 1, "{j}");
    assert_eq!(j["TotalPass"], 1, "{j}");
    assert_eq!(j["TotalFail"], 0, "{j}");
    assert_eq!(j["TotalError"], 0, "{j}");

    // 2. Failing verbose namespace in table output must preserve the failing ns name & output.
    let (code, stdout) = run(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "demo.verbose-fail-test",
        "--max-bytes",
        "2048",
        "--output",
        "table",
    ]);
    assert_eq!(code, Some(254), "{stdout}");
    assert!(stdout.contains("0 error"), "{stdout}");
    assert!(stdout.contains("1 fail"), "{stdout}");
    assert!(
        stdout.contains("Test Failure (demo.verbose-fail-test):"),
        "{stdout}"
    );
}

fn init_git_repo(root: &Path) {
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "init"]);
}

#[test]
fn end_to_end_live_deleted_namespace_fails_dependents() {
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
    let _guard = StopGuard {
        bin,
        runtime: runtime.path(),
        pdir,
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
        root.join("src/demo/foo.clj"),
        "(ns demo.foo)\n(defn val [] 42)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/foo_test.clj"),
        "(ns demo.foo-test\n  (:require [clojure.test :refer [deftest is]]\n            [demo.foo :as foo]))\n\n(deftest val-test\n  (is (= 42 (foo/val))))\n",
    )
    .unwrap();
    init_git_repo(root);

    let run = |args: &[&str]| -> (Option<i32>, serde_json::Value) {
        let out = Command::new(bin)
            .args(args)
            .arg("--project-dir")
            .arg(pdir)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let j: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("invalid json ({e}): stdout={stdout:?} stderr={stderr:?}"));
        (out.status.code(), j)
    };

    // Warm the managed daemon and load demo.foo + demo.foo-test.
    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "demo.foo-test",
        "--output",
        "json",
    ]);
    assert_eq!(code, Some(0), "{j}");
    let port = j["Session"]["Port"].as_u64().unwrap().to_string();

    // Delete src/demo/foo.clj via git rm.
    let rm = Command::new("git")
        .current_dir(root)
        .args(["rm", "-q", "src/demo/foo.clj"])
        .output()
        .unwrap();
    assert!(rm.status.success());

    // 1. Managed session must fail (not OK with 0 tests).
    let (code, j) = run(&["test", "run-changed", "--output", "json"]);
    assert_eq!(code, Some(254), "managed session: {j}");
    assert!(
        matches!(j["Status"].as_str(), Some("COMPILE_ERROR" | "TEST_FAILED")),
        "managed session: {j}"
    );

    // 2. Attached --port session (no managed state/sync) must also fail.
    let (code, j) = run(&["test", "run-changed", "--port", &port, "--output", "json"]);
    assert_eq!(code, Some(254), "port session: {j}");
    assert!(
        matches!(j["Status"].as_str(), Some("COMPILE_ERROR" | "TEST_FAILED")),
        "port session: {j}"
    );
}

#[test]
fn end_to_end_live_renamed_namespace_fails_dependents() {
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
    let _guard = StopGuard {
        bin,
        runtime: runtime.path(),
        pdir,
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
        root.join("src/demo/foo.clj"),
        "(ns demo.foo)\n(defn val [] 42)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/foo_test.clj"),
        "(ns demo.foo-test\n  (:require [clojure.test :refer [deftest is]]\n            [demo.foo :as foo]))\n\n(deftest val-test\n  (is (= 42 (foo/val))))\n",
    )
    .unwrap();
    init_git_repo(root);

    let run = |args: &[&str]| -> (Option<i32>, serde_json::Value) {
        let out = Command::new(bin)
            .args(args)
            .arg("--project-dir")
            .arg(pdir)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let j: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("invalid json ({e}): stdout={stdout:?} stderr={stderr:?}"));
        (out.status.code(), j)
    };

    // Warm the managed daemon and load demo.foo + demo.foo-test.
    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "demo.foo-test",
        "--output",
        "json",
    ]);
    assert_eq!(code, Some(0), "{j}");
    let port = j["Session"]["Port"].as_u64().unwrap().to_string();

    // Rename src/demo/foo.clj -> src/demo/bar.clj with (ns demo.bar), leaving foo_test stale.
    let mv = Command::new("git")
        .current_dir(root)
        .args(["mv", "src/demo/foo.clj", "src/demo/bar.clj"])
        .output()
        .unwrap();
    assert!(mv.status.success());
    fs::write(
        root.join("src/demo/bar.clj"),
        "(ns demo.bar)\n(defn val [] 42)\n",
    )
    .unwrap();

    // 1. Attached --port session (no managed sync baseline) must remove old ns and fail dependents.
    let (code, j) = run(&["test", "run-changed", "--port", &port, "--output", "json"]);
    assert_eq!(code, Some(254), "port session: {j}");
    assert!(
        matches!(j["Status"].as_str(), Some("COMPILE_ERROR" | "TEST_FAILED")),
        "port session: {j}"
    );

    // 2. Managed session must also fail.
    let (code, j) = run(&["test", "run-changed", "--output", "json"]);
    assert_eq!(code, Some(254), "managed session: {j}");
    assert!(
        matches!(j["Status"].as_str(), Some("COMPILE_ERROR" | "TEST_FAILED")),
        "managed session: {j}"
    );
}

#[test]
fn git_changed_files_in_subdirectory_project_map_to_namespaces() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    let sub = root.join("sub");
    fs::create_dir_all(sub.join("src/a/ü")).unwrap();
    fs::create_dir_all(root.join("other/src")).unwrap();
    fs::write(sub.join("deps.edn"), r#"{:paths ["src"]}"#).unwrap();
    fs::write(sub.join("src/a/b.clj"), "(ns a.b)\n(def x 1)\n").unwrap();
    fs::write(sub.join("src/a/old.clj"), "(ns a.old)\n").unwrap();
    fs::write(root.join("other/src/c.clj"), "(ns c)\n").unwrap();
    // Absolute and relative --paths entries normalize to project-relative paths.
    let abs_b = sub.join("src/a/b.clj").to_string_lossy().to_string();
    let abs_u = sub.join("src/a/ü/x.clj").to_string_lossy().to_string();
    let normalized = cljember::runner::normalize_explicit_paths(
        &sub,
        &[abs_b, abs_u, "./src/a/b.clj".to_string()],
    );
    assert_eq!(
        normalized,
        vec![
            "src/a/b.clj".to_string(),
            "src/a/ü/x.clj".to_string(),
            "src/a/b.clj".to_string(),
        ]
    );

    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    init_git_repo(root);

    // Edit sub/src/a/b.clj, add non-ASCII sub/src/a/ü/x.clj, rename sub/src/a/old.clj, and edit outside sub/.
    fs::write(sub.join("src/a/b.clj"), "(ns a.b)\n(def x 2)\n").unwrap();
    fs::write(sub.join("src/a/ü/x.clj"), "(ns a.ü.x)\n").unwrap();
    fs::write(root.join("other/src/c.clj"), "(ns c)\n(def y 1)\n").unwrap();
    let mv = Command::new("git")
        .current_dir(root)
        .args(["mv", "sub/src/a/old.clj", "sub/src/a/new_ns.clj"])
        .output()
        .unwrap();
    assert!(mv.status.success());

    let (changed, deleted) = cljember::runner::detect_git_changed_files(&sub).unwrap();
    assert_eq!(
        changed,
        vec![
            "src/a/b.clj".to_string(),
            "src/a/new_ns.clj".to_string(),
            "src/a/ü/x.clj".to_string(),
        ]
    );
    assert_eq!(deleted, vec!["src/a/old.clj".to_string()]);

    let cfg = resolve_project_config(&sub, &[], &[]).unwrap();
    let graph =
        cljember::ns_graph::scan_project_graph(&sub, &cfg.active_paths, &cfg.exclude_test_ns)
            .unwrap();
    assert_eq!(
        graph.ns_by_rel_path.get("src/a/b.clj").map(String::as_str),
        Some("a.b")
    );
    assert_eq!(
        graph
            .ns_by_rel_path
            .get("src/a/ü/x.clj")
            .map(String::as_str),
        Some("a.ü.x")
    );
}

#[test]
fn kill_decision_ignores_reused_pid() {
    let bin = env!("CARGO_BIN_EXE_cljember");
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::write(root.join("deps.edn"), r#"{:paths ["src"]}"#).unwrap();
    let runtime = TempDir::new().unwrap();
    let rdir = runtime.path().join("cljember");
    fs::create_dir_all(&rdir).unwrap();

    let (canon, hash) = cljember::daemon::project_hash(root).unwrap();
    let state_path = rdir.join(format!("{hash}.json"));

    let sleeper = Command::new("sleep").arg("60").spawn().unwrap();
    struct KillChild(std::process::Child);
    impl Drop for KillChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut guard = KillChild(sleeper);
    let pid = guard.0.id();

    let fake_state = serde_json::json!({
        "project_dir": canon.to_string_lossy(),
        "pid": pid,
        "pid_start_time": "0-mismatch",
        "port": 1,
        "aliases": [],
        "manifest_hash": "deadbeef",
        "started_at_ms": 1,
        "last_used_ms": 1,
        "idle_ttl_sec": 60,
        "log_path": rdir.join(format!("{hash}.log")).to_string_lossy(),
        "touch_path": rdir.join(format!("{hash}.touch")).to_string_lossy(),
    });
    let fake_json = serde_json::to_string_pretty(&fake_state).unwrap();
    fs::write(&state_path, &fake_json).unwrap();

    // 1. stop-session must ignore the reused PID and remove the stale state file.
    let out = Command::new(bin)
        .args(["repl", "stop-session", "--output", "json"])
        .arg("--project-dir")
        .arg(root)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stop-session failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        j["Stopped"], false,
        "should not report stopping a reused PID: {j}"
    );
    assert!(
        guard.0.try_wait().unwrap().is_none(),
        "unrelated process with reused PID must remain alive after stop-session"
    );
    assert!(!state_path.exists(), "stale state file should be removed");

    // 2. ensure_session / classify_managed must also ignore the reused PID (even with --fresh-session).
    fs::write(&state_path, &fake_json).unwrap();
    let _ = Command::new(bin)
        .args(["repl", "eval-code", "--code", "1", "--fresh-session"])
        .arg("--project-dir")
        .arg(root)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(
        guard.0.try_wait().unwrap().is_none(),
        "unrelated process with reused PID must remain alive after ensure_session"
    );
    assert!(
        !state_path.exists(),
        "stale state file should be removed by classify_managed"
    );
}

#[test]
fn end_to_end_live_sessions_closed_and_timeouts_interrupted() {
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

    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"]
            :deps {org.clojure/clojure {:mvn/version "1.12.0"}}
            :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(
        root.join("src/demo/ok.clj"),
        "(ns demo.ok)\n(defn one [] 1)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/ok_test.clj"),
        "(ns demo.ok-test (:require [clojure.test :refer [deftest is]] [demo.ok :as ok]))\n(deftest ok-test (is (= 1 (ok/one))))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/loop_test.clj"),
        "(ns demo.loop-test (:require [clojure.test :refer [deftest is]]))\n(def running? (atom false))\n(deftest runaway-test\n  (reset! running? true)\n  (try\n    (loop []\n      (Thread/sleep 50)\n      (recur))\n    (finally\n      (reset! running? false)))\n  (is true))\n",
    )
    .unwrap();

    struct StopDaemon<'a>(&'a str, &'a Path, &'a Path);
    impl Drop for StopDaemon<'_> {
        fn drop(&mut self) {
            let _ = Command::new(self.0)
                .args(["repl", "stop-session", "--project-dir"])
                .arg(self.1)
                .env("XDG_RUNTIME_DIR", self.2)
                .output();
        }
    }
    let _stop = StopDaemon(bin, root, runtime.path());

    // Warm up the managed daemon synchronously and get its port.
    let warm = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--code",
            "1",
            "--output",
            "json",
            "--project-dir",
        ])
        .arg(root)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert!(
        warm.status.success(),
        "initial eval-code failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    let (_, hash) = cljember::daemon::project_hash(root).unwrap();
    let state_json: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(runtime.path().join("cljember").join(format!("{hash}.json"))).unwrap(),
    )
    .unwrap();
    let port = state_json["port"].as_u64().unwrap() as u16;

    let count_sessions = |port: u16| -> usize {
        use cljember::bencode::{Value, decode_from_reader};
        use std::collections::BTreeMap;
        use std::io::{BufReader, Write};
        use std::net::TcpStream;
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let mut msg = BTreeMap::new();
        msg.insert("op".to_string(), Value::str_val("ls-sessions"));
        msg.insert("id".to_string(), Value::str_val("ls-1"));
        let mut buf = Vec::new();
        Value::Dict(msg).encode(&mut buf);
        writer.write_all(&buf).unwrap();
        writer.flush().unwrap();
        let resp = decode_from_reader(&mut reader).unwrap();
        resp.as_dict()
            .and_then(|d| d.get("sessions"))
            .and_then(Value::as_list)
            .map(|l| l.len())
            .unwrap_or(0)
    };

    let before = count_sessions(port);
    for _ in 0..5 {
        let out = Command::new(bin)
            .args([
                "test",
                "run-namespaces",
                "--namespaces",
                "demo.ok-test",
                "--output",
                "json",
                "--project-dir",
            ])
            .arg(root)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "run-namespaces failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let after = count_sessions(port);
    assert_eq!(
        before, after,
        "cloned nREPL sessions should be closed after run-namespaces (before={before}, after={after})"
    );

    // Runaway looping test with a short timeout must fail and be interrupted.
    let timed_out = Command::new(bin)
        .args([
            "test",
            "run-namespaces",
            "--namespaces",
            "demo.loop-test",
            "--timeout-ms",
            "1500",
            "--output",
            "json",
            "--project-dir",
        ])
        .arg(root)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert_eq!(
        timed_out.status.code(),
        Some(255),
        "timed-out eval should keep existing exit code 255; stdout={} stderr={}",
        String::from_utf8_lossy(&timed_out.stdout),
        String::from_utf8_lossy(&timed_out.stderr)
    );

    std::thread::sleep(std::time::Duration::from_millis(400));
    let check = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--code",
            "@demo.loop-test/running?",
            "--output",
            "json",
            "--project-dir",
        ])
        .arg(root)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "eval-code check failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    let check_json: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(
        check_json["Values"][0].as_str(),
        Some("false"),
        "timed-out test loop should have been interrupted: {check_json}"
    );
    assert_eq!(
        count_sessions(port),
        before,
        "sessions should remain closed even after an interrupted timeout"
    );
}

#[test]
fn end_to_end_live_removed_cross_ns_defmethod_is_removed() {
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

    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"]
            :deps {org.clojure/clojure {:mvn/version "1.12.0"}}
            :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();

    fs::write(
        root.join("src/demo/proto.clj"),
        "(ns demo.proto)\n(defmulti area :type)\n",
    )
    .unwrap();
    fs::write(
        root.join("src/demo/user.clj"),
        "(ns demo.user (:require [demo.proto :as dp :refer [area]]))\n(defmethod dp/area :triangle [{:keys [b h]}] (/ (* b h) 2))\n(defmethod area :square [{:keys [s]}] (* s s))\n(defn tag [] :v1)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/user_test.clj"),
        "(ns demo.user-test (:require [clojure.test :refer [deftest is]] [demo.proto :as dp] [demo.user]))\n(deftest methods-work\n  (is (= 6 (dp/area {:type :triangle :b 3 :h 4})))\n  (is (= 9 (dp/area {:type :square :s 3}))))\n",
    )
    .unwrap();

    init_git_repo(root);

    let pdir = root.to_str().unwrap();
    let _guard = StopGuard {
        bin,
        runtime: runtime.path(),
        pdir,
    };

    // Initial run loads demo.proto, demo.user, and demo.user-test; both defmethods work.
    let run1 = Command::new(bin)
        .args([
            "test",
            "run-namespaces",
            "--namespaces",
            "demo.user-test",
            "--output",
            "json",
            "--project-dir",
            pdir,
        ])
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert!(
        run1.status.success(),
        "initial run-namespaces failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run1.stdout),
        String::from_utf8_lossy(&run1.stderr)
    );

    // Now remove both cross-namespace defmethods (qualified `dp/area` and referred `area`)
    // and update the test to assert both now throw IllegalArgumentException.
    fs::write(
        root.join("src/demo/user.clj"),
        "(ns demo.user (:require [demo.proto :as dp :refer [area]]))\n(defn tag [] :v2)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/user_test.clj"),
        "(ns demo.user-test (:require [clojure.test :refer [deftest is]] [demo.proto :as dp] [demo.user]))\n(deftest methods-removed\n  (is (thrown? IllegalArgumentException (dp/area {:type :triangle :b 3 :h 4})))\n  (is (thrown? IllegalArgumentException (dp/area {:type :square :s 3}))))\n",
    )
    .unwrap();

    let run2 = Command::new(bin)
        .args([
            "test",
            "run-changed",
            "--output",
            "json",
            "--project-dir",
            pdir,
        ])
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    let stdout2 = String::from_utf8_lossy(&run2.stdout);
    let stderr2 = String::from_utf8_lossy(&run2.stderr);
    assert!(
        run2.status.success(),
        "run-changed after removing cross-ns defmethods should pass; stdout={stdout2} stderr={stderr2}"
    );
    let j2: serde_json::Value = serde_json::from_slice(&run2.stdout).unwrap();
    assert_eq!(j2["Status"], "OK", "expected OK after removal: {j2}");
}

#[test]
fn end_to_end_live_repl_trace_records_calls_args_returns_and_exceptions() {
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
    let _guard = StopGuard {
        bin,
        runtime: runtime.path(),
        pdir,
    };
    let run = |args: &[&str]| {
        let out = Command::new(bin)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(args)
            .arg("--project-dir")
            .arg(pdir)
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
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"] :deps {org.clojure/clojure {:mvn/version "1.12.0"}}}"#,
    )
    .unwrap();
    let calc = "(ns demo.calc)\n\
(defn sq [x] (* x x))\n\
(defn sum-sq [xs] (reduce + (map sq xs)))\n\
(defn boom [x] (if (neg? x) (throw (ex-info \"negative\" {:x x})) x))\n\
(defn safe [x] (try (boom x) (catch Exception _ :caught)))\n\
(defn printed [] (pr-str (range 100)))\n\
(defn lazy-printed [] (map pr-str [(range 100)]))\n";
    fs::write(root.join("src/demo/calc.clj"), calc).unwrap();

    // Nested calls: depth, args, and return values in call order.
    let (code, j) = run(&[
        "repl",
        "trace",
        "--vars",
        "demo.calc/sum-sq,demo.calc/sq",
        "--code",
        "(demo.calc/sum-sq [1 2 3])",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Status"], "OK");
    assert_eq!(j["Result"], "14");
    assert_eq!(j["TotalCalls"], 4);
    assert_eq!(j["RecordedCalls"], 4);
    assert_eq!(j["Truncated"], false);
    let c0 = &j["Calls"][0];
    assert_eq!(
        (
            &c0["Seq"],
            &c0["Depth"],
            &c0["Var"],
            &c0["Args"],
            &c0["Ret"]
        ),
        (
            &serde_json::json!(1),
            &serde_json::json!(0),
            &serde_json::json!("demo.calc/sum-sq"),
            &serde_json::json!("([1 2 3])"),
            &serde_json::json!("14")
        )
    );
    let c1 = &j["Calls"][1];
    assert_eq!(
        (&c1["Var"], &c1["Depth"]),
        (&serde_json::json!("demo.calc/sq"), &serde_json::json!(1))
    );
    assert_eq!(
        (&c1["Args"], &c1["Ret"]),
        (&serde_json::json!("(1)"), &serde_json::json!("1"))
    );
    assert!(c1["DurationUs"].is_u64());

    // A caught inner exception is recorded on the inner call; the outer call returns.
    let (code, j) = run(&[
        "repl",
        "trace",
        "--vars",
        "demo.calc/safe",
        "--vars",
        "demo.calc/boom",
        "--code",
        "(demo.calc/safe -1)",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Result"], ":caught");
    assert_eq!(j["Calls"][0]["Var"], "demo.calc/safe");
    assert_eq!(j["Calls"][0]["Ret"], ":caught");
    assert_eq!(j["Calls"][1]["Var"], "demo.calc/boom");
    assert!(j["Calls"][1].get("Ret").is_none());
    assert!(
        j["Calls"][1]["Exception"]
            .as_str()
            .unwrap()
            .contains("negative"),
        "{j}"
    );

    // Uncaught exception: EVAL_ERROR (254) with the calls so far; vars are restored.
    let (code, j) = run(&[
        "repl",
        "trace",
        "--vars",
        "demo.calc/boom",
        "--code",
        "(demo.calc/boom 1) (demo.calc/boom -2)",
    ]);
    assert_eq!(code, Some(254), "{j}");
    assert_eq!(j["Status"], "EVAL_ERROR");
    assert!(j["Exception"].as_str().unwrap().contains("negative"), "{j}");
    assert_eq!(j["TotalCalls"], 2);
    assert_eq!(j["Calls"][0]["Ret"], "1");
    let (code, j) = run(&[
        "repl",
        "eval-code",
        "--code",
        "[(demo.calc/boom 5) (.getName (class demo.calc/boom))]",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Values"][0], "[5 \"demo.calc$boom\"]");

    // Print bindings apply only to trace serialization, never inside the traced function.
    let (code, j) = run(&[
        "repl",
        "trace",
        "--vars",
        "demo.calc/printed",
        "--max-length",
        "5",
        "--code",
        "(count (read-string (demo.calc/printed)))",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Result"], "100");
    assert!(
        j["Calls"][0]["Ret"].as_str().unwrap().contains("97 98 99)"),
        "{j}"
    );
    // Lazy return values are realized outside the print bindings, too.
    let (code, j) = run(&[
        "repl",
        "trace",
        "--vars",
        "demo.calc/lazy-printed",
        "--max-length",
        "5",
        "--code",
        "(count (read-string (first (demo.calc/lazy-printed))))",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Result"], "100", "{j}");
    let out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "trace",
            "--vars",
            "demo.calc/sq",
            "--ns",
            "a(b",
            "--code",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(252));

    // A missing var is an EVAL_ERROR; --max-calls bounds the recorded calls.
    let (code, j) = run(&["repl", "trace", "--vars", "demo.calc/nope", "--code", "1"]);
    assert_eq!(code, Some(254), "{j}");
    assert!(
        j["Exception"].as_str().unwrap().contains("No such var"),
        "{j}"
    );
    let (code, j) = run(&[
        "repl",
        "trace",
        "--vars",
        "demo.calc/sq",
        "--max-calls",
        "2",
        "--code",
        "(mapv demo.calc/sq (range 5))",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Result"], "[0 1 4 9 16]");
    assert_eq!(
        (j["TotalCalls"].as_u64(), j["RecordedCalls"].as_u64()),
        (Some(5), Some(2))
    );
    assert_eq!(j["Truncated"], true);

    // --ns evaluates in that namespace; edited files are reloaded before tracing.
    fs::write(
        root.join("src/demo/calc.clj"),
        calc.replace("(* x x)", "(* x x x)"),
    )
    .unwrap();
    let (code, j) = run(&[
        "repl",
        "trace",
        "--ns",
        "demo.calc",
        "--vars",
        "demo.calc/sq",
        "--code",
        "(sum-sq [2])",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Result"], "8");
    assert!(
        j["ReloadedNamespaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == "demo.calc"),
        "{j}"
    );

    // Table output: indented trace lines.
    let out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "trace",
            "--vars",
            "demo.calc/sum-sq,demo.calc/sq",
            "--code",
            "(demo.calc/sum-sq [1 2])",
            "--output",
            "table",
            "--project-dir",
            pdir,
        ])
        .output()
        .unwrap();
    let t = String::from_utf8_lossy(&out.stdout);
    assert!(t.starts_with("STATUS: OK\nSession: "), "{t}");
    assert!(t.contains("\n#1 [d=0, "), "{t}");
    assert!(t.contains("demo.calc/sum-sq ([1 2]) => 9\n"), "{t}");
    assert!(
        t.contains("\n  #2 [d=1, ") && t.contains("demo.calc/sq (1) => 1\n"),
        "{t}"
    );
    assert!(t.contains("Result: 9\n"), "{t}");
}

#[test]
fn runtime_dir_rejects_foreign_or_world_writable_dir() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct RestoreEnvAndCleanup {
        prev_xdg: Option<std::ffi::OsString>,
        fallback_base: PathBuf,
    }
    impl Drop for RestoreEnvAndCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.fallback_base);
            let _ = fs::remove_file(&self.fallback_base);
            match &self.prev_xdg {
                Some(v) => unsafe { std::env::set_var("XDG_RUNTIME_DIR", v) },
                None => unsafe { std::env::remove_var("XDG_RUNTIME_DIR") },
            }
        }
    }

    let uid = unsafe { libc::getuid() };
    let fallback_base = PathBuf::from(format!("/tmp/cljember-runtime-{uid}"));
    let _cleanup = RestoreEnvAndCleanup {
        prev_xdg: std::env::var_os("XDG_RUNTIME_DIR"),
        fallback_base: fallback_base.clone(),
    };
    unsafe { std::env::remove_var("XDG_RUNTIME_DIR") };

    // Pre-create fallback dir with world-writable permissions (0777).
    let _ = fs::remove_dir_all(&fallback_base);
    let _ = fs::remove_file(&fallback_base);
    let fallback_sub = fallback_base.join("cljember");
    fs::create_dir_all(&fallback_sub).unwrap();
    fs::set_permissions(&fallback_base, fs::Permissions::from_mode(0o777)).unwrap();
    fs::set_permissions(&fallback_sub, fs::Permissions::from_mode(0o777)).unwrap();

    let res = cljember::daemon::runtime_dir();
    assert!(
        res.is_err(),
        "runtime_dir() must reject world-writable fallback dir, got: {res:?}"
    );

    // Pre-create fallback base as a symlink to a tempdir: must also be rejected.
    fs::remove_dir_all(&fallback_base).unwrap();
    let target = TempDir::new().unwrap();
    std::os::unix::fs::symlink(target.path(), &fallback_base).unwrap();
    let sym_res = cljember::daemon::runtime_dir();
    assert!(
        sym_res.is_err(),
        "runtime_dir() must reject symlink fallback dir, got: {sym_res:?}"
    );

    // Fresh fallback creation must succeed with mode 0700 on both dirs.
    fs::remove_file(&fallback_base).unwrap();
    let ok_dir = cljember::daemon::runtime_dir().expect("fresh fallback runtime_dir should work");
    assert_eq!(ok_dir, fallback_sub);
    let base_mode = fs::symlink_metadata(&fallback_base)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let sub_mode = fs::symlink_metadata(&fallback_sub)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(base_mode, 0o700, "fallback base should be 0700");
    assert_eq!(sub_mode, 0o700, "fallback sub dir should be 0700");
}

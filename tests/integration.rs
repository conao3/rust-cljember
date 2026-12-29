use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use cljember::bencode::{Value, decode_from_reader};
use cljember::cli::evaluate_post_edit_hook;
use cljember::code_intel::{
    SliceOptions, analyze_source, delimiter_balance, failing_test_names, failing_test_snippets,
    hub_namespaces, render_repo_context, render_slice_text, scan_project, slice_in,
    syntax_error_report,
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

static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
fn jvm_reader_conditionals_keep_graph_and_code_slice_in_agreement() {
    let src = r#"
(ns demo.platform
  (:require #?(:default [demo.default :as d]
               :clj [demo.late-clj :as late])
            #?@(:cljs [[demo.js]]
                :clj [[demo.jvm :as j]
                      #?(:clj [demo.inner :as i])
                      [demo.keywords :as-alias k]])))
#?(:clj #?(:default (defn selected [] [::k/marker (d/f) (j/f) (i/f)])
           :clj (defn ignored [] (late/f))))
#?(:cljs (deftest js-only))
"#;
    let graph = parse_clojure_file(Path::new("src/demo/platform.cljc"), src)
        .unwrap()
        .unwrap();
    let intel = analyze_source("src/demo/platform.cljc", src)
        .unwrap()
        .unwrap();
    assert_eq!(
        graph.requires,
        ["demo.default", "demo.inner", "demo.jvm"]
            .map(String::from)
            .into()
    );
    assert_eq!(
        intel
            .requires
            .iter()
            .filter(|spec| !spec.alias_only)
            .map(|spec| spec.ns.as_str())
            .collect::<BTreeSet<_>>(),
        graph.requires.iter().map(String::as_str).collect()
    );
    assert_eq!(intel.aliases["k"], "demo.keywords");
    assert_eq!(
        graph.defs.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["selected"]
    );
    assert_eq!(intel.defs[0].name, "selected");
    assert_eq!(intel.defs.len(), 1);
    assert!(!graph.has_tests);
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
        "1. Explore (no JVM): `cljember code slice --query",
        "2. Eval (warm REPL): `cljember repl eval-code --code",
        "3. Verify (warm nREPL): `cljember test run-changed --output table`",
        "cljember test run-namespaces --namespaces <ns> [--vars <ns/test>] --output table",
        "native `Edit`/`Write`",
    ] {
        assert!(stdout.contains(cmd), "missing {cmd}: {stdout}");
    }
    assert!(stdout.contains("3 commands"), "{stdout}");
    for removed in [
        "code trace-key",
        "repl trace",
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
        "Write|Edit|Bash"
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

    // The `code` group exposes exactly `slice`; `repl` has no `trace`; pruned commands exit 252.
    let code_help = Command::new(bin).args(["code", "--help"]).output().unwrap();
    assert!(code_help.status.success());
    let code_help = String::from_utf8_lossy(&code_help.stdout);
    assert!(code_help.contains("slice"));
    for removed in [
        "trace-key",
        "search",
        "outline",
        "show-def",
        "find-refs",
        "replace-def",
    ] {
        let out = Command::new(bin).args(["code", removed]).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(252),
            "code {removed} must be removed"
        );
        assert!(!code_help.contains(removed), "{code_help}");
    }
    let out = Command::new(bin)
        .args(["code", "trace-key", "--key", ":k"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(252));
    let repl_help = Command::new(bin).args(["repl", "--help"]).output().unwrap();
    let repl_help = String::from_utf8_lossy(&repl_help.stdout);
    for sub in ["warm-up", "eval-code", "list-sessions", "stop-session"] {
        assert!(repl_help.contains(sub), "missing repl {sub}: {repl_help}");
    }
    assert!(!repl_help.contains("trace"), "{repl_help}");
    let out = Command::new(bin)
        .args(["repl", "trace", "--vars", "a/b", "--code", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(252));
    // `run-namespaces` accepts --all (or --vars) instead of --namespaces, and nothing else.
    let rn_help = Command::new(bin)
        .args(["test", "run-namespaces", "--help"])
        .output()
        .unwrap();
    let rn_help = String::from_utf8_lossy(&rn_help.stdout);
    for flag in ["--all", "--exclude-namespaces", "--force-reload", "--vars"] {
        assert!(rn_help.contains(flag), "missing {flag}: {rn_help}");
    }
    let out = Command::new(bin)
        .args(["test", "run-namespaces"])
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

    // Edit demo.core (leaves demo.unrelated-test untouched: it would fail if erroneously selected!)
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
    assert_eq!(should_recycle_on_tree_change(&commit, 10), None);

    // `git restore` of one file: incremental reload.
    let restore = TreeSyncDiff {
        changed_files: files(1),
        ..Default::default()
    };
    assert_eq!(should_recycle_on_tree_change(&restore, 10), None);

    // Normal edits of several files on the same HEAD (below the bulk threshold).
    let edits = TreeSyncDiff {
        changed_files: files(9),
        ..Default::default()
    };
    assert_eq!(should_recycle_on_tree_change(&edits, 10), None);

    // `git checkout` removing a namespace.
    let removed = TreeSyncDiff {
        deleted_files: files(1),
        head_changed: true,
        ..Default::default()
    };
    assert!(should_recycle_on_tree_change(&removed, 10).is_some());

    // Bulk change (>= threshold files) on an unchanged HEAD (formatter run, `git stash`): the
    // JVM stays warm and the files reload incrementally.
    let bulk = TreeSyncDiff {
        changed_files: files(10),
        ..Default::default()
    };
    assert_eq!(should_recycle_on_tree_change(&bulk, 10), None);

    // The same bulk change together with a HEAD move (branch switch, rebase, pull) recycles.
    let bulk_switch = TreeSyncDiff {
        changed_files: files(10),
        head_changed: true,
        ..Default::default()
    };
    assert!(should_recycle_on_tree_change(&bulk_switch, 10).is_some());
    // `.cljember.edn` `:recycle-threshold` moves the boundary; `0` disables the bulk rule.
    assert_eq!(should_recycle_on_tree_change(&bulk_switch, 11), None);
    assert!(should_recycle_on_tree_change(&bulk_switch, 3).is_some());
    assert_eq!(should_recycle_on_tree_change(&bulk_switch, 0), None);

    // `git checkout` modifying a defprotocol.
    let proto = TreeSyncDiff {
        changed_files: files(1),
        head_changed: true,
        protocol_or_type_changed: true,
        ..Default::default()
    };
    assert!(should_recycle_on_tree_change(&proto, 10).is_some());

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
    assert_eq!(should_recycle_on_tree_change(&same, 10), None);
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
    // `stub-fn` exists only in the skipped kondo export: the fuzzy fallback lists the small
    // namespace's real definitions instead, never the export stub.
    let stub = Command::new(bin)
        .args(["code", "slice", "--symbols", "demo.core/stub-fn"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    let j: serde_json::Value = serde_json::from_slice(&stub.stdout).unwrap();
    assert!(
        j["Fuzzy"][0]
            .as_str()
            .unwrap()
            .starts_with("demo.core/stub-fn -> "),
        "{j}"
    );
    assert!(
        j["Graph"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n["File"] == "src/demo/core.clj"),
        "{j}"
    );
    let missing = Command::new(bin)
        .args(["code", "slice", "--symbols", "nope.ns/zz"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(254));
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
fn code_slice_keyword_flow_classifies_writes_reads_dispatches_and_destructuring() {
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
    let intel = scan_project(root, &cfg).unwrap();
    let slice = |q: &str| {
        slice_in(
            &intel,
            &SliceOptions {
                query: Some(q.to_string()),
                max_defs: 10,
                max_bytes: 24576,
                depth: 1,
                with_tests: true,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let t = std::time::Instant::now();
    let r = slice(":callstack");
    let elapsed = t.elapsed();
    assert_eq!(r.keyword_flow.len(), 1);
    let f = &r.keyword_flow[0];
    assert_eq!(f.key, ":callstack");
    // Test namespaces are never part of the flow.
    assert_eq!(
        (f.write_count, f.read_count, f.dispatch_count, f.other_count),
        (4, 7, 2, 1),
        "{f:#?}"
    );
    let roles: Vec<(&str, &str)> = f
        .hits
        .iter()
        .map(|h| (h.role.as_str(), h.def_name.as_str()))
        .collect();
    // Writes, then dispatches, then reads, capped at 12 (`other` never listed).
    assert_eq!(
        roles,
        vec![
            ("write", "make"),
            ("write", "push"),
            ("write", "deep"),
            ("write", "handle :callstack"),
            ("dispatch", "handle :callstack"),
            ("dispatch", "route"),
            ("read", "top"),
            ("read", "size"),
            ("read", "size2"),
            ("read", "peek-it"),
            ("read", "path"),
            ("read", "thread"),
        ],
        "{f:#?}"
    );
    assert!(f.hits.iter().all(|h| h.namespace == "demo.flow"));
    let size = f.hits.iter().find(|h| h.def_name == "size").unwrap();
    assert_eq!(
        (size.line, size.snippet.as_str()),
        (18, "(defn size [{:keys [callstack]}]")
    );
    assert!(elapsed.as_millis() < 500, "slice took {elapsed:?}");
    // Writers of the key are boosted to the top of the seeds.
    assert_eq!(r.graph.len(), 10);
    let top: Vec<&str> = r.graph.iter().take(4).map(|n| n.name.as_str()).collect();
    for w in ["make", "push", "deep"] {
        assert!(top.contains(&w), "writer {w} boosted: {top:?}");
    }

    // Qualified keys: `:demo.flow/callstack`, `::callstack`, and `{:demo.flow/keys [..]}`.
    let q = slice(":demo.flow/callstack");
    let q_roles: Vec<(&str, &str)> = q.keyword_flow[0]
        .hits
        .iter()
        .map(|h| (h.role.as_str(), h.def_name.as_str()))
        .collect();
    assert_eq!(q_roles, vec![("write", "qualified"), ("read", "qk")]);
    // Plain terms produce no keyword flow; several keys share the 12-hit section.
    assert!(slice("callstack").keyword_flow.is_empty());
    let two = slice(":callstack :depth");
    assert_eq!(two.keyword_flow.len(), 2);
    assert_eq!(two.keyword_flow[1].key, ":depth");
    assert_eq!(two.keyword_flow[1].write_count, 1);
    assert!(two.keyword_flow[0].hits.len() <= 6);
    // `--ns` scoping applies to the flow.
    let scoped = slice_in(
        &intel,
        &SliceOptions {
            query: Some(":callstack".to_string()),
            ns_prefix: Some("demo.core".to_string()),
            max_defs: 10,
            max_bytes: 24576,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(scoped.keyword_flow[0].write_count, 0);

    let text = render_slice_text(&r);
    let flow_at = text.find("\n## Keyword Flow\n").expect("flow section");
    let graph_at = text.find("\n## Call Graph\n").unwrap();
    assert!(flow_at < graph_at, "{text}");
    assert!(
        text.contains(
            "\n## Keyword Flow\n:callstack (write 4, read 7, dispatch 2, other 1)\n  write    demo.flow/make (src/demo/flow.clj:L5) {:callstack [x] :depth 0})\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("  dispatch demo.flow/handle :callstack (src/demo/flow.clj:L35) "),
        "{text}"
    );

    let bin = env!("CARGO_BIN_EXE_cljember");
    let out = Command::new(bin)
        .args(["code", "slice", "--query", "push :callstack"])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success());
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["KeywordFlow"][0]["Key"], ":callstack");
    assert_eq!(j["KeywordFlow"][0]["WriteCount"], 4);
    assert_eq!(j["KeywordFlow"][0]["Hits"][0]["Role"], "write");
    assert!(j["KeywordFlow"][0]["Hits"][0].get("DefStartLine").is_none());
    assert_eq!(j["Graph"][0]["Name"], "push");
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

    // Oversized callees are windowed (header + omitted-range marker) with the full range noted.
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
    assert!(giant.windowed && !giant.truncated);
    assert!(giant.source.len() <= 2048, "{}", giant.source.len());
    assert!(
        giant
            .source
            .starts_with("L2: (defn giant []\nL3:   (println 0)\n")
    );
    assert!(
        giant.source.ends_with(
            ";; ... [L17-L303 omitted; 302 lines total; pass --symbols demo.huge/giant for full body]"
        ),
        "{}",
        giant.source
    );
    // One explicit symbol prints in full (every line numbered), replacing `sed -n`.
    let full = slice_in(&intel, &syms(&["demo.huge/giant"])).unwrap();
    assert_eq!(full.defs[0].name, "giant");
    assert!(!full.defs[0].windowed && !full.defs[0].truncated);
    assert_eq!(full.defs[0].source.lines().count(), 302);
    assert!(full.defs[0].source.contains("\nL302:   (println 299)\n"));

    // Text output: compact call graph first, then sources, then tests.
    let text = render_slice_text(&slice_in(&intel, &syms(&["demo.user/run"])).unwrap());
    assert!(
        text.starts_with("# slice symbols=demo.user/run | matched 1, graph 1, defs 3, tests 0\n"),
        "{text}"
    );
    assert!(text.contains("## Call Graph\ndemo.user/run (src/demo/user.clj:L6-L6) [x] | calls: demo.core/inc-val, demo.other/helper | called-by: -\n"), "{text}");
    assert!(
        text.contains(
            "## Definitions\n;; demo.user/run (src/demo/user.clj:L6-L6) defn\nL6: (defn run [x]"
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
fn code_slice_follows_renamed_var_imports_both_ways() {
    use cljember::code_intel::ProjectIntel;

    let files = [
        (
            "src/demo/core.clj",
            "(ns demo.core)
             (defn original [] 42)
             (defn ignored [] 0)
             (defmulti dispatch identity)",
        ),
        (
            "src/demo/caller.clj",
            "(ns demo.caller
               (:require [demo.core :refer [original dispatch]
                          :rename {original local dispatch choose ignored unavailable}]))
             (defn run [] (local))
             (defn not-referred [] (unavailable))
             (defmethod choose :demo [_] :ok)",
        ),
        (
            "test/demo/core_test.clj",
            "(ns demo.core-test
               (:require [clojure.test :refer [deftest is]]
                         [demo.core :refer :all :rename {original another}]))
             (deftest checks-value (is (= 42 (another))))
             (deftest old-spelling (is (= 42 (original))))",
        ),
    ]
    .into_iter()
    .map(|(path, src)| analyze_source(path, src).unwrap().unwrap())
    .collect();
    let intel = ProjectIntel { files };
    let slice = |symbol: &str| {
        slice_in(
            &intel,
            &SliceOptions {
                symbols: vec![symbol.to_string()],
                depth: 1,
                max_defs: 10,
                max_bytes: 10 * 1024,
                with_tests: true,
                ..Default::default()
            },
        )
        .unwrap()
    };
    assert_eq!(
        slice("demo.caller/run").graph[0].callees,
        ["demo.core/original"]
    );
    assert!(
        slice("demo.caller/not-referred").graph[0]
            .callees
            .is_empty()
    );
    let original = slice("demo.core/original");
    assert_eq!(original.graph[0].callers, ["demo.caller/run"]);
    assert_eq!(
        original
            .tests
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        ["checks-value"]
    );

    let method = slice("demo.core/dispatch:demo");
    assert_eq!(method.graph[0].name, "dispatch");
    assert_eq!(method.graph[0].namespace, "demo.core");
    assert_eq!(method.graph[0].dispatch.as_deref(), Some(":demo"));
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
    assert!(text.starts_with("cljember workflow (3 commands"), "{text}");
    let map_at = text.find("cljember project map (").unwrap();
    for cmd in [
        "1. Explore (no JVM): `cljember code slice --query",
        "2. Eval (warm REPL): `cljember repl eval-code --code",
        "3. Verify (warm nREPL): `cljember test run-changed --output table` (default after every edit",
        "Edit `.clj`/`.cljc` files with native `Edit`/`Write`",
    ] {
        let at = text
            .find(cmd)
            .unwrap_or_else(|| panic!("missing {cmd}: {text}"));
        assert!(at < map_at, "workflow must precede the namespace list");
    }
    let workflow = &text[..map_at];
    assert!(
        !workflow.contains("--all"),
        "workflow must not advertise --all: {workflow}"
    );
    assert!(text.contains("aliases: :test | paths: src,test)"));
    assert!(
        text.contains(
            "demo.core (src/demo/core.clj, 23L) [test: demo.core-test] - defs: 5 (top: inc-val, multi, "
        ),
        "{text}"
    );
    for removed in ["code trace-key", "repl trace"] {
        assert!(!text.contains(removed), "stale {removed}");
    }
    assert!(
        text.contains(
            "demo.proto (src/demo/proto.cljc, 20L) - protocols: Visitor | multimethods: area | defs: 3"
        ),
        "{text}"
    );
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
    assert!(big.starts_with("cljember workflow (3 commands"), "{big}");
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

/// Evaluate a `PreToolUse` payload as if the agent ran inside a `deps.edn` project (`cwd` is
/// filled in when the payload has none).
fn pre_bash_in_project(payload: &str) -> Option<String> {
    static PROJECT: std::sync::OnceLock<TempDir> = std::sync::OnceLock::new();
    let project = PROJECT.get_or_init(|| {
        let td = TempDir::new().unwrap();
        fs::write(td.path().join("deps.edn"), "{}\n").unwrap();
        fs::create_dir_all(td.path().join("src/app")).unwrap();
        td
    });
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(payload) else {
        return cljember::cli::evaluate_pre_bash_hook(payload);
    };
    if let Some(obj) = v.as_object_mut()
        && !obj.contains_key("cwd")
    {
        obj.insert(
            "cwd".to_string(),
            serde_json::json!(project.path().join("src/app")),
        );
    }
    cljember::cli::evaluate_pre_bash_hook(&v.to_string())
}

#[test]
fn pre_bash_hook_scope_follows_deps_edn_and_supported_options() {
    let payload = |cwd: &Path, command: &str| {
        serde_json::json!({
            "tool_name": "Bash",
            "cwd": cwd,
            "tool_input": { "command": command }
        })
        .to_string()
    };
    let denied = |cwd: &Path, command: &str| {
        cljember::cli::evaluate_pre_bash_hook(&payload(cwd, command)).is_some()
    };
    let project = TempDir::new().unwrap();
    fs::write(project.path().join("deps.edn"), "{}\n").unwrap();
    let nested = project.path().join("modules/core");
    fs::create_dir_all(&nested).unwrap();
    let plain = TempDir::new().unwrap();

    // Without a `deps.edn` at or above `cwd`, nothing is blocked.
    for cmd in [
        "clojure -M:test -m kaocha.runner",
        "./bin/kaocha",
        "clojure -X:runner",
    ] {
        assert!(!denied(plain.path(), cmd), "no deps.edn: {cmd}");
    }

    // Inside a project (also from a nested directory): cold runners are blocked, including
    // `bin/kaocha` and `:runner` aliases.
    for cmd in [
        "clojure -M:test -m kaocha.runner",
        "./bin/kaocha",
        "bin/kaocha --focus my.app-test",
        "clojure -M:runner",
        "clojure -X:runner",
        "clojure -M:dev:runner",
        "clj -X:test",
    ] {
        assert!(denied(project.path(), cmd), "project root: {cmd}");
        assert!(denied(&nested, cmd), "nested dir: {cmd}");
    }
    let focused = cljember::cli::evaluate_pre_bash_hook(&payload(
        project.path(),
        "bin/kaocha --focus my.app-test",
    ))
    .unwrap();
    assert!(
        focused.contains("cljember test run-namespaces --namespaces my.app-test"),
        "{focused}"
    );

    // Options the warm commands do not cover pass through.
    for cmd in [
        "clojure -M:test:cljs -m kaocha.runner",
        "clojure -M:cljs-test",
        "./bin/kaocha --focus-meta :integration",
        "bin/kaocha --skip-meta :slow",
        "bin/kaocha --watch",
        "clojure -M:test -m kaocha.runner --plugin kaocha.plugin/profiling",
        "clojure -M:shadow-cljs watch test",
        "bin/kaocha --print-test-plan",
    ] {
        assert!(!denied(project.path(), cmd), "unsupported option: {cmd}");
    }
    // Unrelated aliases stay untouched.
    for cmd in ["clojure -M:dev", "clojure -X:deps tree", "clojure -M:build"] {
        assert!(!denied(project.path(), cmd), "unrelated: {cmd}");
    }
}

#[test]
fn pre_bash_hook_redirects_cold_test_runners_only() {
    let evaluate_pre_bash_hook = pre_bash_in_project;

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
    assert!(
        !res.contains("--all"),
        "unfocused runner must not suggest --all: {res}"
    );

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
        Some(254),
        "a timed-out test namespace is a test outcome, not a host error; stdout={} stderr={}",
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

// ---------------------------------------------------------------------------------------------
// v0.6: 3-command surface, windowed slices, ranked context, airtight hooks, lazy parallel tests
// ---------------------------------------------------------------------------------------------

#[test]
fn code_slice_windows_monoliths_numbers_lines_fuzzes_symbols_and_shows_kw_flow() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/mono")).unwrap();
    fs::create_dir_all(root.join("test/mono")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"] :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    // A 300-line monolith whose only `:callstack` write sits deep in the body (L152).
    let mut mono = String::from("(defn analyze-call\n  \"Analyze a call.\"\n  [ctx expr]\n");
    for i in 0..296 {
        if i == 147 {
            mono.push_str("  (assoc ctx :callstack (conj (:callstack ctx) expr))\n");
        } else {
            mono.push_str(&format!("  (println {i})\n"));
        }
    }
    mono.push_str("  ctx)\n");
    let table: String = (0..40).map(|i| format!("   :k{i} {i}\n")).collect();
    fs::write(
        root.join("src/mono/core.clj"),
        format!("(ns mono.core)\n{mono}(def analyze-table\n  {{\n{table}   :end 0}})\n"),
    )
    .unwrap();
    let others: String = (0..8)
        .map(|i| format!("(defn analyze-{i}\n  [x]\n  (let [y (inc x)]\n    (* y {i})))\n\n"))
        .collect();
    fs::write(
        root.join("src/mono/other.clj"),
        format!("(ns mono.other)\n\n{others}"),
    )
    .unwrap();
    fs::write(
        root.join("src/mono/deftype.clj"),
        "(ns mono.deftype)\n(defn expand-deftype [form] form)\n(defn analyze-deftype* [ctx form] (expand-deftype form))\n(defn helper [] 1)\n",
    )
    .unwrap();
    let cfg = intel_cfg(root);
    let intel = scan_project(root, &cfg).unwrap();
    let opts = |q: Option<&str>, syms: &[&str]| SliceOptions {
        query: q.map(str::to_string),
        symbols: syms.iter().map(|s| s.to_string()).collect(),
        depth: 1,
        max_defs: 12,
        max_bytes: 24576,
        with_tests: true,
        ..Default::default()
    };

    // --query: the monolith is windowed around its hits, so it never starves the other matches.
    let r = slice_in(&intel, &opts(Some("analyze :callstack"), &[])).unwrap();
    let names: BTreeSet<&str> = r.defs.iter().map(|d| d.name.as_str()).collect();
    for i in 0..8 {
        let n = format!("analyze-{i}");
        assert!(names.contains(n.as_str()), "missing {n}: {names:?}");
    }
    assert!(names.contains("analyze-call") && names.contains("analyze-table"));
    let call = r.defs.iter().find(|d| d.name == "analyze-call").unwrap();
    assert!(call.windowed && !call.truncated, "{call:?}");
    assert!(call.source.len() <= 3600, "{}", call.source.len());
    assert!(
        call.source
            .starts_with("L2: (defn analyze-call\nL3:   \"Analyze a call.\"\n")
    );
    assert!(
        call.source
            .contains("\nL152:   (assoc ctx :callstack (conj (:callstack ctx) expr))\n"),
        "{}",
        call.source
    );
    assert!(
        call.source.contains(";; ... [L17-L141 omitted]\nL142: "),
        "{}",
        call.source
    );
    assert!(
        call.source.ends_with(
            "omitted; 300 lines total; pass --symbols mono.core/analyze-call for full body]"
        ),
        "{}",
        call.source
    );
    // Data defs over 15 lines are capped.
    let table = r.defs.iter().find(|d| d.name == "analyze-table").unwrap();
    assert!(table.windowed);
    assert_eq!(table.source.lines().count(), 16, "{}", table.source);
    assert!(
        table
            .source
            .ends_with(";; ... [L302-L344, 43 lines total; pass --symbols mono.core/analyze-table for full body]"),
        "{}",
        table.source
    );
    // Every emitted source line carries its line number.
    for d in r.defs.iter().chain(r.tests.iter()) {
        for line in d.source.lines() {
            let numbered = line.strip_prefix('L').is_some_and(|rest| {
                rest.split_once(": ")
                    .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
            });
            assert!(numbered || line.starts_with(";; ..."), "{line:?}");
        }
    }
    let small = r.defs.iter().find(|d| d.name == "analyze-3").unwrap();
    assert_eq!(small.source.lines().next().unwrap(), "L18: (defn analyze-3");
    // Keyword flow: the write inside the monolith, reported above the call graph and boosted.
    assert_eq!(r.keyword_flow[0].key, ":callstack");
    assert_eq!(r.keyword_flow[0].write_count, 1);
    let w = &r.keyword_flow[0].hits[0];
    assert_eq!(
        (w.role.as_str(), w.def_name.as_str(), w.line),
        ("write", "analyze-call", 152)
    );
    assert_eq!(r.graph[0].name, "analyze-call");
    let text = render_slice_text(&r);
    assert!(text.find("## Keyword Flow").unwrap() < text.find("## Call Graph").unwrap());
    assert!(
        text.contains(
            "  write    mono.core/analyze-call (src/mono/core.clj:L152) (assoc ctx :callstack"
        ),
        "{text}"
    );
    assert!(text.contains("\nL152:   (assoc ctx :callstack"), "{text}");

    // One explicit --symbols prints the full, unwindowed body.
    let full = slice_in(&intel, &opts(None, &["mono.core/analyze-call"])).unwrap();
    let d = &full.defs[0];
    assert!(!d.windowed && !d.truncated);
    assert_eq!(d.source.lines().count(), 300);
    assert!(d.source.contains("\nL200:   (println 195)\n"));
    assert!(d.source.trim_end().ends_with("L301:   ctx)"));

    // Fuzzy --symbols: a namespace hit by partial name, then project-wide substrings.
    let fz = slice_in(&intel, &opts(None, &["mono.deftype/deftype"])).unwrap();
    let names: Vec<&str> = fz.graph.iter().map(|n| n.name.as_str()).collect();
    assert!(
        names.contains(&"expand-deftype") && names.contains(&"analyze-deftype*"),
        "{names:?}"
    );
    assert!(!names.contains(&"helper"));
    assert!(fz.not_found.is_empty());
    assert!(
        fz.fuzzy[0].starts_with("mono.deftype/deftype -> "),
        "{:?}",
        fz.fuzzy
    );
    assert!(render_slice_text(&fz).contains(";; no exact match, fuzzy: mono.deftype/deftype -> "));
    let small_ns = slice_in(&intel, &opts(None, &["mono.deftype/zzz"])).unwrap();
    assert_eq!(small_ns.graph.len(), 3, "small ns lists its defs");
    let wide = slice_in(&intel, &opts(None, &["nosuch.ns/analyze-cal"])).unwrap();
    assert_eq!(wide.graph[0].name, "analyze-call");
    let none = slice_in(&intel, &opts(None, &["nosuch.ns/qqqq"])).unwrap();
    assert_eq!(none.status, "NOT_FOUND");
    assert_eq!(none.not_found, vec!["nosuch.ns/qqqq".to_string()]);

    // CLI text output.
    let bin = env!("CARGO_BIN_EXE_cljember");
    let out = Command::new(bin)
        .args([
            "code",
            "slice",
            "--query",
            "analyze :callstack",
            "--output",
            "text",
        ])
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    assert!(out.status.success());
    let t = String::from_utf8_lossy(&out.stdout);
    assert!(t.contains("## Keyword Flow\n:callstack (write 1, "), "{t}");
    assert!(t.len() <= 10240 + 1024, "{}", t.len());
}

#[test]
fn session_start_context_ranks_primary_src_above_vendored_paths() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    for d in ["src/app", "inlined/vend", "parser/rd", "test/app"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src" "inlined" "parser"] :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    // A vendored utility required by everything (most dependents) and a vendored parser.
    fs::write(
        root.join("inlined/vend/util.clj"),
        "(ns vend.util)\n(defn vfn [x] x)\n(defprotocol VP (vp [x]))\n",
    )
    .unwrap();
    fs::write(
        root.join("parser/rd/parser.clj"),
        "(ns rd.parser (:require [vend.util]))\n(defn parse-it [s] s)\n",
    )
    .unwrap();
    // A large analyzer (1 dependent) and a tiny protocol file (1 dependent).
    let body: String = (0..2400).map(|i| format!(";; line {i}\n")).collect();
    fs::write(
        root.join("src/app/analyzer.clj"),
        format!(
            "(ns app.analyzer (:require [vend.util]))\n(defn analyze \"Analyze.\" [x] x)\n(defn analyze-call [x] x)\n{body}"
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/app/proto.clj"),
        "(ns app.proto (:require [vend.util]))\n(defprotocol P (p [x]))\n(defmulti m :k)\n",
    )
    .unwrap();
    fs::write(
        root.join("src/app/main.clj"),
        "(ns app.main (:require [app.analyzer] [app.proto] [vend.util] [rd.parser]))\n(defn run \"Run.\" [] 1)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/app/main_test.clj"),
        "(ns app.main-test (:require [clojure.test :refer [deftest is]] [app.main]))\n(deftest t (is true))\n",
    )
    .unwrap();
    let cfg = resolve_project_config(root, &["test".to_string()], &[]).unwrap();
    let intel = scan_project(root, &cfg).unwrap();
    let ctx = render_repo_context(root, &cfg, &intel, 4000);
    let pos = |ns: &str| {
        ctx.find(&format!("\n{ns} ("))
            .unwrap_or_else(|| panic!("missing {ns}: {ctx}"))
    };
    assert!(pos("app.analyzer") < pos("app.proto"), "{ctx}");
    assert!(pos("app.proto") < pos("app.main"), "{ctx}");
    for vendored in ["vend.util", "rd.parser"] {
        assert!(pos("app.main") < pos(vendored), "{ctx}");
        assert!(
            !ctx[pos(vendored)..]
                .lines()
                .nth(1)
                .unwrap()
                .contains("(top: "),
            "{ctx}"
        );
    }
    assert!(
        ctx.contains(
            "app.analyzer (src/app/analyzer.clj, 2403L) - defs: 2 (top: analyze, analyze-call)"
        ),
        "{ctx}"
    );
    assert!(ctx.starts_with("cljember workflow (3 commands"), "{ctx}");
    assert!(
        ctx.find("native `Edit`/`Write`").unwrap() < ctx.find("cljember project map (").unwrap()
    );
}

#[test]
fn pre_bash_hook_blocks_wrapped_cold_runners_and_omits_bypass_hint() {
    let evaluate_pre_bash_hook = pre_bash_in_project;
    let decide = |cmd: &str| {
        evaluate_pre_bash_hook(
            &serde_json::json!({"tool_name": "Bash", "tool_input": {"command": cmd}}).to_string(),
        )
    };
    for (cmd, want) in [
        (
            "timeout 60 clojure -M:test",
            "cljember test run-changed --output table",
        ),
        (
            "timeout -s KILL 5m clojure -M:test -m kaocha.runner",
            "cljember test run-changed",
        ),
        (
            "eval \"timeout 60 clojure -M:test\"",
            "cljember test run-changed",
        ),
        (
            "bash -c 'cd /r && clojure -M:test -m cognitect.test-runner'",
            "cljember test run-changed",
        ),
        ("sh -lc \"clojure -X:test\"", "cljember test run-changed"),
        (
            "env FOO=1 nice -n 5 time clojure -M:test",
            "cljember test run-changed",
        ),
        ("(cd repo && clojure -M:test)", "cljember test run-changed"),
        (
            "clojure -M:test 2>&1 | tail -20",
            "cljember test run-changed",
        ),
        (
            "java -cp foo clojure.main -m cognitect.test-runner",
            "cljember test run-changed",
        ),
        (
            "java -cp $(cat cp.txt) clojure.main -e '(+ 1 2)'",
            "cljember repl eval-code",
        ),
        (
            "java -cp foo clojure.main /tmp/probe.clj",
            "file:///tmp/probe.clj",
        ),
        (
            "clojure -M:test -i /tmp/p.clj",
            "cljember repl eval-code --code file:///tmp/p.clj --output table",
        ),
        (
            "timeout 30 clojure -M:test -m kaocha.runner --focus a.b-test",
            "cljember test run-namespaces --namespaces a.b-test --output table",
        ),
    ] {
        let res = decide(cmd).unwrap_or_else(|| panic!("should deny: {cmd}"));
        let v: serde_json::Value = serde_json::from_str(&res).unwrap();
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        let reason = v["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        assert!(reason.contains(want), "{cmd}: {reason}");
        assert!(
            reason.contains(
                "If a cold JVM is strictly required, prefix with CLJEMBER_ALLOW_COLD_TEST=1."
            ),
            "{reason}"
        );
        assert!(!reason.contains("bypass"), "{reason}");
    }
    for cmd in [
        "clojure -Spath",
        "timeout 10 clojure -Spath",
        "clojure -T:build uber",
        "clojure -M:dev -e '(println 1)'",
        "java -jar target/app.jar",
        "java -cp foo clojure.main -m my.app.main",
        "clojure -M:test -m nrepl.cmdline --port 0",
        "bash -c 'git status'",
        "eval \"echo clojure -M:test\"",
        "CLJEMBER_ALLOW_COLD_TEST=1 timeout 60 clojure -M:test",
    ] {
        assert!(decide(cmd).is_none(), "should allow: {cmd}");
    }
}

#[test]
fn post_edit_hook_catches_broken_parens_after_bash_edits_and_is_silent_when_clean() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/a")).unwrap();
    fs::write(root.join("src/a/ok.clj"), "(ns a.ok)\n(defn f [] 1)\n").unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"src\"]}\n").unwrap();
    // The Nix build sandbox has no `git`: only the non-git fallback is checked there.
    let has_git = Command::new("git").arg("--version").output().is_ok();
    if has_git {
        init_git_repo(root);
    }
    let bash = |cwd: &Path| {
        serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "cwd": cwd.to_str().unwrap(),
            "tool_input": {"command": "sed -i s/x/y/ src/a/ok.clj"}
        })
        .to_string()
    };
    if has_git {
        // Clean tree (and clean edits): 0 bytes.
        assert_eq!(evaluate_post_edit_hook(&bash(root)), None);
        fs::write(root.join("src/a/ok.clj"), "(ns a.ok)\n(defn f [] 2)\n").unwrap();
        assert_eq!(evaluate_post_edit_hook(&bash(root)), None);

        // A shell-written file in a new directory with an unclosed form.
        fs::create_dir_all(root.join("src/b")).unwrap();
        fs::write(
            root.join("src/b/broken.clj"),
            "(ns b.broken)\n(defn f [x]\n  (let [y x]\n    y)\n",
        )
        .unwrap();
        let res = evaluate_post_edit_hook(&bash(root)).expect("diagnostic");
        let v: serde_json::Value = serde_json::from_str(&res).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        let ctx = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            ctx.starts_with(
                "Syntax/paren error in src/b/broken.clj:2:1: unclosed `(` opened at 2:1"
            ),
            "{ctx}"
        );
        assert!(
            ctx.contains("\n>>L2: (defn f [x]\n  L3:   (let [y x]\n  L4:     y)"),
            "{ctx}"
        );
        assert!(!ctx.contains("ok.clj"), "{ctx}");
        assert!(ctx.ends_with("Fix parentheses before running tests."));

        // A tracked file broken by an extra closer: exact line/col of the unmatched `)`.
        fs::remove_file(root.join("src/b/broken.clj")).unwrap();
        fs::write(
            root.join("src/a/ok.clj"),
            "(ns a.ok)\n(defn f [] 2)\n(defn g [] (+ 1 2)))\n(defn h [] 3)\n",
        )
        .unwrap();
        let res = evaluate_post_edit_hook(&bash(root)).expect("diagnostic");
        assert!(
            res.contains("src/a/ok.clj:3:20: unmatched `)` at 3:20"),
            "{res}"
        );
        assert!(res.contains(">>L3: (defn g [] (+ 1 2)))"), "{res}");
        // Broken `.edn` counts too; fixing everything is silent again.
        fs::write(root.join("src/a/ok.clj"), "(ns a.ok)\n(defn f [] 2)\n").unwrap();
        fs::write(root.join("deps.edn"), "{:paths [\"src\"]\n").unwrap();
        assert!(
            evaluate_post_edit_hook(&bash(root))
                .unwrap()
                .contains("deps.edn:1:1")
        );
        fs::write(root.join("deps.edn"), "{:paths [\"src\"]}\n").unwrap();
        assert_eq!(evaluate_post_edit_hook(&bash(root)), None);
    }

    // Outside git: recently modified Clojure files under cwd are checked.
    let plain = TempDir::new().unwrap();
    fs::write(plain.path().join("x.cljc"), "(ns x)\n(defn f [] [1 2)\n").unwrap();
    let res = evaluate_post_edit_hook(&bash(plain.path())).expect("diagnostic");
    assert!(res.contains("x.cljc:2:"), "{res}");

    // CLI: 0 bytes when clean.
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
    if has_git {
        let out = run(bash(root));
        assert!(out.status.success() && out.stdout.is_empty());
    }
    let out = run(bash(plain.path()));
    assert!(out.status.success() && !out.stdout.is_empty());

    let r = syntax_error_report("(ns a)\n(defn f [] 1)\n").unwrap();
    assert!(r.is_none());
}

#[test]
fn end_to_end_live_parallel_run_namespaces_all_and_lazy_reload() {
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
    let reloaded = |j: &serde_json::Value| -> Vec<String> {
        j["ReloadedNamespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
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
    fs::write(root.join("src/demo/a.clj"), "(ns demo.a)\n(defn v [] 1)\n").unwrap();
    // `captured` is taken at load time: a test passes only if its namespace was (re)loaded
    // after the latest `demo.a`.
    let dep_test = |name: &str| {
        format!(
            "(ns demo.{name}-test (:require [clojure.test :refer [deftest is]] [demo.a :as a]))\n\
             (def captured (a/v))\n\
             (def thread-name (atom nil))\n\
             (deftest {name}-test (reset! thread-name (.getName (Thread/currentThread))) (is (= (a/v) captured)))\n"
        )
    };
    fs::write(root.join("test/demo/a_test.clj"), dep_test("a")).unwrap();
    fs::write(root.join("test/demo/b_test.clj"), dep_test("b")).unwrap();
    fs::write(
        root.join("test/demo/c_test.clj"),
        "(ns demo.c-test (:require [clojure.test :refer [deftest is]]))\n(deftest c-test (is true))\n(deftest c-old-test (is true))\n",
    )
    .unwrap();
    // ClojureDart-only test: never part of a JVM run.
    fs::write(
        root.join("test/demo/d_test.cljd"),
        "(ns demo.d-test (:require [clojure.test :refer [deftest is]]))\n(deftest d (is (= 1 2)))\n",
    )
    .unwrap();
    init_git_repo(root);

    // 1. --all runs every JVM test namespace in parallel (pool threads), nothing reloaded.
    let (code, j) = run(&["test", "run-namespaces", "--all", "--timeout-ms", "120000"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(
        j["AffectedTestNamespaces"],
        serde_json::json!(["demo.a-test", "demo.b-test", "demo.c-test"])
    );
    assert_eq!(j["TestResults"].as_array().unwrap().len(), 3);
    assert_eq!(j["TotalTests"], 4, "{j}");
    assert!(reloaded(&j).is_empty(), "{j}");
    let pid = j["Session"]["Pid"].as_u64().unwrap();
    let (_, j) = run(&[
        "repl",
        "eval-code",
        "--code",
        "[@demo.a-test/thread-name @demo.b-test/thread-name]",
    ]);
    let names = j["Values"][0].as_str().unwrap();
    assert_eq!(names.matches("pool-").count(), 2, "{j}");

    // 2. Unchanged files never force-reload; --exclude-namespaces trims --all; non-JVM
    //    namespaces named explicitly are skipped with a warning.
    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--all",
        "--exclude-namespaces",
        "demo.c-test",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["TestResults"].as_array().unwrap().len(), 2);
    assert!(reloaded(&j).is_empty(), "{j}");
    let (code, j) = run(&["test", "run-namespaces", "--namespaces", "demo.d-test"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["TotalTests"], 0);
    assert!(
        j["Warnings"].to_string().contains("Skipped `demo.d-test`"),
        "{j}"
    );

    // 3. Edit the source and an unrelated loaded test, then run only demo.a-test: the source and
    //    the targeted test reload; demo.b-test and demo.c-test stay deferred.
    fs::write(root.join("src/demo/a.clj"), "(ns demo.a)\n(defn v [] 2)\n").unwrap();
    fs::write(
        root.join("test/demo/c_test.clj"),
        "(ns demo.c-test (:require [clojure.test :refer [deftest is]]))\n(deftest c-test (is true))\n",
    )
    .unwrap();
    let (code, j) = run(&["test", "run-namespaces", "--namespaces", "demo.a-test"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(reloaded(&j), vec!["demo.a", "demo.a-test"], "{j}");
    assert_eq!(j["Session"]["Pid"].as_u64().unwrap(), pid);

    // 4. Later runs of the deferred tests reload them once (fresh `captured`, removed deftest
    //    unmapped), even though their file hashes were already recorded.
    let (code, j) = run(&["test", "run-namespaces", "--namespaces", "demo.b-test"]);
    assert_eq!(code, Some(0), "deferred demo.b-test must reload: {j}");
    assert_eq!(reloaded(&j), vec!["demo.b-test"], "{j}");
    let (code, j) = run(&["test", "run-namespaces", "--namespaces", "demo.c-test"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(reloaded(&j), vec!["demo.c-test"], "{j}");
    assert_eq!(j["TotalTests"], 1, "removed deftest must be unmapped: {j}");
    let (code, j) = run(&["test", "run-namespaces", "--namespaces", "demo.b-test"]);
    assert_eq!(code, Some(0), "{j}");
    assert!(reloaded(&j).is_empty(), "flushed once: {j}");

    // 5. Table output caps the reload summary.
    let out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "test",
            "run-namespaces",
            "--all",
            "--force-reload",
            "--output",
            "table",
        ])
        .arg("--project-dir")
        .arg(pdir)
        .output()
        .unwrap();
    let t = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{t}");
    assert!(t.contains("STATUS: OK"), "{t}");
    let reload_line = t
        .lines()
        .find(|l| l.split_whitespace().take(2).eq(["reload", "ok"]))
        .unwrap_or_else(|| panic!("missing reload ok line:\n{t}"));
    for ns in ["demo.a", "demo.a-test", "demo.b-test", "demo.c-test"] {
        assert!(reload_line.contains(ns), "missing {ns} in:\n{t}");
    }
    assert!(
        reload_line.find("demo.a,").unwrap() < reload_line.find("demo.a-test").unwrap(),
        "source dep demo.a must reload before demo.a-test:\n{t}"
    );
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

    let _env_lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

#[test]
fn cli_allows_leading_hyphen_query_and_rejects_namespaces_with_all() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("src/demo")).unwrap();
    fs::write(tmp.path().join("deps.edn"), "{:paths [\"src\"]}\n").unwrap();
    fs::write(
        tmp.path().join("src/demo/core.clj"),
        "(ns demo.core)\n(defn -multi-schema [x] x)\n",
    )
    .unwrap();

    // Leading-hyphen Clojure symbols in --query and --symbols must not be rejected as flags.
    let out = Command::new(env!("CARGO_BIN_EXE_cljember"))
        .args([
            "code",
            "slice",
            "--project-dir",
            tmp.path().to_str().unwrap(),
            "--query",
            "-multi-schema",
            "--output",
            "text",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "leading-hyphen --query should succeed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("-multi-schema"),
        "stdout should contain -multi-schema"
    );

    // Passing --namespaces together with --all must be rejected (exit 252).
    let bad = Command::new(env!("CARGO_BIN_EXE_cljember"))
        .args([
            "test",
            "run-namespaces",
            "--project-dir",
            tmp.path().to_str().unwrap(),
            "--namespaces",
            "demo.core-test",
            "--all",
        ])
        .output()
        .unwrap();
    assert_eq!(
        bad.status.code(),
        Some(252),
        "combining --namespaces and --all must exit 252, stderr={}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

#[test]
fn stale_protocol_and_manual_reload_detection() {
    use cljember::runner::{
        code_requests_manual_reload, is_load_error_text, is_stale_protocol_error,
    };

    assert!(is_stale_protocol_error(
        "java.lang.IllegalArgumentException: No implementation of method: :area of protocol: #'demo.shape/Shape found for class: demo.shape.Circle"
    ));
    assert!(is_stale_protocol_error(
        "Execution error (ClassCastException) at demo.core/f (core.clj:3).\nclass demo.shape.Circle cannot be cast to class demo.shape.Circle (demo.shape.Circle is in unnamed module of loader clojure.lang.DynamicClassLoader @1a2b; demo.shape.Circle is in unnamed module of loader clojure.lang.DynamicClassLoader @3c4d)"
    ));
    assert!(is_stale_protocol_error(
        "java.lang.ClassCastException: demo.shape.Circle cannot be cast to demo.shape.Circle"
    ));
    for unrelated in [
        "class java.lang.Long cannot be cast to class clojure.lang.IFn (java.lang.Long is in module java.base)",
        "No implementation of method: :area",
        "Syntax error compiling at (demo/core.clj:3:1).",
        "expected: (= 1 2)\n  actual: (not (= 1 2))",
        "",
    ] {
        assert!(!is_stale_protocol_error(unrelated), "{unrelated}");
    }

    assert!(code_requests_manual_reload("(require 'demo.core :reload)"));
    assert!(code_requests_manual_reload(
        "(require '[demo.core] :reload-all)"
    ));
    assert!(!code_requests_manual_reload("(demo.core/f 1)"));
    assert!(!code_requests_manual_reload("{:reloaded? true}"));

    assert!(is_load_error_text(
        "clojure.lang.Compiler$CompilerException: Syntax error reading source at (demo/b_test.clj:3:1)."
    ));
    assert!(is_load_error_text(
        "java.io.FileNotFoundException: Could not locate demo/x__init.class"
    ));
    assert!(!is_load_error_text("FAIL in (b-test)\nexpected: (= 1 2)"));
}

#[test]
fn default_slice_max_bytes_stays_below_tool_output_truncation() {
    const { assert!(cljember::code_intel::DEFAULT_SLICE_MAX_BYTES <= 10240) };
}

#[test]
fn default_project_dir_walks_up_to_nearest_deps_edn() {
    let bin = env!("CARGO_BIN_EXE_cljember");
    let td = TempDir::new().unwrap();
    let root = td.path();
    write_intel_fixture(root);
    // Invoked from a subdirectory with the default `--project-dir .`.
    let out = Command::new(bin)
        .current_dir(root.join("src/demo"))
        .args(["code", "slice", "--query", "inc-val", "--output", "text"])
        .output()
        .unwrap();
    let t = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{t}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(t.contains("demo.core"), "{t}");
    assert!(t.contains("src/demo/core.clj"), "{t}");

    // An explicit non-`.` `--project-dir` is used as given (no walking up).
    let out = Command::new(bin)
        .current_dir(root.join("src/demo"))
        .args(["code", "slice", "--query", "inc-val", "--output", "text"])
        .arg("--project-dir")
        .arg(root.join("test"))
        .output()
        .unwrap();
    let t = String::from_utf8_lossy(&out.stdout);
    assert!(!t.contains("src/demo/core.clj"), "{t}");
}

#[test]
fn end_to_end_live_load_error_never_marks_file_synced_and_eval_warns_on_reload() {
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
    fs::write(root.join("src/demo/a.clj"), "(ns demo.a)\n(defn v [] 1)\n").unwrap();
    fs::write(
        root.join("test/demo/a_test.clj"),
        "(ns demo.a-test (:require [clojure.test :refer [deftest is]] [demo.a :as a]))\n(deftest a-test (is (= 1 (a/v))))\n",
    )
    .unwrap();
    init_git_repo(root);

    // 1. Baseline sync.
    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "demo.a-test",
        "--timeout-ms",
        "120000",
    ]);
    assert_eq!(code, Some(0), "{j}");

    // 2. eval-code warns on a manual `:reload`, and not otherwise.
    let (code, j) = run(&[
        "repl",
        "eval-code",
        "--code",
        "(do (require 'demo.a :reload) (demo.a/v))",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Values"][0], "1", "{j}");
    let warnings = j["Warnings"].to_string();
    assert!(warnings.contains("omit :reload / :reload-all"), "{j}");
    let (_, j) = run(&["repl", "eval-code", "--code", "(demo.a/v)"]);
    assert!(!j["Warnings"].to_string().contains(":reload"), "{j}");

    // 3. A never-loaded test namespace with a syntax error: the failed `require` leaves a
    //    partially created namespace behind.
    let broken = "(ns demo.b-test (:require [clojure.test :refer [deftest is]] [demo.a :as a]))\n(deftest b-test (is (= 1 (a/v)))\n";
    fs::write(root.join("test/demo/b_test.clj"), broken).unwrap();
    let (code, j) = run(&["test", "run-namespaces", "--namespaces", "demo.b-test"]);
    assert_ne!(code, Some(0), "{j}");
    assert_ne!(j["Status"], "OK", "{j}");
    assert!(
        j["TestResults"][0]["Output"]
            .as_str()
            .unwrap()
            .contains("Syntax error"),
        "{j}"
    );
    let synced_hashes = || -> serde_json::Value {
        let dir = runtime.path().join("cljember");
        let state = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
            .expect("managed session state");
        let v: serde_json::Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
        v["file_hashes"].clone()
    };
    let hashes = synced_hashes();
    assert!(
        hashes.get("src/demo/a.clj").is_some(),
        "baseline sync recorded: {hashes}"
    );
    assert!(
        hashes.get("test/demo/b_test.clj").is_none(),
        "broken file must not be marked synced: {hashes}"
    );

    // 4. Re-running without a fix must not report a false OK from the partial namespace: the
    //    broken file was never marked synced, so it is reloaded (and fails) again.
    let (code, j) = run(&["test", "run-namespaces", "--namespaces", "demo.b-test"]);
    assert_ne!(code, Some(0), "{j}");
    assert_ne!(j["Status"], "OK", "{j}");

    assert!(synced_hashes().get("test/demo/b_test.clj").is_none());

    // 5. Fixing the syntax error reloads the namespace and passes.
    fs::write(
        root.join("test/demo/b_test.clj"),
        "(ns demo.b-test (:require [clojure.test :refer [deftest is]] [demo.a :as a]))\n(deftest b-test (is (= 1 (a/v))))\n",
    )
    .unwrap();
    let (code, j) = run(&["test", "run-namespaces", "--namespaces", "demo.b-test"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["Status"], "OK", "{j}");
    assert_eq!(j["TotalTests"], 1, "{j}");
    assert_eq!(j["TotalPass"], 1, "{j}");
    assert!(synced_hashes().get("test/demo/b_test.clj").is_some());

    // 6. The same holds for `--vars`: a failed load is retried once the file is fixed.
    fs::write(
        root.join("test/demo/c_test.clj"),
        "(ns demo.c-test (:require [clojure.test :refer [deftest is]]))\n(deftest c-test (is true)\n",
    )
    .unwrap();
    let (code, j) = run(&["test", "run-namespaces", "--vars", "demo.c-test/c-test"]);
    assert_ne!(code, Some(0), "{j}");
    fs::write(
        root.join("test/demo/c_test.clj"),
        "(ns demo.c-test (:require [clojure.test :refer [deftest is]]))\n(deftest c-test (is true))\n",
    )
    .unwrap();
    let (code, j) = run(&["test", "run-namespaces", "--vars", "demo.c-test/c-test"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["TotalPass"], 1, "{j}");
}

#[test]
fn end_to_end_live_stale_protocol_failure_recycles_managed_jvm_once() {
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
    fs::write(
        root.join("src/demo/p.clj"),
        "(ns demo.p)\n(defprotocol P (area [x]))\n(defrecord R [] P (area [_] 1))\n",
    )
    .unwrap();
    // `defonce` keeps a record instance from before any reload of `demo.p`.
    fs::write(
        root.join("test/demo/p_test.clj"),
        "(ns demo.p-test (:require [clojure.test :refer [deftest is]] [demo.p :as p]))\n(defonce inst (p/->R))\n(deftest t (is (= 1 (p/area inst))))\n",
    )
    .unwrap();
    init_git_repo(root);

    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "demo.p-test",
        "--timeout-ms",
        "120000",
    ]);
    assert_eq!(code, Some(0), "{j}");
    let pid = j["Session"]["Pid"].as_u64().unwrap();

    // A manual `:reload` after changing the protocol redefines it; the `defonce` instance
    // from before is now stale.
    fs::write(
        root.join("src/demo/p.clj"),
        "(ns demo.p)\n(defprotocol P (area [x]) (perimeter [x]))\n(defrecord R [] P (area [_] 1) (perimeter [_] 4))\n",
    )
    .unwrap();
    let (code, j) = run(&[
        "repl",
        "eval-code",
        "--code",
        "(do (require 'demo.p :reload) :ok)",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert!(j["Warnings"].to_string().contains("omit :reload"), "{j}");
    assert!(!j["Warnings"].to_string().contains("Auto-recycled"), "{j}");

    // The stale-protocol failure recycles the managed JVM once and the retry passes.
    let (code, j) = run(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "demo.p-test",
        "--timeout-ms",
        "120000",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["TotalPass"], 1, "{j}");
    assert!(
        j["Warnings"]
            .to_string()
            .contains("Auto-recycled warm JVM after stale protocol error and retried."),
        "{j}"
    );
    assert_ne!(j["Session"]["Pid"].as_u64().unwrap(), pid, "{j}");
}

#[test]
fn planner_topo_sort_subset_orders_dependencies_and_detects_cycles() {
    use cljember::planner::{PlanError, topo_sort_subset};

    let all: BTreeSet<String> = ["app.base", "app.foo", "app.foo-test", "app.unrelated"]
        .into_iter()
        .map(String::from)
        .collect();
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    deps.insert("app.foo".into(), ["app.base".into()].into_iter().collect());
    deps.insert(
        "app.foo-test".into(),
        ["app.foo".into()].into_iter().collect(),
    );

    let subset: BTreeSet<String> = ["app.foo-test", "app.base", "app.foo", "external.lib"]
        .into_iter()
        .map(String::from)
        .collect();
    let order = topo_sort_subset(&all, &deps, &subset).unwrap();
    assert_eq!(order, vec!["app.base", "app.foo", "app.foo-test"]);

    let mut cyc_deps = deps.clone();
    cyc_deps.insert("app.base".into(), ["app.foo".into()].into_iter().collect());
    let err = topo_sort_subset(&all, &cyc_deps, &subset).unwrap_err();
    assert!(matches!(err, PlanError::CycleDetected { .. }), "{err:?}");
}

#[test]
fn end_to_end_live_run_namespaces_reloads_changed_source_deps_and_force_reload() {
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
    let run_json = |args: &[&str]| {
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
    let run_table = |args: &[&str]| {
        let out = Command::new(bin)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(args)
            .arg("--project-dir")
            .arg(pdir)
            .args(["--output", "table"])
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };

    fs::create_dir_all(root.join("src/app")).unwrap();
    fs::create_dir_all(root.join("test/app")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"]
            :deps {org.clojure/clojure {:mvn/version "1.12.0"}}
            :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/app/base.clj"),
        "(ns app.base)\n(defn v [] 1)\n",
    )
    .unwrap();
    fs::write(
        root.join("src/app/foo.clj"),
        "(ns app.foo (:require [app.base :as base]))\n(def captured (base/v))\n(defn update! [a b c] (+ a b c))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/app/foo_test.clj"),
        "(ns app.foo-test (:require [clojure.test :refer [deftest is]] [app.base :as base] [app.foo :as foo]))\n(deftest update-test (is (= 6 (foo/update! 1 2 3))) (is (= (base/v) foo/captured)))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/app/other_test.clj"),
        "(ns app.other-test (:require [clojure.test :refer [deftest is]] [app.foo :as foo]))\n(deftest other-test (is (= 1 foo/captured)))\n",
    )
    .unwrap();
    init_git_repo(root);

    // Boot a warm nREPL and connect to it as an external (--port) session.
    let (code, j) = run_json(&["repl", "warm-up", "--wait", "--timeout-ms", "120000"]);
    assert_eq!(code, Some(0), "{j}");
    let port = j["Port"].as_u64().unwrap().to_string();

    // 1. Initial run loads app.base, app.foo, app.foo-test into the external nREPL.
    let (code, j) = run_json(&[
        "test",
        "run-namespaces",
        "--port",
        &port,
        "--namespaces",
        "app.foo-test",
    ]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(j["TotalPass"], 2, "{j}");

    // 2. Issue #9 core case: edit source arity (3 -> 4 args) and test; external run-namespaces
    //    must reload app.foo BEFORE app.foo-test and report Changed/Reloaded accurately.
    fs::write(
        root.join("src/app/foo.clj"),
        "(ns app.foo (:require [app.base :as base]))\n(def captured (base/v))\n(defn update! [a b c d] (+ a b c d))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/app/foo_test.clj"),
        "(ns app.foo-test (:require [clojure.test :refer [deftest is]] [app.base :as base] [app.foo :as foo]))\n(deftest update-test (is (= 10 (foo/update! 1 2 3 4))) (is (= (base/v) foo/captured)))\n",
    )
    .unwrap();
    let (code, j) = run_json(&[
        "test",
        "run-namespaces",
        "--port",
        &port,
        "--namespaces",
        "app.foo-test",
    ]);
    assert_eq!(code, Some(0), "changed source must reload before test: {j}");
    assert_eq!(
        j["ChangedNamespaces"],
        serde_json::json!(["app.foo", "app.foo-test"]),
        "{j}"
    );
    assert_eq!(
        j["ReloadedNamespaces"],
        serde_json::json!(["app.foo", "app.foo-test"]),
        "{j}"
    );
    let (code, table) = run_table(&[
        "test",
        "run-namespaces",
        "--port",
        &port,
        "--namespaces",
        "app.foo-test",
    ]);
    assert_eq!(code, Some(0), "{table}");
    assert!(
        table.contains("Changed: 2 ns | Reloaded: 2 ns"),
        "table summary should reflect changed & reloaded counts:\n{table}"
    );

    // 3. Transitive source edit: commit, then edit ONLY app.base. Running app.foo-test on --port
    //    must reload app.base -> app.foo -> app.foo-test in topological order (so foo/captured updates).
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "--no-verify", "-m", "4-arg update"]);
    fs::write(
        root.join("src/app/base.clj"),
        "(ns app.base)\n(defn v [] 2)\n",
    )
    .unwrap();
    let (code, j) = run_json(&[
        "test",
        "run-namespaces",
        "--port",
        &port,
        "--namespaces",
        "app.foo-test",
    ]);
    assert_eq!(code, Some(0), "transitive dep must reload in order: {j}");
    assert_eq!(
        j["ChangedNamespaces"],
        serde_json::json!(["app.base"]),
        "{j}"
    );
    assert_eq!(
        j["ReloadedNamespaces"],
        serde_json::json!(["app.base", "app.foo", "app.foo-test"]),
        "{j}"
    );

    // 4. --force-reload on external (--port) session reloads target AND its source deps even when
    //    git is clean. Corrupt app.foo/update! in memory to prove app.foo is reloaded from disk.
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "--no-verify", "-m", "base v2"]);
    let (code, j) = run_json(&[
        "repl",
        "eval-code",
        "--port",
        &port,
        "--code",
        "(alter-var-root #'app.foo/update! (constantly (fn [& _] -1)))",
    ]);
    assert_eq!(code, Some(0), "{j}");
    let (code, j) = run_json(&[
        "test",
        "run-namespaces",
        "--port",
        &port,
        "--namespaces",
        "app.foo-test",
        "--force-reload",
    ]);
    assert_eq!(
        code,
        Some(0),
        "--force-reload must reload source deps of target: {j}"
    );
    assert_eq!(
        j["ReloadedNamespaces"],
        serde_json::json!(["app.base", "app.foo", "app.foo-test"]),
        "{j}"
    );

    // 5. Managed session: baseline sync, corrupt app.foo/update! in memory, then --force-reload
    //    reloads source deps in topological order; editing app.foo reports ChangedNamespaces.
    let (code, j) = run_json(&["test", "run-namespaces", "--namespaces", "app.foo-test"]);
    assert_eq!(code, Some(0), "{j}");
    let (code, j) = run_json(&[
        "repl",
        "eval-code",
        "--code",
        "(alter-var-root #'app.foo/update! (constantly (fn [& _] -1)))",
    ]);
    assert_eq!(code, Some(0), "{j}");
    let (code, j) = run_json(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "app.foo-test",
        "--force-reload",
    ]);
    assert_eq!(
        code,
        Some(0),
        "managed --force-reload must reload source deps: {j}"
    );
    assert_eq!(
        j["ReloadedNamespaces"],
        serde_json::json!(["app.base", "app.foo", "app.foo-test"]),
        "{j}"
    );
    fs::write(
        root.join("src/app/foo.clj"),
        "(ns app.foo (:require [app.base :as base]))\n(def captured (base/v))\n(defn update! [a b c d] (+ a b c d 0))\n",
    )
    .unwrap();
    let (code, j) = run_json(&["test", "run-namespaces", "--namespaces", "app.foo-test"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(
        j["ChangedNamespaces"],
        serde_json::json!(["app.foo"]),
        "{j}"
    );
    assert_eq!(
        j["ChangedFiles"],
        serde_json::json!(["src/app/foo.clj"]),
        "{j}"
    );

    // 6. Non-git directory with --port: still reloads loaded source deps in topological order.
    fs::remove_dir_all(root.join(".git")).unwrap();
    fs::write(
        root.join("src/app/foo.clj"),
        "(ns app.foo (:require [app.base :as base]))\n(def captured (base/v))\n(defn update! [a b c d e] (+ a b c d e))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/app/foo_test.clj"),
        "(ns app.foo-test (:require [clojure.test :refer [deftest is]] [app.base :as base] [app.foo :as foo]))\n(deftest update-test (is (= 15 (foo/update! 1 2 3 4 5))) (is (= (base/v) foo/captured)))\n",
    )
    .unwrap();
    let (code, j) = run_json(&[
        "test",
        "run-namespaces",
        "--port",
        &port,
        "--namespaces",
        "app.foo-test",
    ]);
    assert_eq!(
        code,
        Some(0),
        "non-git --port run-namespaces must reload loaded source deps: {j}"
    );
    assert_eq!(j["TotalPass"], 2, "{j}");
}

#[test]
fn ansi_stripping_and_stack_trace_trimming() {
    use cljember::runner::{strip_ansi, trim_stack_traces};

    // 1. ANSI stripping covers SGR colors, 256-color, OSC, and preserves UTF-8.
    let colored = "\x1b[33m  clojure.test/test-var\x1b[0m  \x1b[37mtest.clj: 717\x1b[0m\n\x1b[1;31mエラー\x1b[0m \x1b]8;;https://example.com\x07link\x1b]8;;\x07\x1b[38;5;242m!\x1b[0m";
    assert_eq!(
        strip_ansi(colored),
        "  clojure.test/test-var  test.clj: 717\nエラー link!"
    );
    assert_eq!(strip_ansi("plain text"), "plain text");

    let project_ns: BTreeSet<String> = ["my.app.orders", "my.app.orders-test", "my.app.util"]
        .into_iter()
        .map(String::from)
        .collect();

    // 2. Standard clojure.stacktrace format with Caused by chain.
    let clj_trace = "\
Testing my.app.orders-test

ERROR in (create-order-test) (orders_test.clj:42)
expected: (= 200 (orders/create! {}))
  actual: clojure.lang.ArityException: Wrong number of args (4) passed to: my.app.orders/update!
 at clojure.lang.AFn.throwArity (AFn.java:429)
    clojure.lang.AFn.invoke (AFn.java:48)
    my.app.orders$create_BANG_.invokeStatic (orders.clj:15)
    my.app.orders_test$fn__12345.invokeStatic (orders_test.clj:42)
    my.app.orders_test/fn (orders_test.clj:40)
    clojure.test$test_var$fn__9856.invoke (test.clj:717)
    user$eval2428$fn__2429.invoke (NO_SOURCE_FILE:1)
    nrepl.middleware.interruptible_eval$evaluator.invoke (interruptible_eval.clj:106)
    java.lang.Thread.run (Thread.java:1583)
Caused by: java.lang.IllegalArgumentException: bad input
 at my.app.util$parse.invokeStatic (util.clj:8)
    clojure.lang.RestFn.invoke (RestFn.java:410)
    clojure.core$apply.invokeStatic (core.clj:667)

Ran 1 tests containing 1 assertions.
0 failures, 1 errors.
";
    let trimmed = trim_stack_traces(clj_trace, &project_ns);
    assert!(trimmed.contains("ERROR in (create-order-test)"));
    assert!(trimmed.contains("Wrong number of args (4) passed to: my.app.orders/update!"));
    assert!(trimmed.contains("my.app.orders$create_BANG_.invokeStatic (orders.clj:15)"));
    assert!(trimmed.contains("my.app.orders_test$fn__12345.invokeStatic (orders_test.clj:42)"));
    assert!(trimmed.contains("my.app.orders_test/fn (orders_test.clj:40)"));
    assert!(trimmed.contains("Caused by: java.lang.IllegalArgumentException: bad input"));
    assert!(trimmed.contains("my.app.util$parse.invokeStatic (util.clj:8)"));
    assert!(trimmed.contains("Ran 1 tests containing 1 assertions."));
    assert!(!trimmed.contains("clojure.test$test_var"), "{trimmed}");
    assert!(!trimmed.contains("nrepl.middleware"), "{trimmed}");
    assert!(!trimmed.contains("user$eval2428"), "{trimmed}");
    assert!(!trimmed.contains("java.lang.Thread.run"), "{trimmed}");
    assert!(
        trimmed.contains("6 non-project frames omitted; pass --full-trace to show all"),
        "{trimmed}"
    );
    assert!(
        trimmed.contains("2 non-project frames omitted; pass --full-trace to show all"),
        "{trimmed}"
    );

    // 3. io.aviso/pretty / clj-commons/pretty column-aligned format (including ANSI codes
    //    and a 0-indent widest frame).
    let pretty_trace = "\
java.lang.IllegalArgumentException: bad order
  \x1b[37m         clojure.lang.AFn.invoke          AFn.java:  48\x1b[0m
  \x1b[33m           my.app.orders/create!        orders.clj:  15\x1b[0m
  \x1b[33m        my.app.orders-test/fn      orders_test.clj:  42\x1b[0m
  \x1b[37m           clojure.test/test-var          test.clj: 717\x1b[0m
\x1b[37mnrepl.middleware.interruptible-eval/evaluator/run/fn  interruptible_eval.clj: 106\x1b[0m
  \x1b[37m nrepl.middleware.session/loop       session.clj: 230\x1b[0m
";
    let trimmed_pretty = trim_stack_traces(&strip_ansi(pretty_trace), &project_ns);
    assert!(trimmed_pretty.contains("java.lang.IllegalArgumentException: bad order"));
    assert!(trimmed_pretty.contains("my.app.orders/create!"));
    assert!(trimmed_pretty.contains("my.app.orders-test/fn"));
    assert!(
        !trimmed_pretty.contains("clojure.test/test-var"),
        "{trimmed_pretty}"
    );
    assert!(
        !trimmed_pretty.contains("nrepl.middleware"),
        "{trimmed_pretty}"
    );
    assert!(
        trimmed_pretty.contains("4 non-project frames omitted; pass --full-trace to show all"),
        "{trimmed_pretty}"
    );

    // 4. Java printStackTrace format with `... N more` and zero project frames fallback.
    let java_trace = "\
java.lang.RuntimeException: third-party boom
\tat lib.a.Foo.one(Foo.java:1)
\tat lib.a.Foo.two(Foo.java:2)
\tat lib.a.Foo.three(Foo.java:3)
\tat lib.a.Foo.four(Foo.java:4)
\t... 12 more
";
    let trimmed_java = trim_stack_traces(java_trace, &project_ns);
    assert!(trimmed_java.contains("lib.a.Foo.one"));
    assert!(trimmed_java.contains("lib.a.Foo.three"));
    assert!(!trimmed_java.contains("lib.a.Foo.four"), "{trimmed_java}");
    assert!(
        trimmed_java.contains("2 frames omitted; pass --full-trace to show all"),
        "{trimmed_java}"
    );

    // 5. Ordinary FAIL assertions are never altered.
    let fail_only =
        "FAIL in (eq-test) (orders_test.clj:10)\nexpected: (= 1 2)\n  actual: (not (= 1 2))\n";
    assert_eq!(trim_stack_traces(fail_only, &project_ns), fail_only);
}

#[test]
fn end_to_end_live_ansi_stripping_stack_trace_trimming_and_compile_errors() {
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
    let run_raw = |args: &[&str], extra_env: &[(&str, &str)]| {
        let mut cmd = Command::new(bin);
        cmd.env("XDG_RUNTIME_DIR", runtime.path())
            .env_remove("NO_COLOR")
            .args(args)
            .arg("--project-dir")
            .arg(pdir);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    fs::create_dir_all(root.join("src/my/app")).unwrap();
    fs::create_dir_all(root.join("test/my/app")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"]
            :deps {org.clojure/clojure {:mvn/version "1.12.0"}}
            :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/my/app/util.clj"),
        "(ns my.app.util)\n(defn parse [x] (throw (IllegalArgumentException. (str \"bad order: \" x))))\n",
    )
    .unwrap();
    fs::write(
        root.join("src/my/app/orders.clj"),
        "(ns my.app.orders (:require [my.app.util :as util]))\n(defn create! [x]\n  (try (util/parse x)\n    (catch Exception e (throw (IllegalStateException. \"create failed\" e)))))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/my/app/orders_test.clj"),
        "(ns my.app.orders-test\n  (:require [clojure.test :refer [deftest is with-test-out]]\n            [my.app.orders :as orders]))\n\n(deftest boom-test\n  (with-test-out\n    (println \"\\u001b[33mcolored-line\\u001b[0m\"))\n  (is (= 1 (orders/create! 99))))\n",
    )
    .unwrap();
    init_git_repo(root);

    // 1. Default piped output (non-TTY): strips ANSI and trims stack traces to project frames + cause.
    for fmt in ["table", "text", "json"] {
        let (code, stdout, stderr) = run_raw(
            &[
                "test",
                "run-namespaces",
                "--namespaces",
                "my.app.orders-test",
                "--output",
                fmt,
                "--timeout-ms",
                "120000",
            ],
            &[],
        );
        assert_eq!(
            code,
            Some(254),
            "fmt={fmt}\nstdout={stdout}\nstderr={stderr}"
        );
        assert!(
            !stdout.contains('\x1b'),
            "piped {fmt} output must not contain ANSI escapes:\n{stdout}"
        );
        assert!(stdout.contains("colored-line"), "fmt={fmt}:\n{stdout}");
        assert!(stdout.contains("create failed"), "fmt={fmt}:\n{stdout}");
        assert!(
            stdout.contains("Caused by: java.lang.IllegalArgumentException: bad order: 99"),
            "fmt={fmt}:\n{stdout}"
        );
        assert!(stdout.contains("my.app.orders"), "fmt={fmt}:\n{stdout}");
        assert!(stdout.contains("my.app.util"), "fmt={fmt}:\n{stdout}");
        assert!(
            !stdout.contains("clojure.test$test_var"),
            "framework frames must be trimmed by default in {fmt}:\n{stdout}"
        );
        assert!(
            !stdout.contains("nrepl.middleware"),
            "nREPL frames must be trimmed by default in {fmt}:\n{stdout}"
        );
        assert!(
            stdout.contains("non-project frames omitted; pass --full-trace to show all"),
            "fmt={fmt}:\n{stdout}"
        );
    }

    // 2. --color preserves ANSI when piped; --no-color and NO_COLOR strip it.
    let (code, stdout, _) = run_raw(
        &[
            "test",
            "run-namespaces",
            "--namespaces",
            "my.app.orders-test",
            "--output",
            "table",
            "--color",
        ],
        &[],
    );
    assert_eq!(code, Some(254));
    assert!(
        stdout.contains("\x1b[33mcolored-line\x1b[0m"),
        "--color must preserve ANSI:\n{stdout}"
    );
    let (code, stdout, _) = run_raw(
        &[
            "test",
            "run-namespaces",
            "--namespaces",
            "my.app.orders-test",
            "--output",
            "table",
            "--no-color",
        ],
        &[],
    );
    assert_eq!(code, Some(254));
    assert!(
        !stdout.contains('\x1b'),
        "--no-color must strip ANSI:\n{stdout}"
    );

    // 3. --full-trace restores full untrimmed stack traces.
    let (code, stdout, _) = run_raw(
        &[
            "test",
            "run-namespaces",
            "--namespaces",
            "my.app.orders-test",
            "--output",
            "table",
            "--full-trace",
        ],
        &[],
    );
    assert_eq!(code, Some(254));
    assert!(
        stdout.contains("clojure.test$test_var"),
        "--full-trace must include clojure.test frames:\n{stdout}"
    );
    assert!(
        !stdout.contains("omitted; pass --full-trace"),
        "--full-trace must not omit frames:\n{stdout}"
    );

    // 4. Reload compile error (unknown var prom/deref on line 6): every output mode must print
    //    the file, line, and root-cause message (`No such var: prom/deref`).
    fs::write(
        root.join("test/my/app/orders_test.clj"),
        "(ns my.app.orders-test\n  (:require [clojure.test :refer [deftest is]]\n            [clojure.string :as prom]))\n\n(deftest bad-var-test\n  (is (= 1 (prom/deref :x))))\n",
    )
    .unwrap();
    for fmt in ["table", "text", "json"] {
        let (code, stdout, stderr) = run_raw(
            &[
                "test",
                "run-namespaces",
                "--namespaces",
                "my.app.orders-test",
                "--output",
                fmt,
            ],
            &[],
        );
        assert_eq!(
            code,
            Some(254),
            "fmt={fmt}\nstdout={stdout}\nstderr={stderr}"
        );
        assert!(stdout.contains("COMPILE_ERROR"), "fmt={fmt}:\n{stdout}");
        assert!(
            stdout.contains("orders_test.clj:6:"),
            "compile error must show file and line in {fmt}:\n{stdout}"
        );
        assert!(
            stdout.contains("No such var: prom/deref"),
            "compile error must show root cause in {fmt}:\n{stdout}"
        );
    }

    // 5. Never-loaded namespace compile error (hits run-one catch): must also include file,
    //    line, and root-cause message in every output mode.
    fs::write(
        root.join("test/my/app/broken_test.clj"),
        "(ns my.app.broken-test\n  (:require [clojure.test :refer [deftest is]]\n            [clojure.string :as prom]))\n\n(deftest broken-var-test\n  (is (= 1 (prom/deref :x))))\n",
    )
    .unwrap();
    for fmt in ["table", "text", "json"] {
        let (code, stdout, stderr) = run_raw(
            &[
                "test",
                "run-namespaces",
                "--namespaces",
                "my.app.broken-test",
                "--output",
                fmt,
            ],
            &[],
        );
        assert_eq!(
            code,
            Some(254),
            "fmt={fmt}\nstdout={stdout}\nstderr={stderr}"
        );
        assert!(
            stdout.contains("broken_test.clj:6:"),
            "unloaded compile error must show file and line in {fmt}:\n{stdout}"
        );
        assert!(
            stdout.contains("No such var: prom/deref"),
            "unloaded compile error must show root cause in {fmt}:\n{stdout}"
        );
    }
}

#[test]
fn deps_edn_utf8_and_literals() {
    use cljember::deps_edn::parse_edn;

    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/日本語")).unwrap();
    fs::create_dir_all(root.join("test/あ")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src/日本語" #?(:clj "src" :cljs "src-cljs") #?@(:cljs ["js"] :clj ["test/\u3042"])]
            :deps {org.clojure/clojure {:mvn/version #?(:clj "1.12.0" :cljs "0.0.0")}}
            :aliases {:other {:main-opts ["\"" \" \; \} \newline \space \u3042 \あ]}
                      :test {:extra-paths [#?(:default "test/あ" :clj "ignored")]}}}"#,
    )
    .unwrap();
    fs::write(
        root.join(".cljember.edn"),
        r#"{:env {"GREETING" "こんにちは-\u3042" #?(:cljs "JS" :clj "MODE") #?(:clj "jvm")}}"#,
    )
    .unwrap();

    let cfg = resolve_project_config(root, &[], &[]).unwrap();
    assert!(
        cfg.active_paths.contains(&"src/日本語".to_string()),
        "UTF-8 path preserved: {:?}",
        cfg.active_paths
    );
    assert!(
        cfg.active_paths.contains(&"test/あ".to_string()),
        "\\u3042 and #?@ splicing resolved: {:?}",
        cfg.active_paths
    );
    assert_eq!(
        cfg.extra_env.get("GREETING").map(String::as_str),
        Some("こんにちは-あ")
    );
    assert_eq!(cfg.extra_env.get("MODE").map(String::as_str), Some("jvm"));

    // Invalid string escape and trailing junk must return Err rather than corrupting or ignoring.
    assert!(parse_edn(r#"{:a "\q"}"#).is_err());
    assert!(parse_edn(r#"{:a "\u12GZ"}"#).is_err());
    assert!(parse_edn("{:a 1}}").is_err());
}

fn bencode_dict(entries: &[(&str, Value)]) -> Vec<u8> {
    let mut m = BTreeMap::new();
    for (k, v) in entries {
        m.insert((*k).to_string(), v.clone());
    }
    let mut out = Vec::new();
    Value::Dict(m).encode(&mut out);
    out
}

#[test]
fn bencode_limits_and_timeout() {
    use cljember::bencode::NreplClient;
    use std::io::{BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    // 1. Oversized byte-string prefix and 1,000-level nesting must fail cleanly without OOM or stack overflow.
    assert!(
        decode_from_reader(&mut Cursor::new(b"999999999999:abc".to_vec())).is_err(),
        "999999999999: must be rejected without allocating"
    );
    let mut deep = vec![b'l'; 1000];
    deep.extend(std::iter::repeat_n(b'e', 1000));
    let mut cur = Cursor::new(deep);
    assert!(
        decode_from_reader(&mut cur).is_err(),
        "1000-level bencode list must exceed nesting limit"
    );

    // 2. Unterminated long integer / length tokens must fail cleanly.
    let mut huge_int = vec![b'i'];
    huge_int.extend(std::iter::repeat_n(b'9', 200));
    assert!(decode_from_reader(&mut Cursor::new(huge_int)).is_err());

    let huge_len_tok = vec![b'9'; 200];
    assert!(decode_from_reader(&mut Cursor::new(huge_len_tok)).is_err());

    // 3. Mid-frame timeout must trigger an interrupt over a separate TCP connection.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_ops: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_ops);

    let server = std::thread::spawn(move || {
        // Connection 1: handle `clone`, then stall mid-frame on `eval`.
        let (mut conn1, _) = listener.accept().unwrap();
        conn1
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut r1 = BufReader::new(conn1.try_clone().unwrap());
        let req1 = decode_from_reader(&mut r1).unwrap();
        assert_eq!(req1.get_str("op"), Some("clone"));
        let id1 = req1.get_str("id").unwrap().to_string();
        let resp1 = bencode_dict(&[
            ("id", Value::str_val(id1)),
            ("new-session", Value::str_val("sess-1")),
            ("status", Value::List(vec![Value::str_val("done")])),
        ]);
        conn1.write_all(&resp1).unwrap();
        conn1.flush().unwrap();

        let req2 = decode_from_reader(&mut r1).unwrap();
        assert_eq!(req2.get_str("op"), Some("eval"));
        let id2 = req2.get_str("id").unwrap().to_string();
        // Send a partial Bencode dictionary frame and stall so timeout occurs mid-frame.
        write!(conn1, "d2:id{}:{}", id2.len(), id2).unwrap();
        conn1.flush().unwrap();

        // Accept follow-up separate TCP connections for `interrupt` (and `close` on Drop).
        // Polling with a deadline keeps a missing connection an assertion failure, not a hang.
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut accepted = 0;
        while accepted < 2 && std::time::Instant::now() < deadline {
            let Ok((mut conn_aux, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            accepted += 1;
            conn_aux.set_nonblocking(false).unwrap();
            let _ = conn_aux.set_read_timeout(Some(Duration::from_secs(2)));
            let mut r_aux = BufReader::new(conn_aux.try_clone().unwrap());
            if let Ok(req_aux) = decode_from_reader(&mut r_aux) {
                if let Some(op) = req_aux.get_str("op") {
                    seen_clone.lock().unwrap().push(op.to_string());
                }
                if let Some(aux_id) = req_aux.get_str("id") {
                    let done = bencode_dict(&[
                        ("id", Value::str_val(aux_id)),
                        ("status", Value::List(vec![Value::str_val("done")])),
                    ]);
                    let _ = conn_aux.write_all(&done);
                    let _ = conn_aux.flush();
                }
            }
        }
        drop(conn1);
    });

    {
        let mut client = NreplClient::connect(port, Duration::from_millis(300)).unwrap();
        let err = client.eval("(+ 1 2)", None, 1024).unwrap_err();
        assert!(err.contains("bencode"), "expected bencode timeout: {err}");
    }
    server.join().unwrap();
    let ops = seen_ops.lock().unwrap().clone();
    assert!(
        ops.iter().any(|op| op == "interrupt"),
        "expected separate-connection interrupt on mid-frame timeout, got: {ops:?}"
    );
}

#[test]
fn nrepl_status_fail_closed() {
    use cljember::bencode::NreplClient;
    use std::io::{BufReader, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    // 1. Mock nREPL server testing:
    //    (a) `eval-code --ns no.such.ns` receiving `namespace-not-found` -> exit 254 EVAL_ERROR
    //    (b) `max_bytes` value truncation preserving prefix instead of dropping value
    //    (c) `test run-changed` reload receiving bare `done` without OK marker -> Err (exit 255)
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            while let Ok(req) = decode_from_reader(&mut reader) {
                let op = req.get_str("op").unwrap_or("");
                let id = req.get_str("id").unwrap_or("").to_string();
                match op {
                    "describe" => {
                        let resp = bencode_dict(&[
                            ("id", Value::str_val(&id)),
                            ("ops", Value::Dict(BTreeMap::new())),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ]);
                        if stream.write_all(&resp).is_err() {
                            break;
                        }
                    }
                    "clone" => {
                        let resp = bencode_dict(&[
                            ("id", Value::str_val(&id)),
                            ("new-session", Value::str_val("mock-sess")),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ]);
                        if stream.write_all(&resp).is_err() {
                            break;
                        }
                    }
                    "close" => {
                        let resp = bencode_dict(&[
                            ("id", Value::str_val(&id)),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ]);
                        let _ = stream.write_all(&resp);
                        break;
                    }
                    "eval" => {
                        let code = req.get_str("code").unwrap_or("");
                        let ns = req.get_str("ns");
                        let resp = if code.contains("__cljember-preload") {
                            bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("value", Value::str_val("\"none\"")),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ])
                        } else if ns == Some("no.such.ns") {
                            bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                (
                                    "status",
                                    Value::List(vec![
                                        Value::str_val("namespace-not-found"),
                                        Value::str_val("error"),
                                        Value::str_val("done"),
                                    ]),
                                ),
                            ])
                        } else if code.contains("LARGE_VALUE") {
                            let big = format!("\"{}\"", "x".repeat(200));
                            bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("value", Value::str_val(big)),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ])
                        } else if code == "STOP_SERVER" {
                            let done = bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ]);
                            let _ = stream.write_all(&done);
                            return;
                        } else {
                            // Reload or generic eval: return bare `done` with NO marker!
                            bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ])
                        };
                        if stream.write_all(&resp).is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
                let _ = stream.flush();
            }
        }
    });

    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"src\"]}\n").unwrap();
    fs::write(root.join("src/demo/a.clj"), "(ns demo.a)\n(defn f [] 1)\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_cljember");
    let port_str = port.to_string();

    // (a) namespace-not-found -> exit 254, EVAL_ERROR
    let out = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--ns",
            "no.such.ns",
            "--code",
            "(+ 1 2)",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(254),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["Status"], "EVAL_ERROR");
    assert!(j["Exception"].as_str().unwrap_or("").contains("no.such.ns"));

    // (b) max_bytes truncation preserves value prefix
    let mut client = NreplClient::connect(port, Duration::from_secs(2)).unwrap();
    let trunc_resp = client.eval("LARGE_VALUE", None, 32).unwrap();
    assert!(trunc_resp.truncated);
    assert!(
        !trunc_resp.values.is_empty(),
        "oversized value must retain prefix"
    );
    assert_eq!(trunc_resp.values[0].len(), 32);

    // (c) reload receiving bare `done` without OK marker -> fail-closed Err (exit 255)
    let reload_out = Command::new(bin)
        .args([
            "test",
            "run-changed",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--paths",
            "src/demo/a.clj",
            "--no-lint",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        reload_out.status.code(),
        Some(255),
        "bare done without reload marker must fail closed: stdout={} stderr={}",
        String::from_utf8_lossy(&reload_out.stdout),
        String::from_utf8_lossy(&reload_out.stderr)
    );

    let _ = client.eval("STOP_SERVER", None, 64);
    drop(client);
    server.join().unwrap();
}

#[test]
fn end_to_end_live_eval_code_read_cond() {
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
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"] :deps {org.clojure/clojure {:mvn/version "1.12.0"}}}"#,
    )
    .unwrap();
    fs::write(root.join("src/demo/core.cljc"), "(ns demo.core)\n").unwrap();

    // 1. Reader conditional in eval-code
    let out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            pdir,
            "--code",
            "#?(:clj 42 :cljs 0)",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "eval-code read-cond failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["Status"], "OK");
    assert_eq!(j["Values"], serde_json::json!(["42"]));

    // 2. Non-existent --ns returns exit 254 EVAL_ERROR (never silent OK)
    let bad_ns = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            pdir,
            "--ns",
            "no.such.ns",
            "--code",
            "(+ 1 2)",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        bad_ns.status.code(),
        Some(254),
        "{:?}",
        String::from_utf8_lossy(&bad_ns.stdout)
    );
    let jb: serde_json::Value = serde_json::from_slice(&bad_ns.stdout).unwrap();
    assert_eq!(jb["Status"], "EVAL_ERROR");

    // 3. Oversized eval value retains prefix and sets Truncated = true
    let big = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            pdir,
            "--code",
            "(apply str (repeat 200 \"z\"))",
            "--max-bytes",
            "40",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert!(big.status.success());
    let jbig: serde_json::Value = serde_json::from_slice(&big.stdout).unwrap();
    assert_eq!(jbig["Status"], "OK");
    assert_eq!(jbig["Truncated"], true);
    let v0 = jbig["Values"][0].as_str().expect("truncated value prefix");
    assert!(v0.starts_with("\"zzzz") && v0.len() <= 40, "got {v0:?}");
}

#[test]
fn concurrent_session_attach() {
    use cljember::daemon::{
        ManagedSessionState, ensure_session, load_state, project_hash, save_state, stop_session,
    };
    use std::io::{BufReader, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    let _env_lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"src\"]}\n").unwrap();

    let runtime = TempDir::new().unwrap();
    // Point XDG_RUNTIME_DIR to an isolated directory for this test.
    struct EnvGuard(Option<std::ffi::OsString>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => unsafe { std::env::set_var("XDG_RUNTIME_DIR", v) },
                None => unsafe { std::env::remove_var("XDG_RUNTIME_DIR") },
            }
        }
    }
    let _env_guard = EnvGuard(std::env::var_os("XDG_RUNTIME_DIR"));
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", runtime.path()) };

    let rdir = cljember::daemon::runtime_dir().unwrap();
    let (canon, hash) = project_hash(root).unwrap();
    let state_path = rdir.join(format!("{hash}.json"));

    // 1. Corrupt JSON in state file must be distinguished from an absent state file.
    fs::write(&state_path, "{corrupt-json").unwrap();
    assert!(
        load_state(root).is_err(),
        "corrupt state JSON must return Err rather than None"
    );
    fs::remove_file(&state_path).unwrap();
    assert!(load_state(root).unwrap().1.is_none());

    // 2. Concurrent atomic save_state and load_state must never observe partial/unparseable JSON.
    let sample_state = ManagedSessionState {
        socket: None,
        project_dir: canon.to_string_lossy().into_owned(),
        pid: std::process::id(),
        pid_start_time: cljember::daemon::process_start_time(std::process::id()),
        port: 12345,
        aliases: vec!["test".to_string()],
        manifest_hash: "abc123".to_string(),
        started_at_ms: 100,
        last_used_ms: 100,
        idle_ttl_sec: 1800,
        log_path: rdir
            .join(format!("{hash}.log"))
            .to_string_lossy()
            .into_owned(),
        touch_path: rdir
            .join(format!("{hash}.touch"))
            .to_string_lossy()
            .into_owned(),
        ast_snapshots: BTreeMap::new(),
        git_head: Some("deadbeef".to_string()),
        file_hashes: BTreeMap::from([("src/a.clj".to_string(), "h1".to_string())]),
        pending_reload: BTreeSet::new(),
        dirty_test_ns: BTreeSet::new(),
    };
    save_state(&state_path, &sample_state).unwrap();

    let barrier = Arc::new(Barrier::new(8));
    std::thread::scope(|scope| {
        for w in 0..4u64 {
            let b = Arc::clone(&barrier);
            let sp = state_path.clone();
            let mut st = sample_state.clone();
            scope.spawn(move || {
                b.wait();
                for iter in 0..40u64 {
                    st.last_used_ms = w * 1000 + iter;
                    save_state(&sp, &st).unwrap();
                }
            });
        }
        for _ in 0..4 {
            let b = Arc::clone(&barrier);
            scope.spawn(move || {
                b.wait();
                for _ in 0..40 {
                    let loaded = load_state(root).expect("concurrent load_state must not fail");
                    assert!(
                        loaded.1.is_some(),
                        "concurrent load_state must never see empty/truncated file"
                    );
                }
            });
        }
    });
    fs::remove_file(&state_path).unwrap();

    // 3. 6 concurrent ensure_session calls from cold state must spawn exactly 1 daemon process.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_port = listener.local_addr().unwrap().port();
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_server = Arc::clone(&stop_flag);
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_server.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut r = BufReader::new(stream.try_clone().unwrap());
                    if let Ok(req) = decode_from_reader(&mut r)
                        && let Some(id) = req.get_str("id")
                    {
                        let resp = bencode_dict(&[
                            ("id", Value::str_val(id)),
                            ("ops", Value::Dict(BTreeMap::new())),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ]);
                        let _ = stream.write_all(&resp);
                        let _ = stream.flush();
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });

    let fake_bin_dir = TempDir::new().unwrap();
    let spawn_log = fake_bin_dir.path().join("spawns.log");
    let fake_clj = fake_bin_dir.path().join("clojure");
    fs::write(
        &fake_clj,
        format!(
            "#!/bin/sh\necho $$ >> \"{}\"\necho \"nREPL server started on port {mock_port}\"\nexec sleep 30\n",
            spawn_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_clj, fs::Permissions::from_mode(0o755)).unwrap();

    // Only the mock daemon should see this executable. Other tests probe
    // for a real Clojure CLI concurrently.
    let mut cfg = resolve_project_config(root, &[], &[]).unwrap();
    let path = format!(
        "{}:{}",
        fake_bin_dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    cfg.extra_env.insert("PATH".into(), path);
    let attach_barrier = Arc::new(Barrier::new(6));
    let pids: Vec<u32> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let b = Arc::clone(&attach_barrier);
                let cfg_ref = &cfg;
                scope.spawn(move || {
                    b.wait();
                    let (summary, _, _) =
                        ensure_session(root, cfg_ref, None, false, 1800, Duration::from_secs(10))
                            .unwrap();
                    assert_eq!(summary.port, mock_port);
                    summary.pid.unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    for p in &pids {
        assert_eq!(*p, pids[0], "all concurrent callers must converge on 1 PID");
    }
    let spawns = fs::read_to_string(&spawn_log).unwrap();
    assert_eq!(
        spawns.lines().count(),
        1,
        "clojure must be spawned exactly once, got:\n{spawns}"
    );

    assert!(stop_session(root).unwrap());
    assert!(!state_path.exists(), "stop_session must remove state file");
    // A late save_state_if_current for the stopped PID must never resurrect state or touch files.
    assert!(
        !cljember::daemon::save_state_if_current(root, &state_path, &sample_state).unwrap(),
        "save_state_if_current must reject stale/stopped session state"
    );
    assert!(
        !state_path.exists(),
        "stopped state file must not resurrect"
    );
    stop_flag.store(true, std::sync::atomic::Ordering::Relaxed);
    server.join().unwrap();
}

#[test]
fn daemon_lifecycle_cleanup() {
    use cljember::code_intel::build_repo_context;
    use cljember::daemon::{
        ManagedSessionState, ensure_session, list_sessions, process_start_time, project_hash,
        save_state, stop_session,
    };
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.0.id() as libc::pid_t, libc::SIGCONT);
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let _env_lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"src\"]}\n").unwrap();
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn f [] 1)\n",
    )
    .unwrap();

    let runtime = TempDir::new().unwrap();
    struct EnvGuard(Option<std::ffi::OsString>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => unsafe { std::env::set_var("XDG_RUNTIME_DIR", v) },
                None => unsafe { std::env::remove_var("XDG_RUNTIME_DIR") },
            }
        }
    }
    let _env_guard = EnvGuard(std::env::var_os("XDG_RUNTIME_DIR"));
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", runtime.path()) };

    let rdir = cljember::daemon::runtime_dir().unwrap();
    let (canon, hash) = project_hash(root).unwrap();
    let cfg = resolve_project_config(root, &[], &[]).unwrap();

    // 1. build_repo_context cache must be written with mode 0600.
    let ctx = build_repo_context(root, &cfg, 4000).unwrap();
    assert!(ctx.contains("demo.core"));
    let ctx_path = rdir.join(format!("{hash}.context.txt"));
    assert!(ctx_path.exists());
    let ctx_mode = fs::symlink_metadata(&ctx_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(ctx_mode, 0o600, ".context.txt must have 0600 permissions");

    // 2. `.nrepl-port` discovered session must return None state and never touch managed files.
    let mut dummy = ChildGuard(Command::new("sleep").arg("60").spawn().unwrap());
    let dummy_pid = dummy.0.id();
    let state_path = rdir.join(format!("{hash}.json"));
    let touch_path = rdir.join(format!("{hash}.touch"));
    let log_path = rdir.join(format!("{hash}.log"));
    let graph_path = rdir.join(format!("{hash}.graph-v3"));
    fs::write(&touch_path, "12345").unwrap();
    fs::write(&log_path, "managed log").unwrap();
    fs::write(&graph_path, "{}").unwrap();

    // Bind an unresponsive TCP socket for the paused managed daemon.
    let paused_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let paused_port = paused_listener.local_addr().unwrap().port();

    let managed_st = ManagedSessionState {
        socket: None,
        project_dir: canon.to_string_lossy().into_owned(),
        pid: dummy_pid,
        pid_start_time: process_start_time(dummy_pid),
        port: paused_port,
        aliases: Vec::new(),
        manifest_hash: "mhash".to_string(),
        started_at_ms: 100,
        last_used_ms: 100,
        idle_ttl_sec: 1800,
        log_path: log_path.to_string_lossy().into_owned(),
        touch_path: touch_path.to_string_lossy().into_owned(),
        ast_snapshots: BTreeMap::new(),
        git_head: None,
        file_hashes: BTreeMap::new(),
        pending_reload: BTreeSet::new(),
        dirty_test_ns: BTreeSet::new(),
    };
    save_state(&state_path, &managed_st).unwrap();
    let old_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::open(&touch_path)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    fs::File::open(&state_path)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    // Start a separate mock nREPL for `.nrepl-port`: a JVM Clojure nREPL running in this project.
    let disc_dir = fs::canonicalize(root).unwrap();
    let disc_mock = MockNreplServer::start(move |req| {
        req.code
            .as_deref()
            .is_some_and(|c| c.contains("user.dir"))
            .then(|| {
                MockEvalReply::Frames(vec![bencode_dict(&[
                    ("id", Value::str_val(&req.id)),
                    (
                        "value",
                        Value::str_val(serde_json::to_string(&disc_dir).unwrap()),
                    ),
                    ("status", Value::List(vec![Value::str_val("done")])),
                ])])
            })
    });
    let disc_port = disc_mock.port();
    fs::write(root.join(".nrepl-port"), disc_port.to_string()).unwrap();
    let (disc_summary, disc_state, _) =
        ensure_session(root, &cfg, None, false, 1800, Duration::from_secs(5)).unwrap();

    // A reachable nREPL that is another runtime, or a JVM running elsewhere, is never shared:
    // cljember warns and falls back to the managed session.
    use cljember::daemon::{DotNreplPort, inspect_dot_nrepl_port};
    let canon_root = fs::canonicalize(root).unwrap();
    assert_eq!(
        inspect_dot_nrepl_port(&canon_root),
        DotNreplPort::Accepted(disc_port)
    );
    let elsewhere = TempDir::new().unwrap();
    let elsewhere_dir = fs::canonicalize(elsewhere.path()).unwrap();
    fs::write(elsewhere.path().join(".nrepl-port"), disc_port.to_string()).unwrap();
    match inspect_dot_nrepl_port(&elsewhere_dir) {
        DotNreplPort::Rejected { port, reason } => {
            assert_eq!(port, disc_port);
            assert!(reason.contains("working directory"), "{reason}");
        }
        other => panic!("a JVM running in another directory must be rejected: {other:?}"),
    }
    let babashka = MockNreplServer::with_describe(
        bencode_dict(&[(
            "babashka",
            Value::Dict(BTreeMap::from([(
                "version-string".to_string(),
                Value::str_val("1.4.0"),
            )])),
        )]),
        |_| None,
    );
    fs::write(root.join(".nrepl-port"), babashka.port().to_string()).unwrap();
    match inspect_dot_nrepl_port(&canon_root) {
        DotNreplPort::Rejected { reason, .. } => {
            assert!(reason.contains("not a JVM Clojure nREPL"), "{reason}");
        }
        other => panic!("a Babashka nREPL must be rejected: {other:?}"),
    }
    fs::write(root.join(".nrepl-port"), "1").unwrap();
    assert_eq!(inspect_dot_nrepl_port(&canon_root), DotNreplPort::Absent);
    fs::remove_file(root.join(".nrepl-port")).unwrap();

    assert_eq!(disc_summary.kind, "discovered");
    assert!(
        disc_state.is_none(),
        "discovered session must not borrow managed state"
    );
    assert_eq!(
        fs::metadata(&touch_path).unwrap().modified().unwrap(),
        old_time
    );
    assert_eq!(
        fs::metadata(&state_path).unwrap().modified().unwrap(),
        old_time
    );

    // 3. SIGSTOPped / unresponsive live daemon must NEVER have its .json deleted by list-sessions.
    unsafe {
        libc::kill(dummy_pid as libc::pid_t, libc::SIGSTOP);
    }
    let listed = list_sessions(false).unwrap();
    unsafe {
        libc::kill(dummy_pid as libc::pid_t, libc::SIGCONT);
    }
    assert!(
        state_path.exists(),
        "list_sessions must not delete .json of a live SIGSTOPped daemon"
    );
    assert!(
        listed.iter().any(|s| s.pid == Some(dummy_pid)),
        "live SIGSTOPped daemon must remain listed: {listed:?}"
    );

    // 4. stop_session kills the live daemon and cleans up .json, .touch, .log, .context.txt, .graph-v*.
    assert!(stop_session(root).unwrap());
    let _ = dummy.0.wait();
    for p in [&state_path, &touch_path, &log_path, &ctx_path, &graph_path] {
        assert!(
            !p.exists(),
            "stop_session must clean up {}, but it still exists",
            p.display()
        );
    }

    // 5. Dead daemon artifacts must be cleaned up together by list_sessions.
    let mut dead_st = managed_st.clone();
    dead_st.pid = 999_999_991;
    dead_st.pid_start_time = Some("dead-token".to_string());
    save_state(&state_path, &dead_st).unwrap();
    fs::write(&touch_path, "1").unwrap();
    fs::write(&log_path, "dead log").unwrap();
    fs::write(&ctx_path, "dead ctx").unwrap();
    fs::write(&graph_path, "{}").unwrap();
    let after_dead = list_sessions(false).unwrap();
    assert!(!after_dead.iter().any(|s| s.pid == Some(999_999_991)));
    for p in [&state_path, &touch_path, &log_path, &ctx_path, &graph_path] {
        assert!(
            !p.exists(),
            "list_sessions must clean up dead session file {}",
            p.display()
        );
    }
    drop(paused_listener);
}

#[test]
fn daemon_and_scan_boundaries() {
    use cljember::daemon::{compute_manifest_hash, read_log_tail};
    use std::io::{BufReader, Seek, SeekFrom, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let _env_lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"src\"]}\n").unwrap();
    fs::write(
        root.join("src/demo/ok.clj"),
        "(ns demo.ok)\n(defn f [] 1)\n",
    )
    .unwrap();

    let cfg = resolve_project_config(root, &[], &[]).unwrap();

    // 1. CLJEMBER_FAST_BOOT=1 and CLJ_CONFIG/deps.edn must affect compute_manifest_hash.
    struct RestoreVar(&'static str, Option<std::ffi::OsString>);
    impl Drop for RestoreVar {
        fn drop(&mut self) {
            match &self.1 {
                Some(v) => unsafe { std::env::set_var(self.0, v) },
                None => unsafe { std::env::remove_var(self.0) },
            }
        }
    }
    let _g_fast = RestoreVar("CLJEMBER_FAST_BOOT", std::env::var_os("CLJEMBER_FAST_BOOT"));
    let _g_clj = RestoreVar("CLJ_CONFIG", std::env::var_os("CLJ_CONFIG"));
    unsafe {
        std::env::remove_var("CLJEMBER_FAST_BOOT");
        std::env::remove_var("CLJ_CONFIG");
    }
    let base_hash = compute_manifest_hash(root, &cfg);
    unsafe { std::env::set_var("CLJEMBER_FAST_BOOT", "1") };
    let fast_hash = compute_manifest_hash(root, &cfg);
    assert_ne!(
        base_hash, fast_hash,
        "CLJEMBER_FAST_BOOT=1 must change compute_manifest_hash"
    );
    unsafe { std::env::remove_var("CLJEMBER_FAST_BOOT") };

    let clj_cfg_dir = TempDir::new().unwrap();
    fs::write(
        clj_cfg_dir.path().join("deps.edn"),
        "{:aliases {:user {:jvm-opts [\"-Xmx1g\"]}}}\n",
    )
    .unwrap();
    unsafe { std::env::set_var("CLJ_CONFIG", clj_cfg_dir.path()) };
    let clj_cfg_hash = compute_manifest_hash(root, &cfg);
    assert_ne!(
        base_hash, clj_cfg_hash,
        "CLJ_CONFIG/deps.edn must change compute_manifest_hash"
    );
    unsafe { std::env::remove_var("CLJ_CONFIG") };

    // 2. 50 MB sparse/dummy log: read_log_tail seeks only the tail quickly without reading 50 MB.
    let big_log = td.path().join("huge.log");
    {
        let mut f = fs::File::create(&big_log).unwrap();
        f.seek(SeekFrom::Start(50 * 1024 * 1024)).unwrap();
        f.write_all("日本語テール行\nFINAL_LOG_LINE\n".as_bytes())
            .unwrap();
    }
    let t0 = Instant::now();
    let tail = read_log_tail(&big_log, 64);
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "50 MB read_log_tail took {:?}",
        t0.elapsed()
    );
    assert!(tail.contains("FINAL_LOG_LINE"), "tail={tail:?}");

    // 3. XDG_RUNTIME_DIR parent directory must reject symlinks and world-writable permissions.
    let _g_xdg = RestoreVar("XDG_RUNTIME_DIR", std::env::var_os("XDG_RUNTIME_DIR"));
    let real_xdg = TempDir::new().unwrap();
    let sym_parent = TempDir::new().unwrap();
    let sym_xdg = sym_parent.path().join("xdg-link");
    std::os::unix::fs::symlink(real_xdg.path(), &sym_xdg).unwrap();
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", &sym_xdg) };
    assert!(
        cljember::daemon::runtime_dir().is_err(),
        "symlink XDG_RUNTIME_DIR must be rejected"
    );

    let world_xdg = TempDir::new().unwrap();
    fs::set_permissions(world_xdg.path(), fs::Permissions::from_mode(0o777)).unwrap();
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", world_xdg.path()) };
    assert!(
        cljember::daemon::runtime_dir().is_err(),
        "world-writable XDG_RUNTIME_DIR must be rejected"
    );
    drop(_g_xdg);

    // 4. StopSessionReport.project_dir must be canonicalized even when invoked with `.`.
    let runtime = TempDir::new().unwrap();
    let bin = env!("CARGO_BIN_EXE_cljember");
    let stop_out = Command::new(bin)
        .current_dir(root)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "stop-session",
            "--project-dir",
            ".",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert!(stop_out.status.success());
    let stop_json: serde_json::Value = serde_json::from_slice(&stop_out.stdout).unwrap();
    assert_eq!(
        stop_json["ProjectDir"].as_str(),
        Some(fs::canonicalize(root).unwrap().to_string_lossy().as_ref()),
        "StopSessionReport.ProjectDir must be canonicalized: {stop_json}"
    );

    // 5. await_preload wait_ms must stay strictly below a short --timeout-ms (e.g. 1200 ms).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_preload_expr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let seen_expr_clone = std::sync::Arc::clone(&seen_preload_expr);
    let server = std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut r = BufReader::new(stream.try_clone().unwrap());
            while let Ok(req) = decode_from_reader(&mut r) {
                let op = req.get_str("op").unwrap_or("");
                let id = req.get_str("id").unwrap_or("").to_string();
                match op {
                    "describe" => {
                        let resp = bencode_dict(&[
                            ("id", Value::str_val(&id)),
                            ("ops", Value::Dict(BTreeMap::new())),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ]);
                        let _ = stream.write_all(&resp);
                    }
                    "clone" => {
                        let resp = bencode_dict(&[
                            ("id", Value::str_val(&id)),
                            ("new-session", Value::str_val("s")),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ]);
                        let _ = stream.write_all(&resp);
                    }
                    "eval" => {
                        let code = req.get_str("code").unwrap_or("");
                        if code.contains("__cljember-preload") {
                            *seen_expr_clone.lock().unwrap() = code.to_string();
                            let resp = bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("value", Value::str_val("\"timeout\"")),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ]);
                            let _ = stream.write_all(&resp);
                        } else {
                            let resp = bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("value", Value::str_val("\"2\"")),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ]);
                            let _ = stream.write_all(&resp);
                        }
                    }
                    "close" => {
                        let resp = bencode_dict(&[
                            ("id", Value::str_val(&id)),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ]);
                        let _ = stream.write_all(&resp);
                        return;
                    }
                    _ => break,
                }
                let _ = stream.flush();
            }
        }
    });
    let eval_out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port.to_string(),
            "--timeout-ms",
            "1200",
            "--code",
            "(+ 1 1)",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(eval_out.status.success());
    let eval_j: serde_json::Value = serde_json::from_slice(&eval_out.stdout).unwrap();
    assert!(
        eval_j["Warnings"]
            .to_string()
            .contains("Background namespace preload still running"),
        "{eval_j}"
    );
    let expr = seen_preload_expr.lock().unwrap().clone();
    assert!(
        expr.contains("(deref @v 700 "),
        "expected wait_ms=700 (< 1200ms timeout), got: {expr}"
    );

    // 6. Non-UTF-8 (Latin-1) `.clj` file must be skipped with a warning rather than failing the scan.
    fs::write(
        root.join("src/demo/latin1.clj"),
        b"(ns demo.latin1)\n;; caf\xe9\n(defn broken [] 1)\n",
    )
    .unwrap();
    let graph =
        cljember::ns_graph::scan_project_graph(root, &cfg.active_paths, &cfg.exclude_test_ns)
            .expect("scan_project_graph must tolerate a non-UTF-8 file with a warning");
    assert!(graph.all_namespaces.contains("demo.ok"));
    assert!(!graph.all_namespaces.contains("demo.latin1"));
    assert!(
        graph.warnings.iter().any(|w| w.contains("latin1.clj")),
        "expected warning for non-UTF-8 source, got: {:?}",
        graph.warnings
    );
}

#[test]
fn stale_protocol_precision_and_diff_defs() {
    use cljember::ns_graph::{diff_defs, parse_clojure_file};
    use cljember::runner::is_stale_protocol_error;
    use std::path::Path;

    for normal_bug in [
        "java.lang.IllegalArgumentException: No implementation of method: :area of protocol: #'demo.p/P found for class: nil",
        "java.lang.IllegalArgumentException: No implementation of method: :area of protocol: #'demo.p/P found for class: java.lang.String",
        "java.lang.IllegalArgumentException: No implementation of method: :area of protocol: #'demo.p/P found for class: clojure.lang.PersistentArrayMap",
        "Execution error (ClassCastException) at demo.core/f (core.clj:3).\nclass demo.a.Foo cannot be cast to class demo.b.Bar (demo.a.Foo and demo.b.Bar are in unnamed module of loader clojure.lang.DynamicClassLoader @1a2b)",
    ] {
        assert!(!is_stale_protocol_error(normal_bug), "{normal_bug}");
    }

    for genuine_stale in [
        "Execution error (ClassCastException) at demo.core/f (core.clj:3).\nclass demo.p.Rec cannot be cast to class demo.p.Proto (demo.p.Rec is in unnamed module of loader clojure.lang.DynamicClassLoader @1a2b3c; demo.p.Proto is in unnamed module of loader clojure.lang.DynamicClassLoader @4d5e6f)",
        "Execution error (AbstractMethodError) at demo.p-test/t (p_test.clj:5).\nReceiver class demo.p.R does not define or inherit an implementation.",
        "java.lang.IncompatibleClassChangeError: Found interface demo.p.P, but class was expected",
    ] {
        assert!(is_stale_protocol_error(genuine_stale), "{genuine_stale}");
    }

    let before = parse_clojure_file(
        Path::new("src/demo/p.clj"),
        "(ns demo.p)\n(defprotocol P \"doc\" (keep-m [x]) (^long old-m [x]))\n",
    )
    .unwrap()
    .unwrap();
    let after_rm = parse_clojure_file(
        Path::new("src/demo/p.clj"),
        "(ns demo.p)\n(defprotocol P \"doc\" (keep-m [x]))\n",
    )
    .unwrap()
    .unwrap();
    let d1 = diff_defs(&before.defs, &after_rm.defs);
    assert!(d1.unmap_syms.contains(&"old-m".to_string()), "{d1:?}");
    assert!(d1.protocol_or_type_changed, "{d1:?}");

    let after_del = parse_clojure_file(
        Path::new("src/demo/p.clj"),
        "(ns demo.p)\n(defn plain [] 1)\n",
    )
    .unwrap()
    .unwrap();
    let d2 = diff_defs(&after_rm.defs, &after_del.defs);
    assert!(d2.protocol_or_type_changed, "{d2:?}");
    assert!(d2.unmap_syms.contains(&"P".to_string()), "{d2:?}");
    assert!(d2.unmap_syms.contains(&"keep-m".to_string()), "{d2:?}");
}

#[test]
fn end_to_end_live_parallel_timeout() {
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
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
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
        "(ns demo.core)\n(defn v [] 42)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/ok_test.clj"),
        "(ns demo.ok-test (:require [clojure.test :refer [deftest is]] [demo.core :as c]))\n(deftest ok-test (is (= 42 (c/v))))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/hang_test.clj"),
        "(ns demo.hang-test (:require [clojure.test :refer [deftest is]]))\n(deftest hang-test (Thread/sleep 8000) (is true))\n",
    )
    .unwrap();
    init_git_repo(root);

    let (code, stdout, stderr) = run(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "demo.ok-test",
        "--timeout-ms",
        "120000",
    ]);
    assert_eq!(code, Some(0), "stdout={stdout}\nstderr={stderr}");

    let t0 = std::time::Instant::now();
    let (code, stdout, stderr) = run(&["test", "run-namespaces", "--all", "--timeout-ms", "1500"]);
    let elapsed = t0.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(6),
        "parallel timeout took too long ({elapsed:?}): stdout={stdout}\nstderr={stderr}"
    );
    assert_eq!(code, Some(254), "stdout={stdout}\nstderr={stderr}");
    let j: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(j["Status"], "TIMEOUT", "{j}");
    let results = j["TestResults"].as_array().unwrap();
    let ok_res = results
        .iter()
        .find(|r| r["Namespace"] == "demo.ok-test")
        .unwrap();
    assert_eq!(ok_res["Status"], "ok", "{j}");
    assert_eq!(ok_res["Pass"], 1, "{j}");
    let hang_res = results
        .iter()
        .find(|r| r["Namespace"] == "demo.hang-test")
        .unwrap();
    assert_eq!(hang_res["Status"], "timeout", "{j}");
    assert!(
        hang_res["Output"]
            .as_str()
            .unwrap_or("")
            .contains("timed out after 1500 ms"),
        "{j}"
    );

    std::thread::sleep(std::time::Duration::from_millis(200));
    let (ecode, estdout, esterr) = run(&[
        "repl",
        "eval-code",
        "--code",
        "(vec (filter #(re-find #\"^pool-\\d+-thread-\" %) (map #(.getName ^Thread %) (keys (Thread/getAllStackTraces)))))",
    ]);
    assert_eq!(ecode, Some(0), "stdout={estdout}\nstderr={esterr}");
    let ej: serde_json::Value = serde_json::from_str(&estdout).unwrap();
    assert_eq!(ej["Values"][0], "[]", "{ej}");
}

#[test]
fn end_to_end_live_stale_protocol_edge_cases() {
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
    fs::write(
        root.join("src/demo/p.clj"),
        "(ns demo.p)\n(defprotocol P (area [x]) (old-method [x]))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/p_test.clj"),
        "(ns demo.p-test (:require [clojure.test :refer [deftest is]] [demo.p :as p]))\n(deftest nil-call-test (is (= 0 (p/area nil))))\n",
    )
    .unwrap();
    init_git_repo(root);

    let (code1, j1) = run(&[
        "test",
        "run-namespaces",
        "--namespaces",
        "demo.p-test",
        "--timeout-ms",
        "120000",
    ]);
    assert_eq!(code1, Some(254), "{j1}");
    let pid1 = j1["Session"]["Pid"].as_u64().unwrap();

    let (code2, j2) = run(&["test", "run-namespaces", "--namespaces", "demo.p-test"]);
    assert_eq!(code2, Some(254), "{j2}");
    assert_eq!(j2["Session"]["ColdStarted"], false, "{j2}");
    assert_eq!(j2["Session"]["Pid"].as_u64().unwrap(), pid1, "{j2}");
    assert!(
        !j2["Warnings"].to_string().contains("Auto-recycled"),
        "{j2}"
    );

    fs::write(
        root.join("src/demo/p.clj"),
        "(ns demo.p)\n(defprotocol P (area [x]))\n(extend-protocol P nil (area [_] 0))\n",
    )
    .unwrap();
    let (code3, j3) = run(&["test", "run-changed", "--no-lint"]);
    assert_eq!(code3, Some(0), "{j3}");
    let (ecode, ej) = run(&[
        "repl",
        "eval-code",
        "--code",
        "(some? (resolve 'demo.p/old-method))",
    ]);
    assert_eq!(ecode, Some(0), "{ej}");
    assert_eq!(ej["Values"][0], "false", "{ej}");

    git(root, &["add", "-A"]);
    git(
        root,
        &["commit", "-q", "--no-verify", "-m", "with protocol"],
    );
    let (code4, j4) = run(&["test", "run-namespaces", "--namespaces", "demo.p-test"]);
    assert_eq!(code4, Some(0), "{j4}");
    let pid_before_del = j4["Session"]["Pid"].as_u64().unwrap();

    fs::write(
        root.join("src/demo/p.clj"),
        "(ns demo.p)\n(defn area [_] 0)\n",
    )
    .unwrap();
    git(root, &["add", "-A"]);
    git(
        root,
        &["commit", "-q", "--no-verify", "-m", "delete protocol"],
    );
    let (code5, j5) = run(&["test", "run-namespaces", "--namespaces", "demo.p-test"]);
    assert_eq!(code5, Some(0), "{j5}");
    assert_ne!(
        j5["Session"]["Pid"].as_u64().unwrap(),
        pid_before_del,
        "{j5}"
    );
    assert!(j5["Warnings"].to_string().contains("Auto-recycled"), "{j5}");
}

#[test]
fn reader_cond_meta_and_parser_niceties() {
    use cljember::bencode::{Value, decode_from_reader};
    use cljember::code_intel::analyze_source;
    use cljember::deps_edn::parse_edn;
    use cljember::ns_graph::parse_clojure_file;
    use std::io::{BufReader, Read};
    use std::path::Path;

    // 1. P-06(1): reader conditionals with metadata-annotated branch values and splicing requires.
    let src = r#"(ns demo.rc
  (:require #?@(:cljs [^:const [cljs.only :as co]]
                :clj  [[demo.dep :as d]])))

#?(:clj ^:private (defn hidden-fn [x] (d/run x)))
#?(:cljs ^:export (defn cljs-only [] :cljs)
   :clj  (defn jvm-fn [] (hidden-fn 1)))
"#;
    let info = parse_clojure_file(Path::new("src/demo/rc.cljc"), src)
        .unwrap()
        .expect("ns info extracted");
    assert_eq!(info.ns_name, "demo.rc");
    assert!(info.requires.contains("demo.dep"), "{:?}", info.requires);
    assert!(!info.requires.contains("cljs.only"), "{:?}", info.requires);
    assert!(info.defs.contains_key("hidden-fn"), "{:?}", info.defs);
    assert!(info.defs.contains_key("jvm-fn"), "{:?}", info.defs);
    assert!(!info.defs.contains_key("cljs-only"), "{:?}", info.defs);

    let intel = analyze_source("src/demo/rc.cljc", src)
        .unwrap()
        .expect("code_intel file extracted");
    let intel_def_names: Vec<&str> = intel.defs.iter().map(|d| d.name.as_str()).collect();
    assert!(
        intel_def_names.contains(&"hidden-fn"),
        "{intel_def_names:?}"
    );
    assert!(intel_def_names.contains(&"jvm-fn"), "{intel_def_names:?}");
    assert!(
        !intel_def_names.contains(&"cljs-only"),
        "{intel_def_names:?}"
    );

    // 2. Step 4 R1 nice-to-have: trailing unmatched reader conditionals and `#_` inside collections.
    let edn = parse_edn(
        r#"{:paths ["src" #?(:cljs "cljs-src") #_"discarded"] :extra {#?@(:cljs [:a 1])}}"#,
    )
    .expect("trailing unmatched reader conditional in collection must parse");
    assert!(edn.map_get("paths").is_some(), "{edn:?}");

    // 3. Step 4 R1 nice-to-have: control/non-ASCII unknown escape in EDN string reports hex byte.
    let err_ctrl = parse_edn("\"\\\u{0001}\"").unwrap_err();
    assert!(
        err_ctrl.contains("0x01"),
        "expected hex byte in control escape error, got: {err_ctrl}"
    );
    let err_non_ascii = parse_edn("\"\\\u{00e9}\"").unwrap_err();
    assert!(
        err_non_ascii.contains("0xc3"),
        "expected leading UTF-8 hex byte in non-ASCII escape error, got: {err_non_ascii}"
    );

    // 4. Step 4 R1 nice-to-have: Bencode chunked byte-string read retries on EINTR.
    struct EintrReader {
        data: Vec<u8>,
        pos: usize,
        interrupt_next: bool,
    }
    impl Read for EintrReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            if self.interrupt_next {
                self.interrupt_next = false;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "simulated EINTR",
                ));
            }
            self.interrupt_next = true;
            let n = buf.len().min(3).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }
    let payload = b"11:hello world".to_vec();
    let mut br = BufReader::with_capacity(
        2,
        EintrReader {
            data: payload,
            pos: 0,
            interrupt_next: true,
        },
    );
    let decoded = decode_from_reader(&mut br).expect("EINTR during byte-string must be retried");
    assert_eq!(decoded, Value::str_val("hello world"));
}

#[test]
fn end_to_end_live_partial_sync_snapshots() {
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
    let read_state = || -> serde_json::Value {
        let dir = runtime.path().join("cljember");
        let state = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
            .expect("managed session state");
        serde_json::from_slice(&fs::read(state).unwrap()).unwrap()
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
        root.join("src/demo/a.clj"),
        "(ns demo.a)\n(defn keep-a [] 1)\n(defn gone-a [] 10)\n",
    )
    .unwrap();
    fs::write(
        root.join("src/demo/b.clj"),
        "(ns demo.b)\n(defn keep-b [] 2)\n(defn gone-b [] 20)\n",
    )
    .unwrap();
    let valid_b_test = "(ns demo.b-test (:require [clojure.test :refer [deftest is]] [demo.b :as b]))\n(deftest b-test (is (= 2 (b/keep-b))))\n";
    fs::write(
        root.join("test/demo/a_test.clj"),
        "(ns demo.a-test (:require [clojure.test :refer [deftest is]] [demo.a :as a]))\n(deftest a-test (is (= 1 (a/keep-a))))\n",
    )
    .unwrap();
    fs::write(root.join("test/demo/b_test.clj"), valid_b_test).unwrap();
    init_git_repo(root);

    // Baseline sync: load both test namespaces and both source namespaces into the warm JVM.
    let (code0, j0) = run(&["test", "run-namespaces", "--all", "--timeout-ms", "120000"]);
    assert_eq!(code0, Some(0), "{j0}");
    let baseline_state = read_state();
    let baseline_b_test_hash = baseline_state["file_hashes"]["test/demo/b_test.clj"]
        .as_str()
        .unwrap()
        .to_string();

    // Part A (P-06(2)): Break `(ns ...` closing paren in `test/demo/b_test.clj`.
    // Must fail with COMPILE_ERROR (254) rather than treating `b_test.clj` as deleted / OK,
    // and must NOT advance or erase `file_hashes["test/demo/b_test.clj"]`.
    fs::write(
        root.join("test/demo/b_test.clj"),
        "(ns demo.b-test (:require [clojure.test :refer [deftest is]] [demo.b :as b])\n(deftest b-test (is (= 2 (b/keep-b))))\n",
    )
    .unwrap();
    let (code_broken, j_broken) = run(&["test", "run-changed", "--no-lint"]);
    assert_eq!(code_broken, Some(254), "{j_broken}");
    assert_eq!(j_broken["Status"], "COMPILE_ERROR", "{j_broken}");
    let broken_state = read_state();
    assert_eq!(
        broken_state["file_hashes"]["test/demo/b_test.clj"].as_str(),
        Some(baseline_b_test_hash.as_str()),
        "broken ns file hash must remain at baseline: {broken_state}"
    );

    // Restore `test/demo/b_test.clj` and confirm clean recovery.
    fs::write(root.join("test/demo/b_test.clj"), valid_b_test).unwrap();
    let (code_rec, j_rec) = run(&["test", "run-changed", "--no-lint"]);
    assert_eq!(code_rec, Some(0), "{j_rec}");
    assert_eq!(j_rec["Status"], "OK", "{j_rec}");

    // Part B (P-06(3)): Delete `gone-a` in `a.clj` AND `gone-b` in `b.clj`, plus advance git HEAD,
    // then sync ONLY `src/demo/a.clj` via `--paths`.
    // Confirm both vars are currently interned in the warm JVM before deletion.
    let (ec0, ej0) = run(&[
        "repl",
        "eval-code",
        "--code",
        "[(some? (resolve 'demo.a/gone-a)) (some? (resolve 'demo.b/gone-b))]",
    ]);
    assert_eq!(ec0, Some(0), "{ej0}");
    assert_eq!(ej0["Values"][0], "[true true]", "{ej0}");

    let head_before = read_state()["git_head"].as_str().unwrap().to_string();
    fs::write(root.join("README.txt"), "note\n").unwrap();
    git(root, &["add", "README.txt"]);
    git(root, &["commit", "-q", "--no-verify", "-m", "advance head"]);

    fs::write(
        root.join("src/demo/a.clj"),
        "(ns demo.a)\n(defn keep-a [] 1)\n",
    )
    .unwrap();
    fs::write(
        root.join("src/demo/b.clj"),
        "(ns demo.b)\n(defn keep-b [] 2)\n",
    )
    .unwrap();

    let (code_p1, j_p1) = run(&[
        "test",
        "run-changed",
        "--no-lint",
        "--paths",
        "src/demo/a.clj",
    ]);
    assert_eq!(code_p1, Some(0), "{j_p1}");
    assert!(
        j_p1["UnmappedSymbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "demo.a/gone-a"),
        "{j_p1}"
    );
    // `git_head` must stay at `head_before` while `src/demo/b.clj` remains unsynced.
    assert_eq!(
        read_state()["git_head"].as_str(),
        Some(head_before.as_str()),
        "git_head must not advance during partial --paths sync when unsynced edits remain"
    );

    // Subsequent full `run-changed` must still detect and `ns-unmap` `demo.b/gone-b`!
    let (code_p2, j_p2) = run(&["test", "run-changed", "--no-lint"]);
    assert_eq!(code_p2, Some(0), "{j_p2}");
    assert!(
        j_p2["UnmappedSymbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "demo.b/gone-b"),
        "expected demo.b/gone-b to be unmapped after partial sync: {j_p2}"
    );
    let (ec1, ej1) = run(&[
        "repl",
        "eval-code",
        "--code",
        "[(resolve 'demo.a/gone-a) (resolve 'demo.b/gone-b)]",
    ]);
    assert_eq!(ec1, Some(0), "{ej1}");
    assert_eq!(ej1["Values"][0], "[nil nil]", "{ej1}");

    // Part C (P-15(6)): Add a Latin-1 `.clj` file and ensure `run-changed` succeeds with a warning.
    fs::write(
        root.join("src/demo/latin1.clj"),
        b"(ns demo.latin1)\n;; caf\xe9\n",
    )
    .unwrap();
    let (code_lat, j_lat) = run(&["test", "run-changed", "--no-lint"]);
    assert_eq!(code_lat, Some(0), "{j_lat}");
    assert!(
        j_lat["Warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("latin1.clj")),
        "expected warning for non-UTF-8 file: {j_lat}"
    );
}

#[test]
fn ns_graph_priority_and_requires() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src-z/demo")).unwrap();
    fs::create_dir_all(root.join("src-a/demo")).unwrap();
    fs::write(root.join("deps.edn"), r#"{:paths ["src-z" "src-a"]}"#).unwrap();
    fs::write(
        root.join("src-z/demo/core.clj"),
        "(ns demo.core)\n(defn from-clj [] :clj)\n",
    )
    .unwrap();
    fs::write(
        root.join("src-z/demo/core.cljc"),
        "(ns demo.core)\n(defn from-cljc [] :cljc)\n",
    )
    .unwrap();
    fs::write(
        root.join("src-z/demo/shadowed.clj"),
        "(ns demo.shadowed)\n(defn primary-fn [] 1)\n",
    )
    .unwrap();
    fs::write(
        root.join("src-a/demo/shadowed.clj"),
        "(ns demo.shadowed)\n(defn secondary-fn [] 2)\n",
    )
    .unwrap();
    fs::write(
        root.join("src-z/demo/my_types.clj"),
        "(ns demo.my-types)\n(defrecord Widget [id])\n",
    )
    .unwrap();
    fs::write(
        root.join("src-z/demo/plugin.clj"),
        "(ns demo.plugin)\n(defn run [x] x)\n",
    )
    .unwrap();
    fs::write(
        root.join("src-z/demo/top_dep.clj"),
        "(ns demo.top-dep)\n(defn helper [] :ok)\n",
    )
    .unwrap();
    fs::write(
        root.join("src-z/demo/use_dep.clj"),
        "(ns demo.use-dep)\n(defn used [] :ok)\n",
    )
    .unwrap();
    fs::write(
        root.join("src-z/demo/app.clj"),
        r#"(ns demo.app
  (:require [demo.core :verbose :as-alias c-alias])
  (:import [demo.my_types Widget]))
(require '[demo.top-dep :as td] :reload)
(use '[demo.use-dep :only [used]])
(defn invoke [x]
  ((requiring-resolve 'demo.plugin/run) (->Widget x)))
"#,
    )
    .unwrap();

    let cfg = resolve_project_config(root, &[], &[]).unwrap();
    assert_eq!(cfg.active_paths, vec!["src-z", "src-a"]);

    let graph =
        cljember::ns_graph::scan_project_graph(root, &cfg.active_paths, &cfg.exclude_test_ns)
            .unwrap();
    assert_eq!(
        graph.files_by_ns["demo.core"].path,
        root.join("src-z/demo/core.clj")
    );
    assert_eq!(
        graph.ns_by_rel_path.get("src-z/demo/core.clj"),
        Some(&"demo.core".to_string())
    );
    assert!(
        !graph.ns_by_rel_path.contains_key("src-z/demo/core.cljc"),
        "losing .cljc duplicate must not remain in ns_by_rel_path: {:?}",
        graph.ns_by_rel_path
    );
    assert!(
        graph
            .warnings
            .iter()
            .any(|w| w.contains("src-z/demo/core.cljc")),
        "expected duplicate-ns warning for core.cljc: {:?}",
        graph.warnings
    );

    assert_eq!(
        graph.files_by_ns["demo.shadowed"].path,
        root.join("src-z/demo/shadowed.clj")
    );
    assert!(
        !graph.ns_by_rel_path.contains_key("src-a/demo/shadowed.clj"),
        "shadowed secondary classpath file must not remain in ns_by_rel_path"
    );
    assert!(
        graph
            .warnings
            .iter()
            .any(|w| w.contains("src-a/demo/shadowed.clj")),
        "expected duplicate-ns warning for secondary shadowed.clj: {:?}",
        graph.warnings
    );

    let app_deps = &graph.deps["demo.app"];
    assert!(
        !app_deps.contains("demo.core"),
        ":verbose :as-alias must not create a runtime dependency edge: {app_deps:?}"
    );
    for expected in [
        "demo.top-dep",
        "demo.use-dep",
        "demo.plugin",
        "demo.my-types",
    ] {
        assert!(
            app_deps.contains(expected),
            "expected `{expected}` in demo.app deps, got: {app_deps:?}"
        );
    }

    let intel = scan_project(root, &cfg).unwrap();
    assert_eq!(
        intel.file_for_ns("demo.core").unwrap().rel_path,
        "src-z/demo/core.clj"
    );
    assert_eq!(
        intel.file_for_ns("demo.shadowed").unwrap().rel_path,
        "src-z/demo/shadowed.clj"
    );
    assert_eq!(
        intel
            .files
            .iter()
            .filter(|f| f.ns_name == "demo.core")
            .count(),
        1,
        "scan_project must deduplicate shadowed namespace files"
    );
}

#[test]
fn code_slice_bindings_and_libspec() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"] :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/demo/hub.clj"),
        r#";; (ns demo.fake-comment)
(def banner "example:\n(ns demo.fake-string)")
#_(ns demo.discarded-ns)
(ns demo.hub)
(defn helper [x] (inc x))
(defn transform [x] (* x 2))
(defn target-fn [x] (+ x 10))
(defn ignored [x] x)
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/demo/caller.clj"),
        r#"(ns demo.caller
  (:require [demo.hub :verbose :as h :refer [helper] :exclude [ignored]]
            [demo.hub :refer :all :exclude [ignored]]))
(defn compute [{:keys [x] :or {x (helper 0)}} xs]
  (for [item xs
        :let [transform (fn [v] v)
              y (transform item)]]
    [(h/target-fn (+ x y)) (ignored y)]))
"#,
    )
    .unwrap();
    fs::write(
        root.join("test/demo/caller_test.clj"),
        r#"(ns demo.caller-test
  (:require [clojure.test :refer [deftest is]]
            [demo.hub :refer [target-fn]]
            [demo.caller :as caller]))
(deftest redefs-target-test
  (with-redefs [target-fn (fn [_] 99)]
    (is (= [[99 1]] (caller/compute {} [1])))))
"#,
    )
    .unwrap();

    let cfg = resolve_project_config(root, &[], &[]).unwrap();
    let hubs = cljember::code_intel::hub_namespaces(root, &cfg, 5);
    assert!(
        hubs.contains(&"demo.hub".to_string()),
        "ns_form_slice must skip string literals and #_ discards before (ns ...): {hubs:?}"
    );

    let intel = scan_project(root, &cfg).unwrap();
    let slice_compute = slice_in(
        &intel,
        &SliceOptions {
            symbols: vec!["demo.caller/compute".to_string()],
            depth: 1,
            max_defs: 10,
            max_bytes: 16384,
            with_tests: true,
            ..Default::default()
        },
    )
    .unwrap();
    let compute_node = slice_compute
        .graph
        .iter()
        .find(|n| n.name == "compute")
        .expect("compute node");
    assert!(
        compute_node
            .callees
            .contains(&"demo.hub/helper".to_string()),
        ":or default expression must not be shadowed as a bound local: {:?}",
        compute_node.callees
    );
    assert!(
        compute_node
            .callees
            .contains(&"demo.hub/target-fn".to_string()),
        ":verbose :as h must resolve alias h -> demo.hub: {:?}",
        compute_node.callees
    );
    assert!(
        !compute_node
            .callees
            .contains(&"demo.hub/transform".to_string()),
        "for :let binding `transform` must shadow unqualified transform: {:?}",
        compute_node.callees
    );
    assert!(
        !compute_node
            .callees
            .contains(&"demo.hub/ignored".to_string()),
        ":exclude [ignored] must prevent resolving `ignored` to demo.hub/ignored: {:?}",
        compute_node.callees
    );

    let slice_target = slice_in(
        &intel,
        &SliceOptions {
            symbols: vec!["demo.hub/target-fn".to_string()],
            depth: 1,
            max_defs: 10,
            max_bytes: 16384,
            with_tests: true,
            ..Default::default()
        },
    )
    .unwrap();
    let target_node = slice_target
        .graph
        .iter()
        .find(|n| n.name == "target-fn")
        .expect("target-fn node");
    assert!(
        target_node
            .callers
            .contains(&"demo.caller/compute".to_string()),
        "expected demo.caller/compute in callers: {:?}",
        target_node.callers
    );
    assert!(
        slice_target
            .tests
            .iter()
            .any(|t| t.name == "redefs-target-test"),
        "with-redefs target var must remain linked to related deftests: {:?}",
        slice_target.tests
    );
}

#[test]
fn cli_aliases_parsing() {
    use clap::Parser;
    use cljember::cli::Cli;
    use std::io::{BufReader, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    // 1. All 5 subcommands accept both `--aliases test,dev` and `--aliases test dev`.
    let cases: &[(&[&str], &[&str])] = &[
        (&["cljember", "code", "slice", "--ns", "demo"], &[]),
        (&["cljember", "test", "run-changed"], &[]),
        (
            &[
                "cljember",
                "test",
                "run-namespaces",
                "--namespaces",
                "demo.a-test",
            ],
            &[],
        ),
        (&["cljember", "repl", "warm-up"], &[]),
        (&["cljember", "repl", "eval-code"], &["--code", "(+ 1 2)"]),
    ];
    for (prefix, suffix) in cases {
        for alias_args in [
            vec!["--aliases", "test,dev"],
            vec!["--aliases", "test", "dev"],
        ] {
            let mut argv: Vec<&str> = prefix.to_vec();
            argv.extend_from_slice(&alias_args);
            argv.extend_from_slice(suffix);
            let parsed = Cli::try_parse_from(&argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            let dbg = format!("{parsed:?}");
            assert!(
                dbg.contains("aliases: [\"test\", \"dev\"]"),
                "expected [\"test\", \"dev\"] for {argv:?}, got: {dbg}"
            );
        }
    }

    // 2. Switching `--aliases` on a live managed session emits an alias-mismatch restart warning.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            while let Ok(req) = decode_from_reader(&mut reader) {
                let op = req.get_str("op").unwrap_or("");
                let id = req.get_str("id").unwrap_or("").to_string();
                let resp = match op {
                    "describe" => bencode_dict(&[
                        ("id", Value::str_val(&id)),
                        ("ops", Value::Dict(BTreeMap::new())),
                        ("status", Value::List(vec![Value::str_val("done")])),
                    ]),
                    "clone" => bencode_dict(&[
                        ("id", Value::str_val(&id)),
                        ("new-session", Value::str_val("s1")),
                        ("status", Value::List(vec![Value::str_val("done")])),
                    ]),
                    "close" => {
                        let r = bencode_dict(&[
                            ("id", Value::str_val(&id)),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ]);
                        let _ = stream.write_all(&r);
                        break;
                    }
                    "eval" => {
                        let code = req.get_str("code").unwrap_or("");
                        if code == "SHUTDOWN_MOCK" {
                            let r = bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ]);
                            let _ = stream.write_all(&r);
                            return;
                        }
                        let val = if code.contains("__cljember-preload") {
                            "\"none\""
                        } else {
                            "\"3\""
                        };
                        bencode_dict(&[
                            ("id", Value::str_val(&id)),
                            ("value", Value::str_val(val)),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ])
                    }
                    _ => break,
                };
                if stream.write_all(&resp).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        }
    });

    let td = TempDir::new().unwrap();
    let root = td.path();
    let runtime = TempDir::new().unwrap();
    let fake_bin = TempDir::new().unwrap();
    let clj_stub = fake_bin.path().join("clojure");
    fs::write(
        &clj_stub,
        format!("#!/bin/sh\necho \"nREPL server started on port {mock_port}\"\nexec sleep 30\n"),
    )
    .unwrap();
    fs::set_permissions(&clj_stub, fs::Permissions::from_mode(0o755)).unwrap();

    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"] :aliases {:test {} :dev {}}}"#,
    )
    .unwrap();
    fs::write(root.join("src/demo/a.clj"), "(ns demo.a)\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_cljember");
    // Trailing commas, `:alias` prefixes, and duplicate entries normalize cleanly without `::`.
    let norm_cfg = resolve_project_config(
        root,
        &[":test".into(), "dev".into(), "".into(), "test".into()],
        &[],
    )
    .unwrap();
    assert_eq!(norm_cfg.aliases, vec!["test", "dev"]);

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{orig_path}", fake_bin.path().display());

    let out1 = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", &path_env)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--aliases",
            "test",
            "--code",
            "(+ 1 2)",
        ])
        .output()
        .unwrap();
    assert_eq!(out1.status.code(), Some(0));

    let out2 = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", &path_env)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--aliases",
            "test,dev",
            "--code",
            "(+ 1 2)",
        ])
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(0));
    let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert!(
        j2["Warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("aliases")),
        "expected alias-mismatch restart warning: {j2}"
    );

    let _ = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "stop-session",
            "--project-dir",
            root.to_str().unwrap(),
        ])
        .output();
    if let Ok(mut c) = cljember::bencode::NreplClient::connect(mock_port, Duration::from_secs(1)) {
        let _ = c.eval("SHUTDOWN_MOCK", None, 64);
    }
    let _ = server.join();
}

#[test]
fn runner_input_guards() {
    use std::io::{BufReader, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let bin = env!("CARGO_BIN_EXE_cljember");
    let td = TempDir::new().unwrap();
    let root = td.path();
    let runtime = TempDir::new().unwrap();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"] :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/demo/a.clj"),
        "(ns demo.a)\n(defmulti m identity)\n(defmethod m #?(:clj :k :cljs :js) [x] x)\n(defmethod ext/m :q [x] x)\n(defn boom [] (throw (ex-info \"boom\" {})))\n",
    )
    .unwrap();
    fs::write(
        root.join("src/demo/del.clj"),
        "(ns demo.del)\n(defn d [] 1)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/a_test.clj"),
        "(ns demo.a-test (:require [clojure.test :refer [deftest is]] [demo.a :as a]))\n(deftest a-test (is (= 1 1)))\n",
    )
    .unwrap();

    // 1. Invalid `--namespaces` with Clojure injection characters must be rejected with exit 252.
    let bad_ns = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "test",
            "run-namespaces",
            "--project-dir",
            root.to_str().unwrap(),
            "--namespaces",
            "a) (println :x",
        ])
        .output()
        .unwrap();
    assert_eq!(
        bad_ns.status.code(),
        Some(252),
        "expected exit 252 for invalid --namespaces, got {:?}: stderr={}",
        bad_ns.status.code(),
        String::from_utf8_lossy(&bad_ns.stderr)
    );

    // Set up mock nREPL + fake clojure daemon stub for deterministic reload/eval/test verification.
    let seen_reload_exprs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_reload_clone = Arc::clone(&seen_reload_exprs);
    let test_mode: Arc<Mutex<String>> = Arc::new(Mutex::new("ok".to_string()));
    let test_mode_clone = Arc::clone(&test_mode);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            while let Ok(req) = decode_from_reader(&mut reader) {
                let op = req.get_str("op").unwrap_or("");
                let id = req.get_str("id").unwrap_or("").to_string();
                let resp = match op {
                    "describe" => bencode_dict(&[
                        ("id", Value::str_val(&id)),
                        ("ops", Value::Dict(BTreeMap::new())),
                        ("status", Value::List(vec![Value::str_val("done")])),
                    ]),
                    "clone" => bencode_dict(&[
                        ("id", Value::str_val(&id)),
                        ("new-session", Value::str_val("s1")),
                        ("status", Value::List(vec![Value::str_val("done")])),
                    ]),
                    "close" => {
                        let r = bencode_dict(&[
                            ("id", Value::str_val(&id)),
                            ("status", Value::List(vec![Value::str_val("done")])),
                        ]);
                        let _ = stream.write_all(&r);
                        break;
                    }
                    "eval" => {
                        let code = req.get_str("code").unwrap_or("");
                        if code == "SHUTDOWN_MOCK" {
                            let r = bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ]);
                            let _ = stream.write_all(&r);
                            return;
                        }
                        if code.contains("__cljember-preload") {
                            bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("value", Value::str_val("\"none\"")),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ])
                        } else if code.contains("cljember.agent/reload-json") {
                            seen_reload_clone.lock().unwrap().push(code.to_string());
                            bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("value", Value::str_val(agent_reload_ok())),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ])
                        } else if code.contains("cljember.agent/run-test-ns-json") {
                            let mode = test_mode_clone.lock().unwrap().clone();
                            let val = if mode == "assertion_syntax_text" {
                                agent_test_json(
                                    "failed",
                                    [1, 0, 1, 0],
                                    "FAIL in (a-test)\nexpected: (= \"ok\" \"Syntax error: bad input\")",
                                )
                            } else {
                                agent_test_json("ok", [1, 1, 0, 0], "")
                            };
                            bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("value", Value::str_val(val)),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ])
                        } else if code.contains("THROW_TRACE") {
                            let trace = "java.lang.RuntimeException: boom\n\tat demo.a$boom.invokeStatic(a.clj:4)\n\tat clojure.lang.AFn.applyToHelper(AFn.java:152)\n\tat nrepl.middleware.interruptible_eval$evaluate.invokeStatic(interruptible_eval.clj:87)";
                            bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("ex", Value::str_val(trace)),
                                (
                                    "status",
                                    Value::List(vec![
                                        Value::str_val("eval-error"),
                                        Value::str_val("done"),
                                    ]),
                                ),
                            ])
                        } else {
                            bencode_dict(&[
                                ("id", Value::str_val(&id)),
                                ("value", Value::str_val("\"ok\"")),
                                ("status", Value::List(vec![Value::str_val("done")])),
                            ])
                        }
                    }
                    _ => break,
                };
                if stream.write_all(&resp).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        }
    });

    let fake_bin = TempDir::new().unwrap();
    let clj_stub = fake_bin.path().join("clojure");
    fs::write(
        &clj_stub,
        format!("#!/bin/sh\necho \"nREPL server started on port {mock_port}\"\nexec sleep 30\n"),
    )
    .unwrap();
    fs::set_permissions(&clj_stub, fs::Permissions::from_mode(0o755)).unwrap();

    let kondo_args_log = fake_bin.path().join("kondo_args.txt");
    let kondo_stub = fake_bin.path().join("clj-kondo");
    fs::write(
        &kondo_stub,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nif [ \"$CLJEMBER_TEST_KONDO_HANG\" = \"1\" ]; then\n  sleep 30\nfi\necho '{{\"findings\":[]}}'\n",
            kondo_args_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&kondo_stub, fs::Permissions::from_mode(0o755)).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{orig_path}", fake_bin.path().display());

    // 2. `eval-code` trims non-project stack frames by default and preserves them with `--full-trace`.
    let eval_trim = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", &path_env)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--code",
            "(THROW_TRACE)",
        ])
        .output()
        .unwrap();
    assert_eq!(eval_trim.status.code(), Some(254));
    let j_trim: serde_json::Value = serde_json::from_slice(&eval_trim.stdout).unwrap();
    let ex_trim = j_trim["Exception"].as_str().unwrap_or("");
    assert!(ex_trim.contains("demo.a$boom"), "{ex_trim}");
    assert!(
        !ex_trim.contains("AFn.applyToHelper"),
        "default eval-code must trim non-project frames: {ex_trim}"
    );

    let eval_full = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", &path_env)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--full-trace",
            "--code",
            "(THROW_TRACE)",
        ])
        .output()
        .unwrap();
    assert_eq!(eval_full.status.code(), Some(254));
    let j_full: serde_json::Value = serde_json::from_slice(&eval_full.stdout).unwrap();
    let ex_full = j_full["Exception"].as_str().unwrap_or("");
    assert!(
        ex_full.contains("AFn.applyToHelper"),
        "eval-code --full-trace must keep full frames: {ex_full}"
    );

    // Baseline sync via `--paths src/` (directory expansion!).
    let dir_sync = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", &path_env)
        .args([
            "test",
            "run-changed",
            "--no-lint",
            "--project-dir",
            root.to_str().unwrap(),
            "--paths",
            "src/",
        ])
        .output()
        .unwrap();
    assert_eq!(dir_sync.status.code(), Some(0));
    let j_dir: serde_json::Value = serde_json::from_slice(&dir_sync.stdout).unwrap();
    let changed = j_dir["ChangedFiles"].as_array().unwrap();
    assert!(
        changed.iter().any(|v| v == "src/demo/a.clj")
            && changed.iter().any(|v| v == "src/demo/del.clj"),
        "--paths src/ must expand .clj/.cljc files under src/: {j_dir}"
    );

    // 3. Remove `defmethod` with reader-conditional dispatch + delete `src/demo/del.clj` + delete
    //    an unsafe-named file, and run with `--paths src/demo/a.clj,src/demo/del.clj,src/missing.clj`.
    fs::write(
        root.join("src/demo/a.clj"),
        "(ns demo.a)\n(defmulti m identity)\n(defn boom [] 1)\n",
    )
    .unwrap();
    fs::remove_file(root.join("src/demo/del.clj")).unwrap();
    seen_reload_exprs.lock().unwrap().clear();

    let rm_out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", &path_env)
        .args([
            "test",
            "run-changed",
            "--no-lint",
            "--project-dir",
            root.to_str().unwrap(),
            "--paths",
            "src/demo/a.clj,src/demo/del.clj,src/missing.clj,src/bad) (println 1.clj",
        ])
        .output()
        .unwrap();
    assert_eq!(rm_out.status.code(), Some(0));
    let j_rm: serde_json::Value = serde_json::from_slice(&rm_out.stdout).unwrap();
    assert!(
        j_rm["Warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("src/missing.clj")),
        "expected warning for non-existent --paths entry absent from snapshot: {j_rm}"
    );
    let exprs = seen_reload_exprs.lock().unwrap().join("\n");
    assert!(
        exprs.contains(":removed [demo.del]"),
        "non-existent --paths entry present in prior snapshot must be treated as deleted: {exprs}"
    );
    assert!(
        !exprs.contains("println 1"),
        "unsafe filename stem must never be interpolated into Clojure code: {exprs}"
    );
    assert!(
        exprs.contains(":remove-methods [[ext/m \":q\"] [m \":k\"]]"),
        "removed defmethods must reach the reload plan with qualified multimethod symbols and dispatch source text: {exprs}"
    );

    // 4. Ordinary assertion failure whose message mentions `"Syntax error"` (`status == "failed"`)
    //    must STILL advance `file_hashes`.
    let read_a_hash = || -> String {
        let dir = runtime.path().join("cljember");
        let state = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
        v["file_hashes"]["src/demo/a.clj"]
            .as_str()
            .unwrap_or("")
            .to_string()
    };
    let hash_before = read_a_hash();
    fs::write(
        root.join("src/demo/a.clj"),
        "(ns demo.a)\n(defmulti m identity)\n(defn boom [] 2)\n",
    )
    .unwrap();
    *test_mode.lock().unwrap() = "assertion_syntax_text".to_string();
    let fail_out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", &path_env)
        .args([
            "test",
            "run-changed",
            "--no-lint",
            "--project-dir",
            root.to_str().unwrap(),
            "--paths",
            "src/demo/a.clj",
        ])
        .output()
        .unwrap();
    assert_eq!(fail_out.status.code(), Some(254));
    let hash_after = read_a_hash();
    assert_ne!(
        hash_after, hash_before,
        "assertion failure containing 'Syntax error' text must still advance file_hashes"
    );

    // 5. `run_clj_kondo` prefixes `-`-leading paths with `./` and enforces timeout.
    fs::write(root.join("-dash.clj"), "(ns dash)\n").unwrap();
    *test_mode.lock().unwrap() = "ok".to_string();
    let lint_out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", &path_env)
        .args([
            "test",
            "run-changed",
            "--project-dir",
            root.to_str().unwrap(),
            "--paths",
            "./-dash.clj",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(lint_out.status.code(), Some(0));
    let logged_args = fs::read_to_string(&kondo_args_log).unwrap_or_default();
    assert!(
        logged_args.lines().any(|l| l == "./-dash.clj"),
        "expected ./-dash.clj passed to clj-kondo, got: {logged_args}"
    );

    let t0 = Instant::now();
    let hang_out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PATH", &path_env)
        .env("CLJEMBER_TEST_KONDO_HANG", "1")
        .args([
            "test",
            "run-changed",
            "--project-dir",
            root.to_str().unwrap(),
            "--paths",
            "./-dash.clj",
            "--timeout-ms",
            "600",
        ])
        .output()
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "hanging clj-kondo was not killed promptly: {:?}",
        t0.elapsed()
    );
    let j_hang: serde_json::Value = serde_json::from_slice(&hang_out.stdout).unwrap();
    assert_eq!(j_hang["Status"], "LINT_FAILED", "{j_hang}");
    assert!(
        j_hang["Lint"]["Findings"][0]["Message"]
            .as_str()
            .unwrap_or("")
            .contains("timed out"),
        "{j_hang}"
    );

    let _ = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "stop-session",
            "--project-dir",
            root.to_str().unwrap(),
        ])
        .output();
    if let Ok(mut c) = cljember::bencode::NreplClient::connect(mock_port, Duration::from_secs(1)) {
        let _ = c.eval("SHUTDOWN_MOCK", None, 64);
    }
    let _ = server.join();
}

#[test]
fn cli_help_and_exit_codes() {
    use clap::CommandFactory;
    use cljember::cli::Cli;
    let evaluate_pre_bash_hook = pre_bash_in_project;

    let bin = env!("CARGO_BIN_EXE_cljember");
    let td = TempDir::new().unwrap();
    let root = td.path();

    // 1. Invalid `--vars` returns EXIT_SYNTAX (252), even when deps.edn exists.
    fs::write(root.join("deps.edn"), "{:paths [\"src\"]}\n").unwrap();
    for bad_var in ["unqualified-test", "demo.a-test/t) (println 1", "/t", "a/"] {
        let out = Command::new(bin)
            .args([
                "test",
                "run-namespaces",
                "--project-dir",
                root.to_str().unwrap(),
                "--vars",
                bad_var,
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(252),
            "expected exit 252 for --vars {bad_var:?}, got {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Host errors include a concrete recovery hint.
    let empty_dir = TempDir::new().unwrap();
    let no_deps = Command::new(bin)
        .args([
            "test",
            "run-changed",
            "--project-dir",
            empty_dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(no_deps.status.code(), Some(255));
    assert!(
        no_deps.stderr.is_empty(),
        "JSON output reports host errors on stdout only"
    );
    let no_deps_json: serde_json::Value = serde_json::from_slice(&no_deps.stdout).unwrap();
    assert_eq!(no_deps_json["SchemaVersion"], 1);
    assert_eq!(no_deps_json["Status"], "ERROR");
    assert_eq!(no_deps_json["Kind"], "host");
    assert_eq!(no_deps_json["ExitCode"], 255);
    let no_deps_err = no_deps_json["Error"].as_str().unwrap();
    assert!(
        no_deps_err.contains("deps.edn not found") && no_deps_err.contains("Hint:"),
        "{no_deps_err}"
    );
    // `text` / `table` keep the plain `STATUS: ERROR` report on stderr.
    let no_deps_text = Command::new(bin)
        .args([
            "test",
            "run-changed",
            "--output",
            "text",
            "--project-dir",
            empty_dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(no_deps_text.status.code(), Some(255));
    assert!(no_deps_text.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&no_deps_text.stderr)
            .starts_with("STATUS: ERROR\ndeps.edn not found")
    );
    // Argument errors use `Kind: "syntax"` and exit code 252, from clap and from validation.
    for args in [
        vec!["test", "run-changed", "--no-such-flag"],
        vec!["test", "run-changed", "--since", "-x"],
        vec!["agent", "init-config", "--target", "codex", "--write"],
    ] {
        let bad = Command::new(bin).args(&args).output().unwrap();
        assert_eq!(bad.status.code(), Some(252), "{args:?}");
        assert!(
            bad.stderr.is_empty(),
            "expected empty stderr for {args:?}, got: {}",
            String::from_utf8_lossy(&bad.stderr)
        );
        let j: serde_json::Value = serde_json::from_slice(&bad.stdout).unwrap();
        assert_eq!(j["Status"], "ERROR", "{args:?}");
        assert_eq!(j["Kind"], "syntax", "{args:?}");
        assert_eq!(j["ExitCode"], 252, "{args:?}");
        assert!(!j["Error"].as_str().unwrap().is_empty(), "{args:?}");
    }

    let dead_port = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            "1",
            "--code",
            "(+ 1 2)",
        ])
        .output()
        .unwrap();
    assert_eq!(dead_port.status.code(), Some(255));
    let dead_port_err = String::from_utf8_lossy(&dead_port.stdout);
    assert!(
        dead_port_err.contains("not reachable") && dead_port_err.contains("Hint:"),
        "{dead_port_err}"
    );

    // 3. `evaluate_pre_bash_hook` informs the caller about `CLJEMBER_ALLOW_COLD_TEST=1`.
    let hook_res = evaluate_pre_bash_hook(
        &serde_json::json!({
            "tool_name": "Bash",
            "tool_input": { "command": "clojure -M:test -m kaocha.runner" }
        })
        .to_string(),
    )
    .expect("cold test runner must be denied");
    assert!(
        hook_res.contains(
            "If a cold JVM is strictly required, prefix with CLJEMBER_ALLOW_COLD_TEST=1."
        ),
        "{hook_res}"
    );

    // 4. `agent init-config --target claude` exposes `ClaudeHooks` (plus `SessionStartHook`).
    let init_claude = Command::new(bin)
        .args(["agent", "init-config", "--target", "claude"])
        .output()
        .unwrap();
    assert!(init_claude.status.success());
    let jc: serde_json::Value = serde_json::from_slice(&init_claude.stdout).unwrap();
    assert_eq!(
        jc["ClaudeHooks"]["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        "cljember repl warm-up --context"
    );
    assert_eq!(jc["ClaudeHooks"], jc["SessionStartHook"]);

    // 5. `Cli::command().debug_assert()`, non-empty help on every option, and `after_help`.
    let cmd = Cli::command();
    cmd.clone().debug_assert();

    fn check_all_args_have_help(cmd: &clap::Command, path: &str) {
        for arg in cmd.get_arguments() {
            let id = arg.get_id().as_str();
            if matches!(id, "help" | "version") || arg.is_hide_set() {
                continue;
            }
            let help = arg.get_help().map(|h| h.to_string()).unwrap_or_default();
            assert!(
                !help.trim().is_empty(),
                "CLI option `{id}` under `{path}` is missing a help description"
            );
        }
        for sub in cmd.get_subcommands() {
            let sub_path = format!("{path} {}", sub.get_name());
            check_all_args_have_help(sub, &sub_path);
        }
    }
    check_all_args_have_help(&cmd, "cljember");

    let top_help = Command::new(bin).arg("--help").output().unwrap();
    let top_help_str = String::from_utf8_lossy(&top_help.stdout);
    assert!(
        top_help_str.contains("Exit codes:") && top_help_str.contains("CLJEMBER_FAST_BOOT"),
        "expected exit codes and environment variables in top-level --help:\n{top_help_str}"
    );
}

/// `pr-str` of the JSON document `cljember.agent/run-test-ns-json` returns
/// (`counts` is `[test, pass, fail, error]`).
fn agent_test_json(status: &str, counts: [u64; 4], output: &str) -> String {
    let doc = serde_json::json!({
        "status": status,
        "test": counts[0],
        "pass": counts[1],
        "fail": counts[2],
        "error": counts[3],
        "output": output,
    })
    .to_string();
    serde_json::to_string(&doc).unwrap()
}

/// `pr-str` of a successful `cljember.agent/reload-json` result.
fn agent_reload_ok() -> String {
    serde_json::to_string(r#"{"ok":true,"removed":[],"reloaded":[],"swept":[]}"#).unwrap()
}

#[derive(Debug, Clone)]
struct RecordedNreplReq {
    op: String,
    id: String,
    session: Option<String>,
    interrupt_id: Option<String>,
    ns: Option<String>,
    code: Option<String>,
}

enum MockEvalReply {
    Frames(Vec<Vec<u8>>),
    RawBytes(Vec<u8>),
    StallAfterBytes { prefix: Vec<u8>, hold_ms: u64 },
}

type MockEvalHandler = dyn Fn(&RecordedNreplReq) -> Option<MockEvalReply> + Send + Sync + 'static;

struct MockNreplServer {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    requests: std::sync::Arc<std::sync::Mutex<Vec<RecordedNreplReq>>>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

impl MockNreplServer {
    /// A mock that describes itself as a JVM Clojure nREPL (`eval` op, `clojure` and `java`
    /// versions).
    fn start<F>(eval_handler: F) -> Self
    where
        F: Fn(&RecordedNreplReq) -> Option<MockEvalReply> + Send + Sync + 'static,
    {
        let version = |v: &str| {
            Value::Dict(BTreeMap::from([(
                "version-string".to_string(),
                Value::str_val(v),
            )]))
        };
        Self::with_describe(
            bencode_dict(&[("clojure", version("1.12.0")), ("java", version("21.0.1"))]),
            eval_handler,
        )
    }

    /// A mock whose `describe` reports the given bencoded `versions` dictionary.
    fn with_describe<F>(versions: Vec<u8>, eval_handler: F) -> Self
    where
        F: Fn(&RecordedNreplReq) -> Option<MockEvalReply> + Send + Sync + 'static,
    {
        use std::io::{BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_accept = Arc::clone(&stop);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_accept = Arc::clone(&requests);
        let handler: Arc<MockEvalHandler> = Arc::new(eval_handler);
        let sess_seq = Arc::new(AtomicU64::new(1));

        let accept_thread = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_accept.load(Ordering::SeqCst) {
                    break;
                }
                let stop_conn = Arc::clone(&stop_accept);
                let reqs_conn = Arc::clone(&reqs_accept);
                let handler_conn = Arc::clone(&handler);
                let seq_conn = Arc::clone(&sess_seq);
                let versions_conn = versions.clone();
                workers.push(std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                    let Ok(cloned) = stream.try_clone() else {
                        return;
                    };
                    let mut reader = BufReader::new(cloned);
                    while !stop_conn.load(Ordering::SeqCst) {
                        let Ok(req) = decode_from_reader(&mut reader) else {
                            break;
                        };
                        let rec = RecordedNreplReq {
                            op: req.get_str("op").unwrap_or("").to_string(),
                            id: req.get_str("id").unwrap_or("").to_string(),
                            session: req.get_str("session").map(str::to_string),
                            interrupt_id: req.get_str("interrupt-id").map(str::to_string),
                            ns: req.get_str("ns").map(str::to_string),
                            code: req.get_str("code").map(str::to_string),
                        };
                        reqs_conn.lock().unwrap().push(rec.clone());
                        match rec.op.as_str() {
                            "describe" => {
                                let versions =
                                    decode_from_reader(&mut Cursor::new(versions_conn.clone()))
                                        .unwrap();
                                let ops = Value::Dict(BTreeMap::from([(
                                    "eval".to_string(),
                                    Value::Dict(BTreeMap::new()),
                                )]));
                                let resp = bencode_dict(&[
                                    ("id", Value::str_val(&rec.id)),
                                    ("ops", ops),
                                    ("status", Value::List(vec![Value::str_val("done")])),
                                    ("versions", versions),
                                ]);
                                if stream.write_all(&resp).is_err() {
                                    break;
                                }
                            }
                            "clone" => {
                                let n = seq_conn.fetch_add(1, Ordering::SeqCst);
                                let sid = format!("mock-sess-{n}");
                                let resp = bencode_dict(&[
                                    ("id", Value::str_val(&rec.id)),
                                    ("new-session", Value::str_val(&sid)),
                                    ("status", Value::List(vec![Value::str_val("done")])),
                                ]);
                                if stream.write_all(&resp).is_err() {
                                    break;
                                }
                            }
                            "interrupt" | "close" => {
                                let resp = bencode_dict(&[
                                    ("id", Value::str_val(&rec.id)),
                                    ("status", Value::List(vec![Value::str_val("done")])),
                                ]);
                                let _ = stream.write_all(&resp);
                                let _ = stream.flush();
                                if rec.op == "close" {
                                    break;
                                }
                            }
                            "eval" => {
                                let code = rec.code.as_deref().unwrap_or("");
                                if code.contains("__cljember-preload") {
                                    let resp = bencode_dict(&[
                                        ("id", Value::str_val(&rec.id)),
                                        ("value", Value::str_val("\"none\"")),
                                        ("status", Value::List(vec![Value::str_val("done")])),
                                    ]);
                                    if stream.write_all(&resp).is_err() {
                                        break;
                                    }
                                } else if let Some(reply) = handler_conn(&rec) {
                                    match reply {
                                        MockEvalReply::Frames(frames) => {
                                            let mut write_failed = false;
                                            for frame in frames {
                                                if stream.write_all(&frame).is_err() {
                                                    write_failed = true;
                                                    break;
                                                }
                                                let _ = stream.flush();
                                            }
                                            if write_failed {
                                                break;
                                            }
                                        }
                                        MockEvalReply::RawBytes(raw) => {
                                            let _ = stream.write_all(&raw);
                                            let _ = stream.flush();
                                            break;
                                        }
                                        MockEvalReply::StallAfterBytes { prefix, hold_ms } => {
                                            let _ = stream.write_all(&prefix);
                                            let _ = stream.flush();
                                            let steps = (hold_ms / 25).max(1);
                                            for _ in 0..steps {
                                                if stop_conn.load(Ordering::SeqCst) {
                                                    break;
                                                }
                                                std::thread::sleep(Duration::from_millis(25));
                                            }
                                            break;
                                        }
                                    }
                                } else {
                                    let resp = bencode_dict(&[
                                        ("id", Value::str_val(&rec.id)),
                                        ("value", Value::str_val("\"nil\"")),
                                        ("status", Value::List(vec![Value::str_val("done")])),
                                    ]);
                                    if stream.write_all(&resp).is_err() {
                                        break;
                                    }
                                }
                            }
                            _ => break,
                        }
                        let _ = stream.flush();
                    }
                }));
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Self {
            port,
            stop,
            requests,
            accept_thread: Some(accept_thread),
        }
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn requests(&self) -> Vec<RecordedNreplReq> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockNreplServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn mock_nrepl_protocol_and_fault_harness() {
    use std::time::{Duration, Instant};

    let mock = MockNreplServer::start(|req| {
        let code = req.code.as_deref().unwrap_or("");
        if req.ns.as_deref() == Some("missing.ns") {
            return Some(MockEvalReply::Frames(vec![bencode_dict(&[
                ("id", Value::str_val(&req.id)),
                (
                    "status",
                    Value::List(vec![
                        Value::str_val("namespace-not-found"),
                        Value::str_val("error"),
                        Value::str_val("done"),
                    ]),
                ),
            ])]));
        }
        if code.contains("HANG_MID_FRAME") {
            let partial = format!("d2:id{}:{}5:value", req.id.len(), req.id).into_bytes();
            return Some(MockEvalReply::StallAfterBytes {
                prefix: partial,
                hold_ms: 1500,
            });
        }
        if code.contains("HUGE_OUTPUT") {
            let huge_out = "O".repeat(200);
            let huge_err = "E".repeat(200);
            let huge_val = format!("\"{}\"", "V".repeat(200));
            return Some(MockEvalReply::Frames(vec![
                bencode_dict(&[
                    ("id", Value::str_val(&req.id)),
                    ("out", Value::str_val(&huge_out)),
                ]),
                bencode_dict(&[
                    ("id", Value::str_val(&req.id)),
                    ("err", Value::str_val(&huge_err)),
                ]),
                bencode_dict(&[
                    ("id", Value::str_val(&req.id)),
                    ("value", Value::str_val(&huge_val)),
                    ("ns", Value::str_val("demo.a")),
                    ("status", Value::List(vec![Value::str_val("done")])),
                ]),
            ]));
        }
        if code.contains("CORRUPT_PREFIX") {
            return Some(MockEvalReply::RawBytes(b"z_not_valid_bencode".to_vec()));
        }
        if code.contains("OVERSIZED_LEN") {
            return Some(MockEvalReply::RawBytes(b"d5:value999999999999:xe".to_vec()));
        }
        if code.contains("NORMAL_ROUNDTRIP") {
            return Some(MockEvalReply::Frames(vec![
                bencode_dict(&[
                    ("id", Value::str_val(&req.id)),
                    ("out", Value::str_val("hello\n")),
                ]),
                bencode_dict(&[
                    ("id", Value::str_val(&req.id)),
                    ("err", Value::str_val("warn\n")),
                ]),
                bencode_dict(&[
                    ("id", Value::str_val(&req.id)),
                    ("value", Value::str_val("\"42\"")),
                    ("ns", Value::str_val("demo.a")),
                    ("status", Value::List(vec![Value::str_val("done")])),
                ]),
            ]));
        }
        None
    });

    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"src\"]}\n").unwrap();
    fs::write(root.join("src/demo/a.clj"), "(ns demo.a)\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_cljember");
    let port_str = mock.port().to_string();

    // 1. Normal protocol round-trip (multi-frame out/err/value + session close).
    let ok_out = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--code",
            "(NORMAL_ROUNDTRIP)",
        ])
        .output()
        .unwrap();
    assert_eq!(ok_out.status.code(), Some(0));
    let j_ok: serde_json::Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert_eq!(j_ok["Status"], "OK");
    assert_eq!(j_ok["Values"], serde_json::json!(["42"]));
    assert_eq!(j_ok["Stdout"], "hello\n");
    assert_eq!(j_ok["Stderr"], "warn\n");
    assert_eq!(j_ok["Ns"], "demo.a");
    assert!(
        mock.requests().iter().any(|r| r.op == "close"),
        "expected session close op after normal eval"
    );

    // 2. `namespace-not-found` status without `ex` -> exit 254 EVAL_ERROR.
    let ns_out = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--ns",
            "missing.ns",
            "--code",
            "(+ 1 2)",
        ])
        .output()
        .unwrap();
    assert_eq!(ns_out.status.code(), Some(254));
    let j_ns: serde_json::Value = serde_json::from_slice(&ns_out.stdout).unwrap();
    assert_eq!(j_ns["Status"], "EVAL_ERROR");
    assert!(
        j_ns["Exception"]
            .as_str()
            .unwrap_or("")
            .contains("missing.ns"),
        "{j_ns}"
    );

    // 3. Mid-frame timeout triggers separate-connection `interrupt` with matching session & id.
    let t0 = Instant::now();
    let timeout_out = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--timeout-ms",
            "350",
            "--code",
            "(HANG_MID_FRAME)",
        ])
        .output()
        .unwrap();
    assert_eq!(timeout_out.status.code(), Some(254));
    let j_timeout: serde_json::Value = serde_json::from_slice(&timeout_out.stdout).unwrap();
    assert_eq!(j_timeout["SchemaVersion"], 1);
    assert_eq!(j_timeout["Status"], "EVAL_TIMEOUT");
    assert!(
        j_timeout["Exception"]
            .as_str()
            .unwrap()
            .contains("timed out after 350 ms"),
        "{j_timeout}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(4),
        "mid-frame timeout must finish promptly without Drop stall: {:?}",
        t0.elapsed()
    );
    let reqs = mock.requests();
    let hung_eval = reqs
        .iter()
        .find(|r| {
            r.op == "eval"
                && r.code
                    .as_deref()
                    .is_some_and(|c| c.contains("HANG_MID_FRAME"))
        })
        .expect("recorded HANG_MID_FRAME eval");
    assert!(
        reqs.iter().any(|r| {
            r.op == "interrupt"
                && r.session == hung_eval.session
                && r.interrupt_id.as_deref() == Some(hung_eval.id.as_str())
        }),
        "expected out-of-band interrupt matching session {:?} and id {}: {reqs:?}",
        hung_eval.session,
        hung_eval.id
    );

    // 4. Output truncation caps stdout, stderr, and values while setting Truncated = true.
    let trunc_out = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--max-bytes",
            "40",
            "--code",
            "(HUGE_OUTPUT)",
        ])
        .output()
        .unwrap();
    assert_eq!(trunc_out.status.code(), Some(0));
    let j_trunc: serde_json::Value = serde_json::from_slice(&trunc_out.stdout).unwrap();
    assert_eq!(j_trunc["Truncated"], true, "{j_trunc}");
    assert_eq!(j_trunc["Stdout"].as_str().unwrap().len(), 40);
    assert_eq!(j_trunc["Stderr"].as_str().unwrap().len(), 40);
    let first_val = j_trunc["Values"][0].as_str().unwrap();
    assert!(!first_val.is_empty() && first_val.len() <= 40, "{j_trunc}");

    // 5. Malformed Bencode frames (corrupt prefix and DoS oversized length) fail safely with exit 255.
    for bad_marker in ["(CORRUPT_PREFIX)", "(OVERSIZED_LEN)"] {
        let bad_out = Command::new(bin)
            .args([
                "repl",
                "eval-code",
                "--project-dir",
                root.to_str().unwrap(),
                "--port",
                &port_str,
                "--code",
                bad_marker,
            ])
            .output()
            .unwrap();
        assert_eq!(
            bad_out.status.code(),
            Some(255),
            "expected host error 255 for {bad_marker}, stderr={}",
            String::from_utf8_lossy(&bad_out.stderr)
        );
    }
}

#[test]
fn mock_nrepl_public_paths_retry_kondo_sessions_and_file_param() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let serial_retry_should_pass = Arc::new(AtomicBool::new(true));
    let retry_flag = Arc::clone(&serial_retry_should_pass);

    let mock = MockNreplServer::start(move |req| {
        let code = req.code.as_deref().unwrap_or("");
        if code.contains("cljember.agent/reload-json") {
            return Some(MockEvalReply::Frames(vec![bencode_dict(&[
                ("id", Value::str_val(&req.id)),
                ("value", Value::str_val(agent_reload_ok())),
                ("status", Value::List(vec![Value::str_val("done")])),
            ])]));
        }
        if code.contains("cljember.agent/run-test-nses-parallel-json") {
            // Parallel run of [demo.a-test demo.b-test]: a-test passes, b-test fails concurrently.
            let combined = serde_json::json!([
                {"status": "ok", "test": 1, "pass": 1, "fail": 0, "error": 0, "output": ""},
                {"status": "failed", "test": 1, "pass": 0, "fail": 1, "error": 0,
                 "output": "FAIL in (b-test)\nexpected: 1\n  actual: 2"}
            ])
            .to_string();
            let lit = serde_json::to_string(&combined).unwrap();
            return Some(MockEvalReply::Frames(vec![bencode_dict(&[
                ("id", Value::str_val(&req.id)),
                ("value", Value::str_val(&lit)),
                ("status", Value::List(vec![Value::str_val("done")])),
            ])]));
        }
        if code.contains("cljember.agent/run-test-ns-json") {
            let lit = if retry_flag.load(Ordering::SeqCst) {
                agent_test_json("ok", [1, 1, 0, 0], "")
            } else {
                agent_test_json(
                    "failed",
                    [1, 0, 1, 0],
                    "FAIL in (b-test)\npersistent failure",
                )
            };
            return Some(MockEvalReply::Frames(vec![bencode_dict(&[
                ("id", Value::str_val(&req.id)),
                ("value", Value::str_val(&lit)),
                ("status", Value::List(vec![Value::str_val("done")])),
            ])]));
        }
        if code.contains("FROM_SCRIPT_FILE") {
            return Some(MockEvalReply::Frames(vec![bencode_dict(&[
                ("id", Value::str_val(&req.id)),
                ("value", Value::str_val("\":from-file-ok\"")),
                ("status", Value::List(vec![Value::str_val("done")])),
            ])]));
        }
        if code.contains("FROM_STDIN_PIPE") {
            return Some(MockEvalReply::Frames(vec![bencode_dict(&[
                ("id", Value::str_val(&req.id)),
                ("value", Value::str_val("\":from-stdin-ok\"")),
                ("status", Value::List(vec![Value::str_val("done")])),
            ])]));
        }
        None
    });

    let bin = env!("CARGO_BIN_EXE_cljember");
    let port_str = mock.port().to_string();
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(
        root.join("deps.edn"),
        r#"{:paths ["src"] :aliases {:test {:extra-paths ["test"]}}}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/demo/core.clj"),
        "(ns demo.core)\n(defn f [] 1)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/a_test.clj"),
        "(ns demo.a-test (:require [clojure.test :refer [deftest is]] [demo.core :as c]))\n(deftest a-test (is (= 1 (c/f))))\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/b_test.clj"),
        "(ns demo.b-test (:require [clojure.test :refer [deftest is]] [demo.core :as c]))\n(deftest b-test (is (= 1 (c/f))))\n",
    )
    .unwrap();

    // Path 1: Parallel test failure rescued by serial retry (plus unrescued negative check).
    let rescued = Command::new(bin)
        .args([
            "test",
            "run-namespaces",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--namespaces",
            "demo.a-test,demo.b-test",
        ])
        .output()
        .unwrap();
    assert_eq!(rescued.status.code(), Some(0));
    let j_rescued: serde_json::Value = serde_json::from_slice(&rescued.stdout).unwrap();
    assert_eq!(j_rescued["Status"], "OK", "{j_rescued}");
    assert_eq!(j_rescued["TotalTests"], 2);
    assert_eq!(j_rescued["TotalPass"], 2);
    assert_eq!(j_rescued["TotalFail"], 0);
    assert!(
        j_rescued["Warnings"].as_array().unwrap().iter().any(|w| {
            let s = w.as_str().unwrap_or("");
            s.contains("demo.b-test") && s.contains("passed when re-run serially")
        }),
        "expected serial retry rescue warning: {j_rescued}"
    );
    // Verify serial retry only re-ran `demo.b-test`, not `demo.a-test`.
    let serial_evals: Vec<String> = mock
        .requests()
        .into_iter()
        .filter_map(|r| r.code)
        .filter(|c| c.contains("cljember.agent/run-test-ns-json"))
        .collect();
    assert_eq!(serial_evals.len(), 1, "{serial_evals:?}");
    assert!(serial_evals[0].contains("'demo.b-test") && !serial_evals[0].contains("'demo.a-test"));

    serial_retry_should_pass.store(false, Ordering::SeqCst);
    let unrescued = Command::new(bin)
        .args([
            "test",
            "run-namespaces",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--namespaces",
            "demo.a-test,demo.b-test",
        ])
        .output()
        .unwrap();
    assert_eq!(unrescued.status.code(), Some(254));
    let j_unrescued: serde_json::Value = serde_json::from_slice(&unrescued.stdout).unwrap();
    assert_eq!(j_unrescued["Status"], "TEST_FAILED", "{j_unrescued}");
    serial_retry_should_pass.store(true, Ordering::SeqCst);

    // Path 2: `clj-kondo` 4 branches (`LINT_FAILED`, `warn`, `skip`, malformed JSON fallback).
    let kondo_dir = TempDir::new().unwrap();
    let kondo_bin = kondo_dir.path().join("clj-kondo");
    fs::write(
        &kondo_bin,
        r#"#!/bin/sh
case "$KONDO_MODE" in
  error)
    echo '{"findings":[{"filename":"src/demo/core.clj","row":2,"col":1,"level":"error","message":"unresolved symbol x"}]}'
    exit 3
    ;;
  warn)
    echo '{"findings":[{"filename":"src/demo/core.clj","row":1,"col":1,"level":"warning","message":"unused binding y"}]}'
    exit 2
    ;;
  malformed)
    echo 'NOT_VALID_JSON'
    echo 'clj-kondo internal failure: corrupt cache' >&2
    exit 1
    ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&kondo_bin, fs::Permissions::from_mode(0o755)).unwrap();

    // Branch 2a: LINT_FAILED
    let lint_err = Command::new(bin)
        .env("PATH", kondo_dir.path())
        .env("KONDO_MODE", "error")
        .args([
            "test",
            "run-changed",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--paths",
            "src/demo/core.clj",
        ])
        .output()
        .unwrap();
    assert_eq!(lint_err.status.code(), Some(254));
    let j_le: serde_json::Value = serde_json::from_slice(&lint_err.stdout).unwrap();
    assert_eq!(j_le["Status"], "LINT_FAILED", "{j_le}");
    assert_eq!(j_le["Lint"]["Status"], "failed");
    assert_eq!(j_le["Lint"]["Errors"], 1);
    assert_eq!(
        j_le["Lint"]["Findings"][0]["Message"],
        "unresolved symbol x"
    );

    // Branch 2b: warn (overall Status remains OK)
    let lint_warn = Command::new(bin)
        .env("PATH", kondo_dir.path())
        .env("KONDO_MODE", "warn")
        .args([
            "test",
            "run-changed",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--paths",
            "src/demo/core.clj",
        ])
        .output()
        .unwrap();
    assert_eq!(lint_warn.status.code(), Some(0));
    let j_lw: serde_json::Value = serde_json::from_slice(&lint_warn.stdout).unwrap();
    assert_eq!(j_lw["Status"], "OK", "{j_lw}");
    assert_eq!(j_lw["Lint"]["Status"], "warn");
    assert_eq!(j_lw["Lint"]["Warnings"], 1);
    assert_eq!(j_lw["Lint"]["Errors"], 0);

    // Branch 2c: skip (clj-kondo absent from PATH)
    let empty_bin = TempDir::new().unwrap();
    let lint_skip = Command::new(bin)
        .env("PATH", empty_bin.path())
        .args([
            "test",
            "run-changed",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--paths",
            "src/demo/core.clj",
        ])
        .output()
        .unwrap();
    assert_eq!(lint_skip.status.code(), Some(0));
    let j_ls: serde_json::Value = serde_json::from_slice(&lint_skip.stdout).unwrap();
    assert_eq!(j_ls["Status"], "OK", "{j_ls}");
    assert_eq!(j_ls["Lint"]["Status"], "skip");

    // Branch 2d: malformed JSON fallback captures stderr as error finding and triggers LINT_FAILED
    let lint_bad = Command::new(bin)
        .env("PATH", kondo_dir.path())
        .env("KONDO_MODE", "malformed")
        .args([
            "test",
            "run-changed",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--paths",
            "src/demo/core.clj",
        ])
        .output()
        .unwrap();
    assert_eq!(lint_bad.status.code(), Some(254));
    let j_lb: serde_json::Value = serde_json::from_slice(&lint_bad.stdout).unwrap();
    assert_eq!(j_lb["Status"], "LINT_FAILED", "{j_lb}");
    assert_eq!(j_lb["Lint"]["Status"], "error");
    assert_eq!(j_lb["Lint"]["Errors"], 1);
    assert_eq!(
        j_lb["Lint"]["Findings"][0]["Message"],
        "clj-kondo internal failure: corrupt cache"
    );

    // Path 3: `repl list-sessions` (JSON + table, sorted active sessions + dead session pruning).
    let runtime = TempDir::new().unwrap();
    let fake_bin = TempDir::new().unwrap();
    let clj_stub = fake_bin.path().join("clojure");
    fs::write(
        &clj_stub,
        format!(
            "#!/bin/sh\necho \"nREPL server started on port {}\"\nexec sleep 30\n",
            mock.port()
        ),
    )
    .unwrap();
    fs::set_permissions(&clj_stub, fs::Permissions::from_mode(0o755)).unwrap();
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let stub_path = format!("{}:{orig_path}", fake_bin.path().display());

    let proj_a = td.path().join("ws_a");
    let proj_b = td.path().join("ws_b");
    for p in [&proj_a, &proj_b] {
        fs::create_dir_all(p.join("src")).unwrap();
        fs::write(
            p.join("deps.edn"),
            "{:paths [\"src\"] :aliases {:test {}}}\n",
        )
        .unwrap();
    }
    for (p, alias) in [(&proj_b, "test"), (&proj_a, "test")] {
        let w = Command::new(bin)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("PATH", &stub_path)
            .args([
                "repl",
                "warm-up",
                "--wait",
                "--project-dir",
                p.to_str().unwrap(),
                "--aliases",
                alias,
            ])
            .output()
            .unwrap();
        assert_eq!(w.status.code(), Some(0));
    }

    let rdir = runtime.path().join("cljember");
    let dead_json = rdir.join("deadbeef00000000.json");
    let dead_touch = rdir.join("deadbeef00000000.touch");
    let dead_log = rdir.join("deadbeef00000000.log");
    fs::write(
        &dead_json,
        serde_json::json!({
            "project_dir": "/tmp/nonexistent-dead-project",
            "pid": 999_999_999u32,
            "pid_start_time": "1",
            "port": 59999u16,
            "aliases": ["test"],
            "manifest_hash": "0",
            "started_at_ms": 1u64,
            "last_used_ms": 1u64,
            "idle_ttl_sec": 1800u64,
            "log_path": dead_log.to_str().unwrap(),
            "touch_path": dead_touch.to_str().unwrap()
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&dead_touch, "0").unwrap();
    fs::write(&dead_log, "dead").unwrap();

    let ls_json = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "list-sessions", "--output", "json"])
        .output()
        .unwrap();
    assert_eq!(ls_json.status.code(), Some(0));
    let j_ls_sess: serde_json::Value = serde_json::from_slice(&ls_json.stdout).unwrap();
    assert_eq!(j_ls_sess["Status"], "OK");
    let sessions = j_ls_sess["Sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2, "{j_ls_sess}");
    assert!(
        sessions[0]["ProjectDir"]
            .as_str()
            .unwrap()
            .ends_with("ws_a")
            && sessions[1]["ProjectDir"]
                .as_str()
                .unwrap()
                .ends_with("ws_b"),
        "sessions must be sorted by ProjectDir: {j_ls_sess}"
    );
    assert!(
        !dead_json.exists() && !dead_touch.exists() && !dead_log.exists(),
        "list-sessions must prune dead session runtime files"
    );

    let ls_table = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "list-sessions", "--output", "table"])
        .output()
        .unwrap();
    assert_eq!(ls_table.status.code(), Some(0));
    let table_txt = String::from_utf8_lossy(&ls_table.stdout);
    assert!(
        table_txt.contains("Port   Pid")
            && table_txt.contains("Status  Aliases  ProjectDir")
            && table_txt.contains("  ready   test")
            && table_txt.contains("ws_a")
            && table_txt.contains("ws_b")
            && !table_txt.contains('\t'),
        "table output is column-aligned without tabs: {table_txt}"
    );
    assert!(
        sessions.iter().all(|s| s["Status"] == "ready"),
        "{j_ls_sess}"
    );
    assert_eq!(j_ls_sess["SchemaVersion"], 1);

    // `text` is the minimal tab-separated form; `--detail` adds diagnostics columns.
    let ls_text = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "list-sessions", "--detail", "--output", "text"])
        .output()
        .unwrap();
    assert_eq!(ls_text.status.code(), Some(0));
    let text_txt = String::from_utf8_lossy(&ls_text.stdout);
    assert!(
        text_txt.contains(
            "Port\tPid\tStatus\tAliases\tProjectDir\tUptimeSec\tIdleSec\tIdleTtlSec\tSyncedFiles\tClojure\tJava\tLogPath"
        ) && text_txt.contains("\tready\ttest\t")
            && text_txt.contains("\t1.12.0\t21.0.1\t"),
        "{text_txt}"
    );
    let ls_detail = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "list-sessions", "--detail"])
        .output()
        .unwrap();
    let j_detail: serde_json::Value = serde_json::from_slice(&ls_detail.stdout).unwrap();
    let detail = &j_detail["Sessions"][0]["Detail"];
    assert_eq!(detail["ClojureVersion"], "1.12.0");
    assert_eq!(detail["JavaVersion"], "21.0.1");
    assert!(detail["IdleTtlSec"].is_u64() && detail["LogPath"].is_string());
    assert!(sessions[0].get("Detail").is_none());

    for p in [&proj_a, &proj_b] {
        let _ = Command::new(bin)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(["repl", "stop-session", "--project-dir", p.to_str().unwrap()])
            .output();
    }

    // Path 4: `repl eval-code --code file://...` (file path, `/dev/stdin`, and missing file 252).
    let script_path = td.path().join("eval_script.clj");
    fs::write(&script_path, "(FROM_SCRIPT_FILE)\n").unwrap();
    let file_arg = format!("file://{}", script_path.display());
    let file_out = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--code",
            &file_arg,
        ])
        .output()
        .unwrap();
    assert_eq!(file_out.status.code(), Some(0));
    let j_file: serde_json::Value = serde_json::from_slice(&file_out.stdout).unwrap();
    assert_eq!(j_file["Values"], serde_json::json!([":from-file-ok"]));

    let mut stdin_child = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--code",
            "file:///dev/stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    stdin_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"(FROM_STDIN_PIPE)\n")
        .unwrap();
    let stdin_out = stdin_child.wait_with_output().unwrap();
    assert_eq!(stdin_out.status.code(), Some(0));
    let j_stdin: serde_json::Value = serde_json::from_slice(&stdin_out.stdout).unwrap();
    assert_eq!(j_stdin["Values"], serde_json::json!([":from-stdin-ok"]));

    let missing_file = Command::new(bin)
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--code",
            "file:///tmp/cljember-nonexistent-eval-999999.clj",
        ])
        .output()
        .unwrap();
    assert_eq!(missing_file.status.code(), Some(252));
}

#[test]
fn end_to_end_live_public_paths_retry_file_sessions_and_ttl() {
    use std::time::{Duration, Instant};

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
        root.join("src/demo/shared.clj"),
        "(ns demo.shared)\n(def ^java.util.concurrent.atomic.AtomicInteger in-flight (java.util.concurrent.atomic.AtomicInteger. 0))\n",
    )
    .unwrap();
    for (fname, ns_name, t_name) in [
        ("race_a_test.clj", "demo.race-a-test", "race-a-test"),
        ("race_b_test.clj", "demo.race-b-test", "race-b-test"),
    ] {
        fs::write(
            root.join("test/demo").join(fname),
            format!(
                "(ns {ns_name}\n  (:require [clojure.test :refer [deftest is]]\n            [demo.shared :as shared]))\n\
                 (deftest {t_name}\n  \
                   (.incrementAndGet shared/in-flight)\n  \
                   (try\n    \
                     (let [overlapped (loop [i 0]\n                        \
                                        (if (>= (.get shared/in-flight) 2)\n                          \
                                          true\n                          \
                                          (if (< i 25)\n                            \
                                            (do (Thread/sleep 10) (recur (inc i)))\n                            \
                                            false)))]\n      \
                       (when overlapped (Thread/sleep 50))\n      \
                       (is (not overlapped)))\n    \
                     (finally\n      \
                       (.decrementAndGet shared/in-flight))))\n"
            ),
        )
        .unwrap();
    }
    let script_path = root.join("live_script.clj");
    fs::write(
        &script_path,
        "(println \"live-file-ok\")\n#?(:clj (+ 19 23) :cljs 0)\n",
    )
    .unwrap();
    init_git_repo(root);

    // 1. Background `warm-up` (without `--wait`) with short `--idle-ttl-sec 2`.
    //    Cold JVM boot (~2.5-4s) must NOT consume the post-boot idle TTL before a follow-up attaches.
    let wu = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "warm-up",
            "--project-dir",
            pdir,
            "--idle-ttl-sec",
            "2",
        ])
        .output()
        .unwrap();
    assert_eq!(wu.status.code(), Some(0));
    let j_wu: serde_json::Value = serde_json::from_slice(&wu.stdout).unwrap();
    let warm_pid = j_wu["Pid"].as_u64().expect("spawned pid") as u32;
    let log_path = j_wu["LogPath"].as_str().expect("log path").to_string();

    // Wait until the detached JVM logs its nREPL port, then wait 700ms (still well within 2s of boot).
    let boot_deadline = Instant::now() + Duration::from_secs(20);
    let mut booted = false;
    while Instant::now() < boot_deadline {
        if let Ok(log_txt) = fs::read_to_string(&log_path)
            && parse_port_from_log(&log_txt).is_some()
        {
            booted = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        booted,
        "background warm-up daemon did not announce port in time"
    );
    std::thread::sleep(Duration::from_millis(700));

    // 2. Attach via `repl eval-code --code file://...`: must reuse `warm_pid` (ColdStarted == false).
    let file_uri = format!("file://{}", script_path.display());
    let ev = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "repl",
            "eval-code",
            "--project-dir",
            pdir,
            "--idle-ttl-sec",
            "2",
            "--code",
            &file_uri,
        ])
        .output()
        .unwrap();
    assert_eq!(
        ev.status.code(),
        Some(0),
        "eval-code file:// failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ev.stdout),
        String::from_utf8_lossy(&ev.stderr)
    );
    let j_ev: serde_json::Value = serde_json::from_slice(&ev.stdout).unwrap();
    assert_eq!(j_ev["Status"], "OK", "{j_ev}");
    assert_eq!(j_ev["Values"], serde_json::json!(["42"]));
    assert_eq!(j_ev["Stdout"], "live-file-ok\n");
    assert_eq!(
        j_ev["Session"]["ColdStarted"], false,
        "warm-up daemon died prematurely during/after boot instead of honoring post-boot idle_ttl_sec: {j_ev}"
    );
    assert_eq!(j_ev["Session"]["Pid"].as_u64(), Some(u64::from(warm_pid)));

    // 3. `repl list-sessions` reports the live session.
    let ls = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "list-sessions", "--output", "json"])
        .output()
        .unwrap();
    assert_eq!(ls.status.code(), Some(0));
    let j_ls: serde_json::Value = serde_json::from_slice(&ls.stdout).unwrap();
    assert_eq!(j_ls["Sessions"].as_array().unwrap().len(), 1, "{j_ls}");
    assert_eq!(
        j_ls["Sessions"][0]["Pid"].as_u64(),
        Some(u64::from(warm_pid))
    );

    // 4. Parallel failure rescued by serial retry on the live JVM.
    let retry_out = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "test",
            "run-namespaces",
            "--project-dir",
            pdir,
            "--idle-ttl-sec",
            "2",
            "--namespaces",
            "demo.race-a-test,demo.race-b-test",
        ])
        .output()
        .unwrap();
    assert_eq!(
        retry_out.status.code(),
        Some(0),
        "live parallel->serial retry failed: {}",
        String::from_utf8_lossy(&retry_out.stdout)
    );
    let j_retry: serde_json::Value = serde_json::from_slice(&retry_out.stdout).unwrap();
    assert_eq!(j_retry["Status"], "OK", "{j_retry}");
    assert_eq!(j_retry["TotalTests"], 2);
    assert_eq!(j_retry["TotalPass"], 2);
    assert_eq!(j_retry["TotalFail"], 0);
    assert!(
        j_retry["Warnings"].as_array().unwrap().iter().any(|w| w
            .as_str()
            .unwrap_or("")
            .contains("passed when re-run serially")),
        "expected serial retry warning on live JVM: {j_retry}"
    );

    // 5. `idle_ttl_sec` automatic shutdown: without further commands, `warm_pid` exits and cleans up.
    let ttl_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < ttl_deadline && is_pid_alive(warm_pid) {
        std::thread::sleep(Duration::from_millis(150));
    }
    assert!(
        !is_pid_alive(warm_pid),
        "managed daemon pid {warm_pid} did not auto-exit after idle_ttl_sec=2"
    );

    let rdir = runtime.path().join("cljember");
    let remaining_json_or_touch: Vec<_> = fs::read_dir(&rdir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            matches!(
                p.extension().and_then(|s| s.to_str()),
                Some("json" | "touch" | "log")
            )
        })
        .collect();
    assert!(
        remaining_json_or_touch.is_empty(),
        "watchdog must remove .json/.touch/.log on idle_ttl_sec exit, left: {remaining_json_or_touch:?}"
    );

    let ls_after = Command::new(bin)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["repl", "list-sessions", "--output", "json"])
        .output()
        .unwrap();
    let j_ls_after: serde_json::Value = serde_json::from_slice(&ls_after.stdout).unwrap();
    assert_eq!(
        j_ls_after["Sessions"],
        serde_json::json!([]),
        "{j_ls_after}"
    );
}

#[test]
fn format_test_count() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    let count_mode = Arc::new(AtomicU64::new(1));
    let count_clone = Arc::clone(&count_mode);

    let mock = MockNreplServer::start(move |req| {
        let code = req.code.as_deref().unwrap_or("");
        if code.contains("cljember.agent/reload-json") {
            return Some(MockEvalReply::Frames(vec![bencode_dict(&[
                ("id", Value::str_val(&req.id)),
                ("value", Value::str_val(agent_reload_ok())),
                ("status", Value::List(vec![Value::str_val("done")])),
            ])]));
        }
        if code.contains("cljember.agent/run-test-ns-json") {
            let n = count_clone.load(Ordering::SeqCst);
            let lit = agent_test_json("ok", [n, n, 0, 0], "");
            return Some(MockEvalReply::Frames(vec![bencode_dict(&[
                ("id", Value::str_val(&req.id)),
                ("value", Value::str_val(&lit)),
                ("status", Value::List(vec![Value::str_val("done")])),
            ])]));
        }
        None
    });

    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"test\"]}\n").unwrap();
    fs::write(
        root.join("test/demo/one_test.clj"),
        "(ns demo.one-test (:require [clojure.test :refer [deftest is]]))\n(deftest t (is true))\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_cljember");
    let port_str = mock.port().to_string();

    // 1 test -> singular `1 test,` (never `1 tests,`).
    let out1 = Command::new(bin)
        .args([
            "test",
            "run-namespaces",
            "--project-dir",
            root.to_str().unwrap(),
            "--port",
            &port_str,
            "--namespaces",
            "demo.one-test",
            "--output",
            "table",
        ])
        .output()
        .unwrap();
    assert_eq!(out1.status.code(), Some(0));
    let txt1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        txt1.contains("(1 test, 1 pass, 0 fail, 0 error)")
            && txt1.contains("  1 test, 1 pass, 0 fail, 0 error")
            && !txt1.contains('\t')
            && !txt1.contains("1 tests"),
        "expected singular `1 test` in table output:\n{txt1}"
    );

    // 0 and 2 tests -> plural `0 tests,` / `2 tests,`.
    for n in [0u64, 2u64] {
        count_mode.store(n, Ordering::SeqCst);
        let out_n = Command::new(bin)
            .args([
                "test",
                "run-namespaces",
                "--project-dir",
                root.to_str().unwrap(),
                "--port",
                &port_str,
                "--namespaces",
                "demo.one-test",
                "--output",
                "table",
            ])
            .output()
            .unwrap();
        assert_eq!(out_n.status.code(), Some(0));
        let txt_n = String::from_utf8_lossy(&out_n.stdout);
        let expected = format!("{n} tests, {n} pass, 0 fail, 0 error");
        assert!(
            txt_n.contains(&format!("({expected})")) && txt_n.contains(&format!("  {expected}")),
            "expected plural `{expected}` in table output:\n{txt_n}"
        );
        // A namespace that ran 0 tests keeps `STATUS: OK` and exit code 0 but is called out.
        assert_eq!(
            txt_n.contains("WARNING: No test namespace covers: demo.one-test (0 tests ran there)"),
            n == 0,
            "{txt_n}"
        );
    }
}

/// Runs the CLI against `root` with an isolated runtime directory: (exit code, stdout, stderr).
fn run_cli(root: &Path, runtime: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_cljember"))
        .env("XDG_RUNTIME_DIR", runtime)
        .args(args)
        .arg("--project-dir")
        .arg(root)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn init_config_write_merges_settings_idempotently() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    let runtime = TempDir::new().unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"src\"]}").unwrap();
    let args = ["agent", "init-config", "--write"];
    let settings = root.join(".claude/settings.json");

    let (code, stdout, stderr) = run_cli(root, runtime.path(), &args);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let created: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert!(created["hooks"]["PreToolUse"].is_array(), "{created}");

    // Existing keys and foreign hooks survive the merge.
    fs::write(
        &settings,
        r#"{"model":"keep","hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"other-tool"}]}]}}"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run_cli(root, runtime.path(), &args);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let merged = fs::read_to_string(&settings).unwrap();
    let j: serde_json::Value = serde_json::from_str(&merged).unwrap();
    assert_eq!(j["model"], "keep");
    assert!(merged.contains("other-tool"), "{merged}");
    assert!(merged.contains("hook-pre-bash"), "{merged}");
    assert!(merged.contains("hook-post-edit"), "{merged}");

    // A second write changes nothing.
    let (code, _, _) = run_cli(root, runtime.path(), &args);
    assert_eq!(code, Some(0));
    assert_eq!(fs::read_to_string(&settings).unwrap(), merged);

    // An unreadable settings file is reported and left untouched.
    fs::write(&settings, "{not json").unwrap();
    let (code, _, _) = run_cli(root, runtime.path(), &args);
    assert_eq!(code, Some(255));
    assert_eq!(fs::read_to_string(&settings).unwrap(), "{not json");
}

#[test]
fn project_config_keys_and_kaocha_skips() {
    let td = TempDir::new().unwrap();
    let root = td.path();
    let resolve = || cljember::deps_edn::resolve_project_config(root, &[], &[]);
    fs::create_dir_all(root.join("test/demo")).unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"src\" \"test\"]}").unwrap();
    fs::write(
        root.join(".cljember.edn"),
        "{:scope :affected :lint false :test-macros [defcheck] :def-macros [s/defn] :recycle-threshold 25}",
    )
    .unwrap();
    fs::write(
        root.join("tests.edn"),
        "#kaocha/v1 {:kaocha.filter/skip [demo.slow-test demo.unit-test/one-var]\n :tests [{:id :unit :skip [demo.suite-test]}]}",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/macro_test.clj"),
        "(ns demo.macro-test (:require [demo.dsl :refer [defcheck]]))\n(defcheck c (is true))\n",
    )
    .unwrap();

    let cfg = resolve().unwrap();
    assert_eq!(cfg.scope.as_deref(), Some("affected"));
    assert_eq!(cfg.lint, Some(false));
    assert_eq!(cfg.recycle_threshold, Some(25));
    assert!(cfg.def_macros.def_macros.contains("defn"));
    assert_eq!(
        cfg.exclude_test_ns.iter().collect::<Vec<_>>(),
        ["demo.slow-test", "demo.suite-test"]
    );
    let graph = cljember::ns_graph::scan_config_graph(root, &cfg).unwrap();
    assert!(
        graph.test_namespaces.contains("demo.macro-test"),
        "a :test-macros form marks a test namespace"
    );

    for bad in [
        "{:scope :everything}",
        "{:lint :yes}",
        "{:recycle-threshold -1}",
    ] {
        fs::write(root.join(".cljember.edn"), bad).unwrap();
        let err = resolve().expect_err(bad);
        assert!(err.contains(".cljember.edn"), "{bad}: {err}");
    }
}

#[test]
fn git_changed_since_revision_and_work_tree_detection() {
    use cljember::runner::{detect_git_changed_since, is_git_work_tree};
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let td = TempDir::new().unwrap();
    let root = td.path();
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::write(root.join("deps.edn"), "{:paths [\"src\"]}").unwrap();
    fs::write(root.join("src/demo/a.clj"), "(ns demo.a)\n").unwrap();
    fs::write(root.join("src/demo/b.clj"), "(ns demo.b)\n").unwrap();
    assert!(!is_git_work_tree(root));
    init_git_repo(root);
    assert!(is_git_work_tree(root));

    fs::write(root.join("src/demo/a.clj"), "(ns demo.a)\n(def x 1)\n").unwrap();
    fs::remove_file(root.join("src/demo/b.clj")).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "second"]);
    let (changed, deleted) = detect_git_changed_since(root, "HEAD~1").unwrap();
    assert_eq!(changed, ["src/demo/a.clj"]);
    assert_eq!(deleted, ["src/demo/b.clj"]);
    assert!(detect_git_changed_since(root, "no-such-rev").is_err());
}

#[test]
fn end_to_end_live_eval_contracts_defonce_and_hash_fallback() {
    if std::env::var_os("NIX_BUILD_TOP").is_some() {
        return;
    }
    if Command::new("clojure").arg("--version").output().is_err() {
        return;
    }
    let td = TempDir::new().unwrap();
    let root = td.path();
    let runtime = TempDir::new().unwrap();
    let _guard = StopGuard {
        bin: env!("CARGO_BIN_EXE_cljember"),
        runtime: runtime.path(),
        pdir: root.to_str().unwrap(),
    };
    let run = |args: &[&str]| {
        let (code, stdout, stderr) = run_cli(root, runtime.path(), args);
        let j: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("{e}: stdout={stdout} stderr={stderr}"));
        (code, j, stderr)
    };
    let eval = |code: &str, extra: &[&str]| {
        let mut args = vec!["repl", "eval-code", "--code", code];
        args.extend_from_slice(extra);
        run(&args)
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
    let core = |state: &str, body: &str| {
        fs::write(
            root.join("src/demo/core.clj"),
            format!("(ns demo.core)\n(defonce state (atom {state}))\n{body}\n"),
        )
        .unwrap();
    };
    core("1", "(defn v [] 1)\n(defn gone [] :old)");
    fs::write(
        root.join("src/demo/lonely.clj"),
        "(ns demo.lonely)\n(defn w [] 1)\n",
    )
    .unwrap();
    fs::write(
        root.join("test/demo/core_test.clj"),
        "(ns demo.core-test (:require [clojure.test :refer [deftest is]] [demo.core :as c]))\n(deftest t (is (pos? (c/v))))\n",
    )
    .unwrap();

    // `--ns` requires an unloaded project namespace; an unknown namespace is an EVAL_ERROR.
    let (code, j, _) = eval("(swap! state + 41)", &["--ns", "demo.core"]);
    assert_eq!((code, &j["Values"][0]), (Some(0), &"42".into()), "{j}");
    let (code, j, _) = eval("1", &["--ns", "demo.nowhere"]);
    assert_eq!(code, Some(254), "{j}");
    assert_eq!(j["Status"], "EVAL_ERROR", "{j}");

    // `--debug` diagnostics go to stderr only.
    let (code, j, stderr) = eval("1", &["--debug"]);
    assert_eq!(code, Some(0), "{j}");
    assert!(!stderr.trim().is_empty(), "--debug must write to stderr");

    // Outside git, `run-changed` uses the content hashes of the previous sync. A changed
    // `defonce` keeps its value and is reported.
    core("7", "(defn v [] 2)\n(defn gone [] :old)");
    let (code, j, _) = run(&["test", "run-changed", "--scope", "affected"]);
    assert_eq!(code, Some(0), "{j}");
    assert_eq!(
        j["ChangedNamespaces"],
        serde_json::json!(["demo.core"]),
        "{j}"
    );
    assert_eq!(j["TotalTests"], 1, "{j}");
    assert!(j["Warnings"].to_string().contains("demo.core/state"), "{j}");
    let (_, j, _) = eval("@demo.core/state", &[]);
    assert_eq!(j["Values"][0], "42", "{j}");

    // `--no-sync` evaluates against the loaded code even when the working tree is broken.
    core("7", "(defn v [] (undefined-fn))\n(defn gone [] :old)");
    let (code, j, _) = eval("(demo.core/v)", &["--no-sync"]);
    assert_eq!((code, &j["Values"][0]), (Some(0), &"2".into()), "{j}");
    let (code, j, _) = eval("(demo.core/v)", &[]);
    assert_eq!(code, Some(254), "{j}");
    assert_eq!(j["Status"], "COMPILE_ERROR", "{j}");

    // Through an explicit `--port`, a var the source no longer defines is swept in the JVM
    // while the `defonce` state survives.
    core("7", "(defn v [] 3)\n(defn gone [] :old)");
    let (code, j, _) = eval("(demo.core/v)", &[]);
    assert_eq!((code, &j["Values"][0]), (Some(0), &"3".into()), "{j}");
    let port = j["Session"]["Port"].to_string();
    core("7", "(defn v [] 4)");
    let external = TempDir::new().unwrap();
    let (code, stdout, stderr) = run_cli(
        root,
        external.path(),
        &[
            "test",
            "run-changed",
            "--paths",
            "src/demo/core.clj",
            "--scope",
            "affected",
            "--port",
            &port,
        ],
    );
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("demo.core/gone"), "{stdout}");
    let (_, j, _) = eval(
        "[(some? (resolve 'demo.core/gone)) @demo.core/state (demo.core/v)]",
        &["--no-sync"],
    );
    assert_eq!(j["Values"][0], "[false 42 4]", "{j}");
}

/// Run `code slice --output text` on a single-file `demo` namespace.
fn slice_text(src: &str, args: &[&str]) -> String {
    let td = TempDir::new().unwrap();
    fs::create_dir_all(td.path().join("src")).unwrap();
    fs::write(td.path().join("deps.edn"), r#"{:paths ["src"]}"#).unwrap();
    fs::write(td.path().join("src/demo.clj"), src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cljember"))
        .args(["code", "slice", "--output", "text", "--project-dir"])
        .arg(td.path())
        .args(args)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn slice_keeps_same_line_definitions_distinct() {
    let src = "(ns demo)\n(defn a [] 1) (defn b [] (a))\n(defn c [] [(a) (b)])\n";
    for symbols in ["a,b", "b,a", "a,b,a"] {
        let t = slice_text(src, &["--symbols", symbols]);
        assert!(t.contains("matched 2, graph 2, defs 2"), "{t}");
        assert!(t.contains("[] | calls: demo/a | called-by: demo/c"), "{t}");
        assert!(t.contains("called-by: demo/b, demo/c"), "{t}");
    }
}

#[test]
fn slice_resolves_calls_by_lexical_scope() {
    let calls = |form: &str| {
        let t = slice_text(
            &format!("(ns demo)\n(defn helper [& _] 1)\n{form}\n"),
            &["--symbols", "probe"],
        );
        assert!(t.contains("matched 1"), "{t}");
        t.contains("calls: demo/helper")
    };
    for form in [
        "(defn probe [] [(helper) (let [helper 0] helper)])",
        "(defn probe [id] (let [helper (helper id)] (str helper)))",
        "(defn probe [] (if-let [helper nil] helper (helper)))",
        "(defn probe [m] (let [{:keys [helper] :or {helper (helper)}} m] helper))",
        "(defn probe ([helper] helper) ([a b] (helper a b)))",
        "(defn probe [xs] (for [helper (helper xs)] helper))",
        "(defn probe [] (try 1 (catch Exception helper helper)) (helper))",
        "(defn probe [] (as-> (helper) helper (inc helper)))",
        "(defn probe [xs] (mapv (fn [helper] helper) xs) (helper))",
    ] {
        assert!(calls(form), "missing call: {form}");
    }
    for form in [
        "(defn probe [helper] (helper))",
        "(defn probe [{:keys [helper]}] #(helper %))",
        "(defn probe [[a & helper :as all]] (helper a all))",
        "(defn probe [m] (let [{helper :h :or {helper 1}} m] (helper)))",
        "(defn probe [] (letfn [(other [] (helper)) (helper [] 1)] (helper)))",
        "(defn probe [xs] (for [x xs :let [helper x] :when (helper)] (helper x)))",
        "(defn probe [xs] (doseq [helper xs] (helper)))",
        "(defn probe [] (as-> 1 helper (helper)))",
        "(defn probe [] (try 1 (catch Exception helper (helper))))",
        "(defn probe [] (fn helper [] (helper)))",
        "(defn probe [helper] (let [x 1 helper (helper x)] (helper)))",
    ] {
        assert!(!calls(form), "shadowed call reported: {form}");
    }
}

#[test]
fn slice_text_stays_within_max_bytes() {
    let mut src = String::from("(ns demo)\n");
    for i in 0..180 {
        src.push_str(&format!(
            "(defn func-{i:03} [x]\n  (func-{:03} (assoc x :status {i})))\n",
            (i + 1) % 180
        ));
    }
    let list = |prefix: &str, n: usize| {
        let names: Vec<String> = (0..n).map(|i| format!("{prefix}-{i:03}")).collect();
        names.join(",")
    };
    let (found, missing) = (list("func", 120), list("no.such/zzz", 60));
    for query in [
        ["--symbols", found.as_str()],
        ["--symbols", missing.as_str()],
        ["--query", ":status"],
        ["--ns", "demo"],
    ] {
        let full = slice_text(&src, &[&query[..], &["--max-bytes", "1000000"]].concat());
        for cap in [0, 64, 300, 1000, 2000, 4000, 10240] {
            let cap_arg = cap.to_string();
            let t = slice_text(&src, &[&query[..], &["--max-bytes", &cap_arg]].concat());
            assert!(t.len() <= cap, "{} > {cap}: {t}", t.len());
            assert!(cap < 300 || t == full || t.contains("| truncated"), "{t}");
        }
    }
    // Elided entries are counted, never dropped silently.
    let t = slice_text(&src, &["--symbols", &missing, "--max-bytes", "1000"]);
    assert!(t.contains(";; not found: no.such/zzz-000"), "{t}");
    assert!(t.contains("+50 more"), "{t}");
}

#[test]
fn end_to_end_live_restore_retries_partial_reload() {
    if std::env::var_os("NIX_BUILD_TOP").is_some()
        || Command::new("clojure").arg("--version").output().is_err()
    {
        return;
    }
    let project = TempDir::new().unwrap();
    let runtime = TempDir::new().unwrap();
    let root = project.path();
    let _guard = StopGuard {
        bin: env!("CARGO_BIN_EXE_cljember"),
        runtime: runtime.path(),
        pdir: root.to_str().unwrap(),
    };
    fs::create_dir_all(root.join("src/demo")).unwrap();
    fs::write(root.join("deps.edn"), r#"{:paths ["src"]}"#).unwrap();
    let file = root.join("src/demo/core.clj");
    let original = "(ns demo.core) (defn value [] 1)";
    fs::write(&file, original).unwrap();
    fs::write(
        root.join("src/demo/core_test.clj"),
        "(ns demo.core-test (:require [clojure.test :refer [deftest is]] [demo.core :as c]))
         (deftest value-test (is (= 1 (c/value))))",
    )
    .unwrap();
    init_git_repo(root);
    let run = |args: &[&str], expected| {
        let (code, stdout, stderr) = run_cli(root, runtime.path(), args);
        assert_eq!(code, Some(expected), "{stdout} {stderr}");
        serde_json::from_str::<serde_json::Value>(&stdout).unwrap()
    };
    let all = &["test", "run-namespaces", "--all"];
    let changed = &["test", "run-changed", "--scope", "affected", "--no-lint"];
    run(all, 0);
    for (args, scope) in [
        (changed.as_slice(), "affected"),
        (all.as_slice(), "smart"),
        (["repl", "eval-code", "--code", "1"].as_slice(), "direct"),
    ] {
        fs::write(&file, "(ns demo.core) (defn value [] 2) (def bad missing)").unwrap();
        let error = run(args, 254);
        assert_eq!(error["Status"], "COMPILE_ERROR", "{error}");
        git(root, &["restore", "src/demo/core.clj"]);
        let report = run(&["test", "run-changed", "--scope", scope, "--no-lint"], 0);
        assert_eq!(report["TotalPass"], 1, "{report}");
        let clean = run(changed, 0);
        assert_eq!(clean["TotalTests"], 0, "{clean}");
        run(all, 0);
    }
}

use cljember::bencode::{NreplClient, Value, decode_from_reader};
use cljember::daemon::compute_manifest_hash;
use cljember::deps_edn::{discover_project_root, resolve_project_config};
use cljember::ns_graph::scan_config_graph;
use cljember::planner::plan_reload;
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::{fs::PermissionsExt, net::UnixListener};
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use tempfile::tempdir;

fn write(root: &Path, path: &str, src: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, src).unwrap()
}

#[test]
fn closest_project_and_manifest_priority() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("module");
    write(dir.path(), "deps.edn", "{}");
    write(
        &root,
        "bb.edn",
        r#"{:paths ["lib" "lib" "../external"] :test-paths ["spec"] :tasks {test (println "test")}}"#,
    );
    write(&root, "lib/app.clj", "(ns app)");
    write(
        &root,
        "spec/app_test.clj",
        "(ns app-test (:require [app])) (deftest smoke)",
    );
    assert_eq!(
        discover_project_root(&root.join("lib")).unwrap(),
        root.canonicalize().unwrap()
    );
    let config = || resolve_project_config(&root, &[], &[]).unwrap();
    let cfg = config();
    assert_eq!(cfg.active_paths, ["lib", "spec"]);
    assert!(
        scan_config_graph(&root, &cfg)
            .unwrap()
            .test_namespaces
            .contains("app-test")
    );
    let hash = compute_manifest_hash(&root, &cfg);
    write(&root, "bb.edn", "{}");
    assert_ne!(hash, compute_manifest_hash(&root, &cfg));
    assert_eq!(config().active_paths, ["src", "test"]);
    write(
        &root,
        "project.clj",
        r#"(defproject demo "1" :dependencies [[org.clojure/clojure "1.12.0"]] :source-paths ["lib" "shared"] :test-paths ^:replace ["spec"] :profiles {:dev {:source-paths ["dev"]}})"#,
    );
    assert_eq!(config().active_paths, ["lib", "shared", "spec"]);
    assert!(
        scan_config_graph(&root, &config())
            .unwrap()
            .all_namespaces
            .contains("app")
    );
    let hash = compute_manifest_hash(&root, &config());
    write(&root, "project.clj", r#"(defproject demo "2")"#);
    assert_ne!(hash, compute_manifest_hash(&root, &config()));
    assert_eq!(config().active_paths, ["src", "test"]);
    write(&root, "deps.edn", r#"{:paths ["primary"]}"#);
    assert_eq!(config().active_paths, ["primary"]);
}

#[test]
fn reject_nonliteral_paths_and_invalid_transport() {
    for (file, data) in [
        ("project.clj", "(other x 1)"),
        ("project.clj", "(defproject x 1 :source-paths (get-paths))"),
        ("bb.edn", "{:paths [42]}"),
        ("bb.edn", "[]"),
    ] {
        let dir = tempdir().unwrap();
        write(dir.path(), file, data);
        assert!(resolve_project_config(dir.path(), &[], &[]).is_err());
    }
    let dir = tempdir().unwrap();
    write(dir.path(), "bb.edn", "{}");
    write(dir.path(), ".cljember.edn", "{:transport :udp}");
    assert!(resolve_project_config(dir.path(), &[], &[]).is_err());
}

#[test]
fn suite_impact_is_transitive_and_filters_are_local() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    write(root, "bb.edn", r#"{:paths ["src" "unit-other"]}"#);
    write(root, "src/core.clj", "(ns core)");
    write(root, "src/api.clj", "(ns api (:require [core]))");
    write(
        root,
        "unit/api_test.clj",
        "(ns api-test (:require [api])) (deftest fast) (deftest slow) (deftest disabled) (defn helper [])",
    );
    write(root, "unit/unrelated.clj", "(ns unrelated) (deftest never)");
    write(
        root,
        "unit-other/outside.clj",
        "(ns outside (:require [core])) (deftest outside)",
    );
    write(
        root,
        "integration/system.clj",
        "(ns system (:require [core])) (defspec smoke) (defspec long)",
    );
    write(
        root,
        "tests.edn",
        r#"#kaocha/v1 {:kaocha.filter/skip [api-test/disabled]
        :kaocha/tests [{:id :unit :test-paths ["unit"] :skip [api-test/slow]}
        {:id :also :test-paths ["unit"] :focus [api-test/fast]}
        {:kaocha.testable/id :integration :kaocha/test-paths ["integration"] :kaocha.filter/focus [system/smoke] :skip [api-test]}]}"#,
    );
    let cfg = resolve_project_config(root, &[], &[]).unwrap();
    let g = scan_config_graph(root, &cfg).unwrap();
    let select = |changed: &str| {
        let plan = plan_reload(
            &g.all_namespaces,
            &g.deps,
            &g.test_namespaces,
            &[changed.into()].into(),
        )
        .unwrap();
        cfg.kaocha
            .select(root, &g, &plan.affected_tests, &cfg.def_macros.test_macros)
    };
    let impact = select("core");
    assert_eq!(impact.namespaces, ["api-test", "system"]);
    assert_eq!(impact.suites["unit"], ["api-test/fast".into()].into());
    assert_eq!(impact.suites["also"], impact.suites["unit"]);
    assert_eq!(impact.restricted["api-test"], ["api-test/fast"]);
    assert_eq!(impact.restricted["system"], ["system/smoke"]);
    assert_eq!(select("api-test").namespaces, ["api-test"]);
    assert_eq!(select("unrelated").namespaces, ["unrelated"]);
    assert!(select("outside").suites.is_empty());
}

#[test]
fn unix_describe_and_reconnect() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("repl.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let req = decode_from_reader(&mut BufReader::new(&stream)).unwrap();
            assert_eq!(req.get_str("op"), Some("describe"));
            let mut reply = Vec::new();
            Value::Dict(
                [
                    ("id".into(), Value::str_val(req.get_str("id").unwrap())),
                    ("transport".into(), Value::str_val("unix")),
                ]
                .into(),
            )
            .encode(&mut reply);
            stream.write_all(&reply).unwrap();
        }
    });
    let mut client = NreplClient::connect_unix(&path, Duration::from_secs(2)).unwrap();
    assert_eq!(
        client.describe().unwrap().get_str("transport"),
        Some("unix")
    );
    client.reconnect().unwrap();
    assert!(client.describe().is_ok());
    server.join().unwrap();
}

#[test]
fn live_unix_daemon_runs_only_selected_vars() {
    if std::env::var_os("NIX_BUILD_TOP").is_some()
        || Command::new("clojure").arg("--version").output().is_err()
    {
        return;
    }
    let dir = tempdir().unwrap();
    let root = dir.path();
    let runtime = tempdir().unwrap();
    write(
        root,
        "project.clj",
        r#"(defproject sample "1" :source-paths ["lib"] :test-paths ["spec"])"#,
    );
    write(root, ".cljember.edn", "{:transport :unix :lint false}");
    write(
        root,
        "tests.edn",
        r#"#kaocha/v1 {:tests [{:id :unit :test-paths ["spec"] :skip [sample-test/fails]}]}"#,
    );
    write(root, "lib/sample.clj", "(ns sample) (def x 42)");
    write(
        root,
        "spec/sample_test.clj",
        "(ns sample-test (:require [sample] [clojure.test :refer :all])) (deftest succeeds (is (= sample/x 42))) (deftest fails (is false))",
    );
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cljember"))
            .current_dir(root)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(["--output", "json"])
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&["test", "run-changed", "--paths", "lib/sample.clj"]);
    let warm = run(&["repl", "warm-up", "--wait"]);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let path = report["Session"]["Socket"].as_str().map(Path::new);
    let mode = path
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.permissions().mode() & 0o777);
    let stop = run(&["repl", "stop-session"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(mode, Some(0o600));
    assert_eq!(
        report["AffectedSuites"]["unit"],
        serde_json::json!(["sample-test/succeeds"])
    );
    assert_eq!(report["TotalTests"], 1);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&warm.stdout).unwrap()["Pid"],
        report["Session"]["Pid"]
    );
    assert!(stop.status.success() && !path.unwrap().exists());
}

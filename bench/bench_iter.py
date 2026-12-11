#!/usr/bin/env python3
"""Multi-turn human-feedback iterative revision benchmark runner for clj-agent-bench."""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import uuid
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

import bench

BENCH_ROOT = Path(__file__).resolve().parent
RESULTS_DIR = BENCH_ROOT / "results"


def build_turn1_prompt(scenario: dict[str, Any], arm: str, harness_name: str) -> str:
    test_cmd_str = " ".join(scenario["test_cmd"])
    base = (
        f"You are working in a Clojure repository (`{scenario['repo']}`).\n"
        f"Solve the following task by editing the repository source files cleanly.\n\n"
        f"## Task\n{scenario['turns'][0]['prompt']}\n\n"
        f"## Verification\n"
        f"The repository's focused test command is:\n"
        f"```sh\n{test_cmd_str}\n```\n"
        f"Verify your implementation thoroughly before finishing. "
        f"Do not modify git history. Leave your solution applied in the working tree.\n"
    )
    # Applied symmetrically to every arm so no arm is nudged toward the slow full suite.
    base += (
        "Once the focused/changed tests pass and you have verified all edge cases, "
        "do not run the slow full suite.\n"
    )
    if arm == "harness":
        base += (
            f"\n## Available Tooling (`{harness_name}`)\n"
            f"`{harness_name}` is installed on PATH and manages a warm project nREPL (already preloading in the background). Use these 3 commands instead of rg/cat/sed/grep -n over .clj files and cold `clojure`/`java` JVM runs:\n"
            f"1. Explore (no JVM): `{harness_name} code slice --query \"<terms>\" --output text` (call graph, `:kw` flow, line-numbered windowed defs & tests; for large files (>300 lines) or cross-file search; `--symbols 'ns/fn'` (single quotes) for a full body, `--ns <ns>` for a namespace; native `Read` is fine for small files)\n"
            f"2. Eval (warm REPL): `{harness_name} repl eval-code --code '<expr>' --output table` (auto-reloads changed namespaces in topological order first; do NOT write `:reload` / `:reload-all`)\n"
            f"3. Verify (warm nREPL): `{harness_name} test run-changed --output table` (default after every edit: topological reload + affected tests + clj-kondo) | `{harness_name} test run-namespaces --namespaces <ns> [--vars <ns/test>] --output table` (specific tests)\n"
            f"Edit `.clj`/`.cljc` files with native `Edit`/`Write` (delimiters are checked automatically after every edit).\n"
            f"Once `{harness_name} test run-changed` or `{harness_name} test run-namespaces` reports `STATUS: OK`, finish immediately without running redundant cold `clojure` commands.\n"
        )
    return base


def cleanup_claude_session_file(session_id: str) -> None:
    claude_projects = Path.home() / ".claude" / "projects"
    if not claude_projects.is_dir():
        return
    for p in claude_projects.rglob(f"{session_id}*"):
        try:
            if p.is_dir():
                shutil.rmtree(p, ignore_errors=True)
            else:
                p.unlink(missing_ok=True)
        except OSError:
            pass


def run_iterative(args: argparse.Namespace) -> None:
    scenario_dir = BENCH_ROOT / "tasks" / args.scenario
    scenario = json.loads((scenario_dir / "scenario.json").read_text())
    eval_test_src = (scenario_dir / "eval_final_test.clj").read_text()

    clj_bin_dir = bench.resolve_clojure_bin_dir()
    base_env = bench.build_base_env(clj_bin_dir)
    mirror = bench.ensure_repo_mirror(scenario["repo"], [scenario["base_commit"]])

    run_id = args.run_id or f"{datetime.now().strftime('%Y%m%d-%H%M%S')}-iter-{args.arm}"
    run_dir = RESULTS_DIR / run_id
    run_dir.mkdir(parents=True, exist_ok=True)

    harness_name = Path(args.harness_bin).name if args.harness_bin else "cljember"
    bb_bin = bench.detect_babashka_bin()
    java_bin = shutil.which("java")

    manifest = {
        "run_id": run_id,
        "created_at": datetime.now(timezone.utc).isoformat(),
        "scenario": scenario["id"],
        "arm": args.arm,
        "model": args.model,
        "repetitions": args.repetitions,
        "jobs": args.jobs,
        "timeout_per_turn_s": args.timeout,
        "num_human_turns": len(scenario["turns"]),
    }
    (run_dir / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")

    print_lock = threading.Lock()

    def run_trial(trial: int) -> dict[str, Any]:
        t_dir = run_dir / f"trial_{trial}"
        t_dir.mkdir(parents=True, exist_ok=True)
        session_id = str(uuid.uuid4())
        with print_lock:
            print(f"[iter:{args.arm}] {scenario['id']}#t{trial} (4 human turns)...", file=sys.stderr)

        with tempfile.TemporaryDirectory(prefix=f"cljbench-iter-{args.arm}-t{trial}-") as tmp:
            tmp_path = Path(tmp)
            ws = tmp_path / "repo"
            run_env = base_env.copy()
            try:
                bench.materialize_clean_workspace(mirror, scenario["base_commit"], ws)

                shim_dir = tmp_path / "shims"
                real_bins: dict[str, str] = {
                    "clojure": str(Path(clj_bin_dir) / "clojure"),
                    "clj": str(Path(clj_bin_dir) / "clj"),
                }
                if java_bin:
                    real_bins["java"] = java_bin
                if bb_bin:
                    real_bins["bb"] = bb_bin
                if args.arm == "harness" and args.harness_bin and os.path.exists(args.harness_bin):
                    real_bins[harness_name] = args.harness_bin
                bench.create_telemetry_shims(shim_dir, real_bins)

                run_env["PATH"] = f"{shim_dir}:{run_env['PATH']}"
                run_env["XDG_RUNTIME_DIR"] = str(tmp_path / "runtime")
                (tmp_path / "runtime").mkdir(parents=True, exist_ok=True)

                mcp_cfg_path = tmp_path / "mcp.json"
                mcp_cfg_path.write_text(json.dumps({"mcpServers": {}}, indent=2))

                settings_path: Path | None = None
                if args.arm == "harness" and args.warmup_hook:
                    settings_path = tmp_path / "harness_settings.json"
                    settings_path.write_text(
                        json.dumps(
                            {
                                "hooks": {
                                    "SessionStart": [
                                        {
                                            "hooks": [
                                                {
                                                    "type": "command",
                                                    "command": f"{harness_name} repl warm-up --context",
                                                }
                                            ]
                                        }
                                    ],
                                    "PreToolUse": [
                                        {
                                            "matcher": "Bash",
                                            "hooks": [
                                                {
                                                    "type": "command",
                                                    "command": f"{harness_name} agent hook-pre-bash",
                                                }
                                            ],
                                        }
                                    ],
                                    "PostToolUse": [
                                        {
                                            "matcher": "Write|Edit|Bash",
                                            "hooks": [
                                                {
                                                    "type": "command",
                                                    "command": f"{harness_name} agent hook-post-edit",
                                                }
                                            ],
                                        }
                                    ],
                                }
                            },
                            indent=2,
                        )
                    )

                allowed_hooks = (
                    {"SessionStart", "PreToolUse", "PostToolUse"}
                    if (args.arm == "harness" and args.warmup_hook)
                    else None
                )

                turn_records: list[dict[str, Any]] = []
                any_timeout = False

                for turn_spec in scenario["turns"]:
                    tnum = turn_spec["turn"]
                    trace_log = t_dir / f"turn_{tnum}_cmd_events.jsonl"
                    trace_log.write_text("")
                    run_env["CLJ_BENCH_TRACE_LOG"] = str(trace_log)

                    prompt = (
                        build_turn1_prompt(scenario, args.arm, harness_name)
                        if tnum == 1
                        else turn_spec["prompt"]
                    )
                    (t_dir / f"turn_{tnum}_prompt.txt").write_text(prompt)
                    stream_path = t_dir / f"turn_{tnum}_stream.jsonl"
                    stderr_path = t_dir / f"turn_{tnum}_stderr.log"

                    cmd = [
                        "claude",
                        "-p",
                        "--setting-sources", "",
                        "--disable-slash-commands",
                        "--output-format", "stream-json",
                        "--verbose",
                        "--permission-mode", "bypassPermissions",
                        "--mcp-config", str(mcp_cfg_path),
                        "--strict-mcp-config",
                        "--model", args.model,
                    ]
                    if tnum == 1:
                        cmd += ["--session-id", session_id]
                    else:
                        cmd += ["--resume", session_id]
                    if settings_path is not None:
                        cmd += ["--settings", str(settings_path)]
                    cmd.append(prompt)

                    t0 = bench.now_ms()
                    timed_out = False
                    rc = -1
                    try:
                        with open(stream_path, "w") as fout, open(stderr_path, "w") as ferr:
                            proc = subprocess.run(
                                cmd,
                                cwd=ws,
                                env=run_env,
                                stdout=fout,
                                stderr=ferr,
                                timeout=args.timeout,
                            )
                            rc = proc.returncode
                    except subprocess.TimeoutExpired:
                        timed_out = True
                        any_timeout = True
                    wall_ms = bench.now_ms() - t0

                    parsed_agent = bench.parse_claude_stream(stream_path, allowed_hooks)
                    parsed_trace = bench.parse_cmd_trace(trace_log, harness_name)
                    exec_ms = parsed_trace["blocking_jvm_wait_ms"] + parsed_trace["harness_cli_wait_ms"]
                    llm_ms = max(0, wall_ms - exec_ms)

                    rec = {
                        "turn": tnum,
                        "label": turn_spec["label"],
                        "wall_time_ms": wall_ms,
                        "exec_ms": exec_ms,
                        "llm_ms": llm_ms,
                        "timed_out": timed_out,
                        "exit_code": rc,
                        "num_turns": parsed_agent["num_turns"],
                        "tool_calls_total": parsed_agent["tool_calls_total"],
                        "paren_error_count": parsed_agent["paren_error_count"],
                        "host_hooks_fired": parsed_agent["host_hooks_fired"],
                        "tokens": parsed_agent["tokens"],
                        "foreground_jvm_starts": parsed_trace["foreground_jvm_starts"],
                        "background_jvm_starts": parsed_trace["background_jvm_starts"],
                        "blocking_jvm_wait_ms": parsed_trace["blocking_jvm_wait_ms"],
                        "harness_cli_wait_ms": parsed_trace["harness_cli_wait_ms"],
                        "harness_cli_calls": parsed_trace["harness_cli_calls"],
                    }
                    turn_records.append(rec)
                    with print_lock:
                        print(
                            f"  [{args.arm}#t{trial} T{tnum}] wall={wall_ms/1000:.1f}s "
                            f"(exec={exec_ms/1000:.1f}s llm={llm_ms/1000:.1f}s) | "
                            f"fg_jvm={rec['foreground_jvm_starts']} bg_jvm={rec['background_jvm_starts']} | "
                            f"turns={rec['num_turns']} hooks={rec['host_hooks_fired']} "
                            f"cost=${(rec['tokens'].get('total_cost_usd') or 0):.3f}",
                            file=sys.stderr,
                        )
                    if timed_out:
                        break

                # Final evaluation: drop hidden eval_final_test.clj and run focused + full suite
                eval_file = ws / scenario["eval_test_path"]
                eval_file.parent.mkdir(parents=True, exist_ok=True)
                eval_file.write_text(eval_test_src)
                eval_cmd = [
                    "clojure", "-M:test", "-m", "kaocha.runner",
                    "--focus", scenario["eval_test_ns"],
                ]
                eval_rc, eval_ms, eval_out = bench.run_test_cmd(ws, eval_cmd, base_env, timeout_s=300)
                full_rc = -1
                if eval_rc == 0:
                    full_rc, _, full_out = bench.run_test_cmd(ws, scenario["full_test_cmd"], base_env, timeout_s=300)
                    eval_out += "\n=== FULL SUITE ===\n" + full_out
                (t_dir / "eval_output.txt").write_text(eval_out)

                resolved = (not any_timeout) and (eval_rc == 0) and (full_rc == 0)
                total_wall_ms = sum(r["wall_time_ms"] for r in turn_records)
                total_exec_ms = sum(r["exec_ms"] for r in turn_records)
                total_llm_ms = sum(r["llm_ms"] for r in turn_records)
                followup_wall_ms = sum(r["wall_time_ms"] for r in turn_records if r["turn"] >= 2)
                followup_exec_ms = sum(r["exec_ms"] for r in turn_records if r["turn"] >= 2)
                followup_llm_ms = sum(r["llm_ms"] for r in turn_records if r["turn"] >= 2)
                total_cost = sum((r["tokens"].get("total_cost_usd") or 0.0) for r in turn_records)
                total_fg = sum(r["foreground_jvm_starts"] for r in turn_records)
                total_bg = sum(r["background_jvm_starts"] for r in turn_records)

                trial_summary = {
                    "trial": trial,
                    "arm": args.arm,
                    "scenario": scenario["id"],
                    "resolved": resolved,
                    "eval_rc": eval_rc,
                    "full_rc": full_rc,
                    "total_wall_ms": total_wall_ms,
                    "total_exec_ms": total_exec_ms,
                    "total_llm_ms": total_llm_ms,
                    "followup_wall_ms": followup_wall_ms,
                    "followup_exec_ms": followup_exec_ms,
                    "followup_llm_ms": followup_llm_ms,
                    "total_fg_jvms": total_fg,
                    "total_bg_jvms": total_bg,
                    "total_cost_usd": total_cost,
                    "total_output_tokens": sum((r["tokens"].get("output_tokens") or 0) for r in turn_records),
                    "total_agent_turns": sum(r["num_turns"] for r in turn_records),
                    "total_paren_errors": sum(r["paren_error_count"] for r in turn_records),
                    "host_hooks_fired": sum(r["host_hooks_fired"] for r in turn_records),
                    "turns": turn_records,
                }
                (t_dir / "metrics.json").write_text(json.dumps(trial_summary, indent=2) + "\n")
                with print_lock:
                    status = "RESOLVED" if resolved else f"FAILED(eval={eval_rc},full={full_rc})"
                    print(
                        f"==> [{args.arm}#t{trial}] {status} | total={total_wall_ms/1000:.1f}s "
                        f"(exec={total_exec_ms/1000:.1f}s llm={total_llm_ms/1000:.1f}s) | "
                        f"T2-T4={followup_wall_ms/1000:.1f}s (exec={followup_exec_ms/1000:.1f}s) | "
                        f"fg_jvm={total_fg} bg_jvm={total_bg} cost=${total_cost:.3f}",
                        file=sys.stderr,
                    )
                return trial_summary
            finally:
                bench.cleanup_workspace_daemons(tmp_path, ws, args.arm, args.harness_bin, run_env)
                cleanup_claude_session_file(session_id)

    results: list[dict[str, Any]] = []
    if args.jobs <= 1:
        for t in range(1, args.repetitions + 1):
            results.append(run_trial(t))
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as ex:
            futs = [ex.submit(run_trial, t) for t in range(1, args.repetitions + 1)]
            for f in concurrent.futures.as_completed(futs):
                results.append(f.result())
        results.sort(key=lambda r: r["trial"])

    summary = {"manifest": manifest, "results": results}
    (run_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"Run complete: {run_dir}")


def main() -> None:
    p = argparse.ArgumentParser(description="Multi-turn human-feedback iterative Clojure benchmark")
    p.add_argument("--scenario", default="iter-malli-validate")
    p.add_argument("--arm", choices=["bare", "harness"], required=True)
    p.add_argument("--model", default="sonnet")
    p.add_argument("--repetitions", type=int, default=3)
    p.add_argument("--jobs", type=int, default=2)
    p.add_argument("--timeout", type=int, default=240)
    p.add_argument("--harness-bin", default=None)
    p.add_argument("--warmup-hook", action="store_true")
    p.add_argument("--run-id", default=None)
    args = p.parse_args()
    run_iterative(args)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""
clj-agent-bench: Reproducible Clojure coding-agent benchmark harness.

Compares identical Clojure OSS tasks across arms:
  - bare              : plain CLI coding agent (cold `clojure -M:test` etc.)
  - clojure-mcp       : pinned bhauman/clojure-mcp (:repl + :fallback-nrepl)
  - clojure-mcp-light : bhauman/clojure-mcp-light (clj-nrepl-eval + clj-paren-repair)
  - harness           : single-binary Clojure agent harness CLI (+ optional hook)
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import stat
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

BENCH_ROOT = Path(__file__).resolve().parent
TASKS_DIR = BENCH_ROOT / "tasks"
CACHE_DIR = BENCH_ROOT / ".cache"
REPOS_CACHE_DIR = CACHE_DIR / "repos"
RESULTS_DIR = BENCH_ROOT / "results"

PINNED_CLOJURE_MCP_SHA = "b74ffa7100aa2562cfff38b34a1fed5ad563a11b"
DEFAULT_CLOJURE_MCP_CMD = [
    "clojure",
    "-Srepro",
    "-Sdeps",
    (
        '{:aliases {:__mcp {:replace-deps {io.github.bhauman/clojure-mcp '
        '{:git/url "https://github.com/bhauman/clojure-mcp" '
        f':git/sha "{PINNED_CLOJURE_MCP_SHA}"}}}} '
        ':replace-paths [] :exec-fn clojure-mcp.main/start}}}}'
    ),
    "-X:__mcp",
    ":config-profile",
    ":repl",
    ":fallback-nrepl",
    "true",
]

PAREN_ERROR_RE = re.compile(
    r"(EOF while reading|Unmatched delimiter|Unexpected EOF|Mismatched delimiter|Syntax error reading source)",
    re.IGNORECASE,
)


def now_ms() -> int:
    return int(time.time() * 1000)


def load_tasks(task_ids: list[str] | None = None) -> list[dict[str, Any]]:
    tasks = []
    for tdir in sorted(TASKS_DIR.iterdir()):
        tjson = tdir / "task.json"
        if not tjson.is_file():
            continue
        data = json.loads(tjson.read_text())
        data["_dir"] = str(tdir)
        data["_eval_test_patch"] = str(tdir / "eval_test.patch")
        data["_gold_patch"] = str(tdir / "gold.patch")
        if task_ids is None or data["id"] in task_ids:
            tasks.append(data)
    if task_ids:
        found = {t["id"] for t in tasks}
        missing = [tid for tid in task_ids if tid not in found]
        if missing:
            raise SystemExit(f"Unknown task id(s): {', '.join(missing)}")
    return tasks


def resolve_clojure_bin_dir() -> str:
    """Resolve directory containing `clojure`/`clj`, using nix store fallback if not in PATH."""
    found = shutil.which("clojure")
    if found:
        return str(Path(found).parent)
    cache_file = CACHE_DIR / "clojure_bin_dir.txt"
    if cache_file.is_file():
        cached = cache_file.read_text().strip()
        if cached and (Path(cached) / "clojure").exists():
            return cached
    if not shutil.which("nix"):
        raise SystemExit("`clojure` not found in PATH and `nix` is unavailable.")
    print("[setup] Resolving nixpkgs#clojure via nix build...", file=sys.stderr)
    out = subprocess.check_output(
        ["nix", "build", "--no-link", "--print-out-paths", "nixpkgs#clojure"],
        text=True,
    ).strip().splitlines()[0]
    bin_dir = str(Path(out) / "bin")
    CACHE_DIR.mkdir(parents=True, exist_ok=True)
    cache_file.write_text(bin_dir + "\n")
    return bin_dir


def detect_babashka_bin() -> str | None:
    """Return path to `bb` only if it is actually Babashka (not an unrelated `bb` CLI)."""
    cand = shutil.which("bb")
    if not cand:
        return None
    try:
        out = subprocess.check_output([cand, "--version"], stderr=subprocess.STDOUT, text=True, timeout=5)
        if "babashka" in out.lower():
            return cand
    except Exception:
        pass
    return None


def ensure_repo_mirror(repo: str, required_commits: list[str]) -> Path:
    REPOS_CACHE_DIR.mkdir(parents=True, exist_ok=True)
    mirror = REPOS_CACHE_DIR / (repo.replace("/", "__") + ".git")
    url = f"https://github.com/{repo}.git"
    if not mirror.exists():
        print(f"[setup] Cloning mirror {repo}...", file=sys.stderr)
        subprocess.run(["git", "clone", "--mirror", url, str(mirror)], check=True)
    missing = []
    for sha in required_commits:
        r = subprocess.run(
            ["git", "--git-dir", str(mirror), "cat-file", "-e", f"{sha}^{{commit}}"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        if r.returncode != 0:
            missing.append(sha)
    if missing:
        print(f"[setup] Fetching updates for {repo}...", file=sys.stderr)
        subprocess.run(["git", "--git-dir", str(mirror), "fetch", "--all"], check=True)
    return mirror


def materialize_clean_workspace(mirror: Path, base_commit: str, dest: Path) -> None:
    """
    Export exact tree of `base_commit` into `dest` as a fresh single-commit git repo.
    Guarantees zero future git history leakage (anti-contamination).
    """
    dest.mkdir(parents=True, exist_ok=True)
    archive_proc = subprocess.Popen(
        ["git", "--git-dir", str(mirror), "archive", base_commit],
        stdout=subprocess.PIPE,
    )
    subprocess.run(["tar", "-x", "-C", str(dest)], stdin=archive_proc.stdout, check=True)
    archive_proc.wait()
    if archive_proc.returncode != 0:
        raise RuntimeError(f"git archive failed for {mirror} @ {base_commit}")
    subprocess.run(["git", "init", "-q", "-b", "master"], cwd=dest, check=True)
    subprocess.run(["git", "config", "user.name", "bench"], cwd=dest, check=True)
    subprocess.run(["git", "config", "user.email", "bench@example.com"], cwd=dest, check=True)
    subprocess.run(["git", "add", "-A"], cwd=dest, check=True)
    subprocess.run(["git", "commit", "-q", "--no-verify", "-m", "Base snapshot"], cwd=dest, check=True)


def apply_patch(workspace: Path, patch_path: Path) -> None:
    subprocess.run(
        ["git", "apply", "--whitespace=nowarn", str(patch_path)],
        cwd=workspace,
        check=True,
    )


def create_telemetry_shims(
    shim_dir: Path,
    real_bins: dict[str, str],
) -> None:
    """
    Install transparent PATH shims that record start/exit timing, pid/ppid, and argv
    for clojure/clj/java/bb(babashka)/nrepl/harness invocations into CLJ_BENCH_TRACE_LOG.
    """
    shim_dir.mkdir(parents=True, exist_ok=True)
    for name, real_path in real_bins.items():
        if not real_path or not os.path.exists(real_path):
            continue
        shim = shim_dir / name
        script = f"""#!/usr/bin/env python3
import json, os, subprocess, sys, time
trace = os.environ.get("CLJ_BENCH_TRACE_LOG")
t0 = int(time.time() * 1000)
rec = {{
    "event": "start",
    "ts_ms": t0,
    "cmd": {name!r},
    "pid": os.getpid(),
    "ppid": os.getppid(),
    "cwd": os.getcwd(),
    "args": sys.argv[1:],
}}
if trace:
    with open(trace, "a") as f:
        f.write(json.dumps(rec) + "\\n")
rc = subprocess.call([{real_path!r}] + sys.argv[1:])
t1 = int(time.time() * 1000)
rec2 = {{
    "event": "exit",
    "ts_ms": t1,
    "cmd": {name!r},
    "pid": os.getpid(),
    "ppid": os.getppid(),
    "duration_ms": t1 - t0,
    "exit_code": rc,
    "args": sys.argv[1:],
}}
if trace:
    with open(trace, "a") as f:
        f.write(json.dumps(rec2) + "\\n")
sys.exit(rc)
"""
        shim.write_text(script)
        shim.chmod(shim.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def build_base_env(clj_bin_dir: str) -> dict[str, str]:
    env = os.environ.copy()
    env["PATH"] = f"{clj_bin_dir}:{env.get('PATH', '')}"
    return env


def run_test_cmd(
    workspace: Path,
    cmd: list[str],
    env: dict[str, str],
    timeout_s: int = 300,
) -> tuple[int, int, str]:
    t0 = now_ms()
    proc = subprocess.run(
        cmd,
        cwd=workspace,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=timeout_s,
    )
    dt = now_ms() - t0
    return proc.returncode, dt, proc.stdout


def cmd_setup(args: argparse.Namespace) -> None:
    tasks = load_tasks(args.tasks.split(",") if args.tasks else None)
    clj_bin_dir = resolve_clojure_bin_dir()
    print(f"[setup] clojure bin dir: {clj_bin_dir}")
    by_repo: dict[str, list[str]] = {}
    for t in tasks:
        by_repo.setdefault(t["repo"], []).append(t["base_commit"])
    for repo, shas in by_repo.items():
        mirror = ensure_repo_mirror(repo, shas)
        print(f"[setup] ready: {repo} -> {mirror}")


def cmd_validate(args: argparse.Namespace) -> None:
    tasks = load_tasks(args.tasks.split(",") if args.tasks else None)
    clj_bin_dir = resolve_clojure_bin_dir()
    env = build_base_env(clj_bin_dir)

    by_repo: dict[str, list[str]] = {}
    for t in tasks:
        by_repo.setdefault(t["repo"], []).append(t["base_commit"])
    mirrors = {repo: ensure_repo_mirror(repo, shas) for repo, shas in by_repo.items()}

    results = []
    all_ok = True
    for t in tasks:
        tid = t["id"]
        print(f"[validate] {tid} ({t['repo']})...", file=sys.stderr)
        with tempfile.TemporaryDirectory(prefix=f"cljbench-val-{tid}-") as tmp:
            ws = Path(tmp) / "repo"
            materialize_clean_workspace(mirrors[t["repo"]], t["base_commit"], ws)
            apply_patch(ws, Path(t["_eval_test_patch"]))

            # 1. Base must FAIL with hidden eval test patch
            base_rc, base_ms, base_out = run_test_cmd(ws, t["test_cmd"], env, timeout_s=args.timeout)

            # 2. Gold must PASS with hidden eval test patch
            apply_patch(ws, Path(t["_gold_patch"]))
            gold_rc, gold_ms, gold_out = run_test_cmd(ws, t["test_cmd"], env, timeout_s=args.timeout)

            full_ms = None
            full_rc = None
            full_out = ""
            if args.measure_full_suite:
                if t["full_test_cmd"] == t["test_cmd"]:
                    full_rc, full_ms = gold_rc, gold_ms
                else:
                    full_rc, full_ms, full_out = run_test_cmd(ws, t["full_test_cmd"], env, timeout_s=args.timeout)

            ok = (base_rc != 0) and (gold_rc == 0) and (full_rc in (None, 0))
            if not ok:
                all_ok = False
                print(f"  [FAIL] base_rc={base_rc} gold_rc={gold_rc} full_rc={full_rc}", file=sys.stderr)
                if base_rc == 0:
                    print("  Base unexpectedly PASSED:\n" + base_out[-800:], file=sys.stderr)
                if gold_rc != 0:
                    print("  Gold FAILED:\n" + gold_out[-1200:], file=sys.stderr)
                if full_rc not in (None, 0):
                    print("  Full suite FAILED:\n" + full_out[-1200:], file=sys.stderr)
            else:
                print(
                    f"  [OK] base_fail({base_rc}) in {base_ms/1000:.2f}s | gold_pass(0) in {gold_ms/1000:.2f}s"
                    + (f" | full_suite({full_rc}) in {full_ms/1000:.2f}s" if full_ms is not None else ""),
                    file=sys.stderr,
                )

            results.append(
                {
                    "id": tid,
                    "repo": t["repo"],
                    "scale": t["scale"],
                    "category": t["category"],
                    "base_exit_code": base_rc,
                    "base_duration_ms": base_ms,
                    "gold_exit_code": gold_rc,
                    "gold_duration_ms": gold_ms,
                    "full_suite_exit_code": full_rc,
                    "full_suite_duration_ms": full_ms,
                    "valid": ok,
                }
            )

    out_path = BENCH_ROOT / "validation_report.json"
    out_path.write_text(json.dumps({"validated_at": datetime.now(timezone.utc).isoformat(), "tasks": results}, indent=2) + "\n")

    print("\n| Task | Repo | Scale | Category | Base Fail | Gold Pass | Full Suite | Focused Cold (s) | Full Suite Cold (s) |")
    print("|---|---|---|---|---|---|---|---:|---:|")
    for r in results:
        full_str = f"{r['full_suite_duration_ms']/1000:.2f}" if r["full_suite_duration_ms"] is not None else "-"
        full_ok = "-" if r["full_suite_exit_code"] is None else ("PASS" if r["full_suite_exit_code"] == 0 else f"FAIL (rc={r['full_suite_exit_code']})")
        print(
            f"| `{r['id']}` | `{r['repo']}` | {r['scale']} | {r['category']} | "
            f"{'PASS (rc=' + str(r['base_exit_code']) + ')' if r['base_exit_code'] != 0 else 'FAIL (rc=0)'} | "
            f"{'PASS' if r['gold_exit_code'] == 0 else 'FAIL (rc=' + str(r['gold_exit_code']) + ')'} | "
            f"{full_ok} | "
            f"{r['gold_duration_ms']/1000:.2f} | {full_str} |"
        )
    print(f"\nSaved validation report to {out_path}")
    if not all_ok:
        sys.exit(1)


def build_agent_prompt(task: dict[str, Any], arm: str, harness_name: str, prompt_hint: str = "full") -> str:
    test_cmd_str = " ".join(task["full_test_cmd"] if prompt_hint == "full" else task["test_cmd"])
    base = (
        f"You are working in a Clojure repository (`{task['repo']}`).\n"
        f"Solve the following task by editing the repository source files cleanly.\n\n"
        f"## Task\n{task['prompt']}\n\n"
        f"## Verification\n"
        f"The repository's test command is:\n"
        f"```sh\n{test_cmd_str}\n```\n"
        f"Verify your fix thoroughly against every requirement and edge case before finishing. "
        f"Do not modify git history. Leave your solution applied in the working tree.\n"
    )
    if prompt_hint == "focused":
        # Applied symmetrically to every arm so no arm is nudged toward the slow full suite.
        base += (
            "Once the focused/changed tests pass and you have verified all edge cases, "
            "do not run the slow full suite.\n"
        )
    if arm == "clojure-mcp":
        base += (
            "\n## Available Tooling (`clojure-mcp`)\n"
            "`clojure-mcp` is connected via MCP (`clojure_eval`, `list_nrepl_ports`, `paren_repair`). "
            "Use `clojure_eval` to probe edge cases, reload edited namespaces (`:reload`), and run affected `clojure.test/run-tests` in the live nREPL; "
            "once affected tests pass in the live REPL, you do not need to re-run cold `clojure` test commands.\n"
        )
    elif arm == "clojure-mcp-light":
        base += (
            "\n## Available Tooling (`clojure-mcp-light`)\n"
            "`clj-nrepl-eval` (and `clj-paren-repair`) are installed on PATH.\n"
            "- Discover existing nREPL servers: `clj-nrepl-eval --discover-ports`\n"
            "- If no nREPL is running, you may start one in the background (e.g. `clojure -Sdeps '{:deps {nrepl/nrepl {:mvn/version \"1.3.1\"}}}' -M:test -m nrepl.cmdline --port 0`) and note its port.\n"
            "- Evaluate code on a running nREPL: `clj-nrepl-eval -p <PORT> '<expr>'` (use `:reload` when requiring edited namespaces); "
            "once affected tests pass in the live REPL, you do not need to re-run cold `clojure` test commands.\n"
        )
    elif arm == "harness":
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


def parse_claude_stream(stream_path: Path, allowed_hook_events: set[str] | None = None) -> dict[str, Any]:
    """Parse `claude -p --output-format stream-json --verbose` JSONL output."""
    tokens = {
        "input_tokens": 0,
        "output_tokens": 0,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "first_turn_input_tokens": None,
        "total_cost_usd": None,
    }
    tool_calls_by_name: dict[str, int] = {}
    failed_tool_calls = 0
    paren_errors = 0
    num_turns = 0
    mcp_eval_calls = 0
    host_hooks_fired = 0
    mcp_servers_registered: list[Any] = []

    if not stream_path.is_file():
        return {
            "tokens": tokens,
            "num_turns": 0,
            "tool_calls_total": 0,
            "tool_calls_by_name": {},
            "failed_tool_calls": 0,
            "paren_error_count": 0,
            "mcp_eval_calls": 0,
            "host_hooks_fired": 0,
            "mcp_servers_registered": [],
        }

    for line in stream_path.read_text(errors="replace").splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        etype = ev.get("type")
        if etype == "system":
            st = ev.get("subtype")
            if st == "hook_started":
                he = str(ev.get("hook_event") or "")
                if not (allowed_hook_events and he in allowed_hook_events) and "warm-up" not in json.dumps(ev):
                    host_hooks_fired += 1
            elif st == "init":
                mcp_servers_registered = ev.get("mcp_servers") or []
        elif etype == "assistant":
            msg = ev.get("message") or {}
            usage = msg.get("usage") or {}
            inp = int(usage.get("input_tokens") or 0)
            cc = int(usage.get("cache_creation_input_tokens") or 0)
            cr = int(usage.get("cache_read_input_tokens") or 0)
            if tokens["first_turn_input_tokens"] is None and (inp + cc + cr) > 0:
                tokens["first_turn_input_tokens"] = inp + cc + cr
            for block in msg.get("content") or []:
                if isinstance(block, dict) and block.get("type") == "tool_use":
                    tname = str(block.get("name") or "unknown")
                    tool_calls_by_name[tname] = tool_calls_by_name.get(tname, 0) + 1
                    if "eval" in tname.lower() and tname.startswith("mcp__"):
                        mcp_eval_calls += 1
        elif etype == "user":
            msg = ev.get("message") or {}
            for block in msg.get("content") or []:
                if isinstance(block, dict) and block.get("type") == "tool_result":
                    if block.get("is_error"):
                        failed_tool_calls += 1
                    content = block.get("content")
                    text = content if isinstance(content, str) else json.dumps(content, ensure_ascii=False)
                    if PAREN_ERROR_RE.search(text):
                        paren_errors += 1
        elif etype == "result":
            num_turns = int(ev.get("num_turns") or num_turns)
            if ev.get("total_cost_usd") is not None:
                tokens["total_cost_usd"] = float(ev["total_cost_usd"])
            usage = ev.get("usage") or {}
            if usage:
                tokens["input_tokens"] = int(usage.get("input_tokens") or 0)
                tokens["output_tokens"] = int(usage.get("output_tokens") or 0)
                tokens["cache_creation_input_tokens"] = int(usage.get("cache_creation_input_tokens") or 0)
                tokens["cache_read_input_tokens"] = int(usage.get("cache_read_input_tokens") or 0)

    return {
        "tokens": tokens,
        "num_turns": num_turns,
        "tool_calls_total": sum(tool_calls_by_name.values()),
        "tool_calls_by_name": tool_calls_by_name,
        "failed_tool_calls": failed_tool_calls,
        "paren_error_count": paren_errors,
        "mcp_eval_calls": mcp_eval_calls,
        "host_hooks_fired": host_hooks_fired,
        "mcp_servers_registered": mcp_servers_registered,
    }


def parse_codex_stream(stream_path: Path) -> dict[str, Any]:
    """Parse `codex exec --json` JSONL output."""
    tokens = {
        "input_tokens": 0,
        "output_tokens": 0,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "first_turn_input_tokens": None,
        "total_cost_usd": None,
    }
    tool_calls_by_name: dict[str, int] = {}
    failed_tool_calls = 0
    paren_errors = 0
    num_turns = 0
    mcp_eval_calls = 0

    if not stream_path.is_file():
        return {
            "tokens": tokens,
            "num_turns": 0,
            "tool_calls_total": 0,
            "tool_calls_by_name": {},
            "failed_tool_calls": 0,
            "paren_error_count": 0,
            "mcp_eval_calls": 0,
            "host_hooks_fired": 0,
            "mcp_servers_registered": [],
        }

    for line in stream_path.read_text(errors="replace").splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        etype = ev.get("type", "")
        if etype == "turn.completed":
            num_turns += 1
            usage = ev.get("usage") or {}
            inp = int(usage.get("input_tokens") or 0)
            cached = int(usage.get("cached_input_tokens") or 0)
            out = int(usage.get("output_tokens") or 0)
            if tokens["first_turn_input_tokens"] is None and inp > 0:
                tokens["first_turn_input_tokens"] = inp
            tokens["input_tokens"] += inp
            tokens["cache_read_input_tokens"] += cached
            tokens["output_tokens"] += out
        elif etype == "item.completed":
            item = ev.get("item") or {}
            itype = item.get("type", "")
            if itype in ("command_execution", "mcp_tool_call"):
                tname = item.get("tool") or itype
                tool_calls_by_name[tname] = tool_calls_by_name.get(tname, 0) + 1
                if item.get("exit_code", 0) not in (0, None):
                    failed_tool_calls += 1
                out_text = str(item.get("aggregated_output") or item.get("result") or "")
                if PAREN_ERROR_RE.search(out_text):
                    paren_errors += 1
                if itype == "mcp_tool_call" and "eval" in str(tname).lower():
                    mcp_eval_calls += 1

    return {
        "tokens": tokens,
        "num_turns": num_turns,
        "tool_calls_total": sum(tool_calls_by_name.values()),
        "tool_calls_by_name": tool_calls_by_name,
        "failed_tool_calls": failed_tool_calls,
        "paren_error_count": paren_errors,
        "mcp_eval_calls": mcp_eval_calls,
        "host_hooks_fired": 0,
        "mcp_servers_registered": [],
    }


def _is_long_lived_jvm(args: list[str]) -> bool:
    joined = " ".join(args)
    return (
        "clojure-mcp.main/start" in joined
        or ":__mcp" in joined
        or "nrepl.cmdline" in joined
        or "nrepl.server/start-server" in joined
        or ":__cljember_nrepl" in joined
        or "-Tmcp" in joined
    )


def parse_cmd_trace(trace_path: Path, harness_name: str) -> dict[str, Any]:
    """
    Separate foreground blocking JVM wait time from long-lived MCP/nREPL daemon lifetimes
    and from harness/nrepl CLI blocking wait time (which includes 1st-call daemon startup).
    """
    fg_jvm_starts = 0
    bg_jvm_starts = 0
    blocking_jvm_wait_ms = 0
    daemon_lifetime_ms = 0
    harness_cli_calls = 0
    harness_cli_wait_ms = 0
    cmds: dict[str, int] = {}

    if not trace_path.is_file():
        return {
            "jvm_cold_starts": 0,
            "foreground_jvm_starts": 0,
            "background_jvm_starts": 0,
            "blocking_jvm_wait_ms": 0,
            "daemon_lifetime_ms": 0,
            "harness_cli_calls": 0,
            "harness_cli_wait_ms": 0,
            "shim_cmd_counts": {},
        }

    # Track clojure/clj pids so child `java` spawned by `clojure` isn't double-counted
    clojure_pids: set[int] = set()
    events = []
    for line in trace_path.read_text(errors="replace").splitlines():
        if not line.strip():
            continue
        try:
            events.append(json.loads(line))
        except json.JSONDecodeError:
            continue

    for ev in events:
        if ev.get("event") == "start" and ev.get("cmd") in ("clojure", "clj", "lein"):
            clojure_pids.add(int(ev.get("pid") or -1))

    for ev in events:
        cmd = ev.get("cmd", "")
        args = ev.get("args") or []
        is_direct_java = (cmd == "java") and (int(ev.get("ppid") or -1) not in clojure_pids)
        is_jvm_cmd = cmd in ("clojure", "clj", "lein") or is_direct_java

        if ev.get("event") == "start":
            cmds[cmd] = cmds.get(cmd, 0) + 1
            if is_jvm_cmd:
                if _is_long_lived_jvm(args):
                    bg_jvm_starts += 1
                else:
                    fg_jvm_starts += 1
            elif cmd in ("clj-nrepl-eval", harness_name):
                harness_cli_calls += 1
        elif ev.get("event") == "exit":
            dur = int(ev.get("duration_ms") or 0)
            if is_jvm_cmd:
                if _is_long_lived_jvm(args):
                    daemon_lifetime_ms += dur
                else:
                    blocking_jvm_wait_ms += dur
            elif cmd in ("clj-nrepl-eval", harness_name):
                harness_cli_wait_ms += dur

    return {
        "jvm_cold_starts": fg_jvm_starts + bg_jvm_starts,
        "foreground_jvm_starts": fg_jvm_starts,
        "background_jvm_starts": bg_jvm_starts,
        "blocking_jvm_wait_ms": blocking_jvm_wait_ms,
        "daemon_lifetime_ms": daemon_lifetime_ms,
        "harness_cli_calls": harness_cli_calls,
        "harness_cli_wait_ms": harness_cli_wait_ms,
        "shim_cmd_counts": cmds,
    }


def cleanup_workspace_daemons(tmp_path: Path, ws: Path, arm: str, harness_bin: str | None, env: dict[str, str]) -> None:
    """Stop managed harness daemons and reap any orphaned background JVMs referencing tmp_path."""
    if arm == "harness" and harness_bin and os.path.exists(harness_bin):
        subprocess.run(
            [harness_bin, "repl", "stop-session", "--project-dir", str(ws)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
        )
    # Reap any lingering processes whose command line references this temp workspace
    subprocess.run(
        ["pkill", "-TERM", "-f", str(tmp_path)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def cmd_run(args: argparse.Namespace) -> None:
    tasks = load_tasks(args.tasks.split(",") if args.tasks else None)
    clj_bin_dir = resolve_clojure_bin_dir()
    base_env = build_base_env(clj_bin_dir)

    by_repo: dict[str, list[str]] = {}
    for t in tasks:
        by_repo.setdefault(t["repo"], []).append(t["base_commit"])
    mirrors = {repo: ensure_repo_mirror(repo, shas) for repo, shas in by_repo.items()}

    run_id = args.run_id or f"{datetime.now().strftime('%Y%m%d-%H%M%S')}-{args.arm}-{args.agent}"
    run_dir = RESULTS_DIR / run_id
    run_dir.mkdir(parents=True, exist_ok=True)

    harness_name = Path(args.harness_bin).name if args.harness_bin else "cljember"
    bb_bin = detect_babashka_bin()
    java_bin = shutil.which("java")

    manifest = {
        "run_id": run_id,
        "created_at": datetime.now(timezone.utc).isoformat(),
        "arm": args.arm,
        "agent": args.agent,
        "model": args.model,
        "effort": args.effort,
        "prompt_hint": args.prompt_hint,
        "timeout_s": args.timeout,
        "repetitions": args.repetitions,
        "jobs": args.jobs,
        "pinned_clojure_mcp_sha": PINNED_CLOJURE_MCP_SHA if args.arm == "clojure-mcp" else None,
        "tasks": [t["id"] for t in tasks],
    }
    (run_dir / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")

    print_lock = threading.Lock()
    work_items = [
        (trial, t)
        for trial in range(1, args.repetitions + 1)
        for t in tasks
    ]

    def run_one(trial: int, t: dict[str, Any]) -> dict[str, Any]:
        tid = t["id"]
        label = f"{tid}#t{trial}" if args.repetitions > 1 else tid
        t_out_dir = (run_dir / f"trial_{trial}" / tid) if args.repetitions > 1 else (run_dir / tid)
        t_out_dir.mkdir(parents=True, exist_ok=True)
        with print_lock:
            print(f"[run:{args.arm}] {label} ({args.agent})...", file=sys.stderr)

        with tempfile.TemporaryDirectory(prefix=f"cljbench-run-{tid}-t{trial}-") as tmp:
            tmp_path = Path(tmp)
            ws = tmp_path / "repo"
            run_env = base_env.copy()
            try:
                materialize_clean_workspace(mirrors[t["repo"]], t["base_commit"], ws)

                trace_log = t_out_dir / "cmd_events.jsonl"
                trace_log.write_text("")
                shim_dir = tmp_path / "shims"
                real_bins: dict[str, str] = {
                    "clojure": str(Path(clj_bin_dir) / "clojure"),
                    "clj": str(Path(clj_bin_dir) / "clj"),
                }
                if java_bin:
                    real_bins["java"] = java_bin
                if bb_bin:
                    real_bins["bb"] = bb_bin
                if args.light_bin and os.path.exists(args.light_bin):
                    real_bins["clj-nrepl-eval"] = args.light_bin
                elif args.arm == "clojure-mcp-light" and shutil.which("clj-nrepl-eval"):
                    real_bins["clj-nrepl-eval"] = shutil.which("clj-nrepl-eval") or ""
                if args.harness_bin and os.path.exists(args.harness_bin):
                    real_bins[harness_name] = args.harness_bin
                create_telemetry_shims(shim_dir, real_bins)

                run_env["PATH"] = f"{shim_dir}:{run_env['PATH']}"
                run_env["CLJ_BENCH_TRACE_LOG"] = str(trace_log)
                run_env["XDG_RUNTIME_DIR"] = str(tmp_path / "runtime")
                (tmp_path / "runtime").mkdir(parents=True, exist_ok=True)

                prompt = build_agent_prompt(t, args.arm, harness_name, args.prompt_hint)
                (t_out_dir / "prompt.txt").write_text(prompt)
                stream_path = t_out_dir / "agent_stream.jsonl"
                stderr_path = t_out_dir / "agent_stderr.log"

                mcp_cmd = json.loads(args.mcp_cmd) if args.mcp_cmd else DEFAULT_CLOJURE_MCP_CMD
                mcp_cfg_path = tmp_path / "mcp.json"
                if args.arm == "clojure-mcp":
                    mcp_cfg = {
                        "mcpServers": {
                            "clojure-mcp": {
                                "command": mcp_cmd[0],
                                "args": mcp_cmd[1:],
                            }
                        }
                    }
                else:
                    mcp_cfg = {"mcpServers": {}}
                mcp_cfg_path.write_text(json.dumps(mcp_cfg, indent=2))

                if args.agent == "claude":
                    agent_cmd = [
                        "claude",
                        "-p",
                        "--setting-sources", "",
                        "--disable-slash-commands",
                        "--output-format", "stream-json",
                        "--verbose",
                        "--permission-mode", "bypassPermissions",
                        "--no-session-persistence",
                        "--mcp-config", str(mcp_cfg_path),
                        "--strict-mcp-config",
                    ]
                    if args.model:
                        agent_cmd += ["--model", args.model]
                    if args.effort:
                        agent_cmd += ["--effort", args.effort]
                    if args.arm == "harness" and args.harness_settings:
                        agent_cmd += ["--settings", args.harness_settings]
                    elif args.arm == "harness" and args.warmup_hook:
                        warmup_cfg_path = tmp_path / "warmup_settings.json"
                        warmup_cfg = {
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
                                        ]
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
                                        ]
                                    }
                                ],
                            }
                        }
                        warmup_cfg_path.write_text(json.dumps(warmup_cfg, indent=2))
                        agent_cmd += ["--settings", str(warmup_cfg_path)]
                    agent_cmd.append(prompt)
                elif args.agent == "codex":
                    agent_cmd = [
                        "codex",
                        "exec",
                        "--json",
                        "--ephemeral",
                        "--dangerously-bypass-approvals-and-sandbox",
                        "--ignore-user-config",
                        "-C", str(ws),
                    ]
                    if args.arm == "clojure-mcp":
                        agent_cmd += [
                            "-c", f"mcp_servers.clojure-mcp.command={json.dumps(mcp_cmd[0])}",
                            "-c", f"mcp_servers.clojure-mcp.args={json.dumps(mcp_cmd[1:])}",
                        ]
                    if args.model:
                        agent_cmd += ["-m", args.model]
                    agent_cmd.append(prompt)
                else:
                    raise SystemExit(f"Unsupported agent: {args.agent}")

                t0 = now_ms()
                timed_out = False
                agent_rc = -1
                try:
                    with open(stream_path, "w") as fout, open(stderr_path, "w") as ferr:
                        proc = subprocess.run(
                            agent_cmd,
                            cwd=ws,
                            env=run_env,
                            stdout=fout,
                            stderr=ferr,
                            timeout=args.timeout,
                        )
                        agent_rc = proc.returncode
                except subprocess.TimeoutExpired:
                    timed_out = True
                agent_ms = now_ms() - t0

                diff_out = subprocess.check_output(["git", "diff"], cwd=ws, text=True)
                (t_out_dir / "agent.diff").write_text(diff_out)

                for tp in t["test_paths"]:
                    tracked = subprocess.run(
                        ["git", "ls-files", "--error-unmatch", tp],
                        cwd=ws,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    if tracked.returncode == 0:
                        subprocess.run(["git", "checkout", "--", tp], cwd=ws, stderr=subprocess.DEVNULL)
                    elif (ws / tp).exists():
                        (ws / tp).unlink()
                patch_applied = True
                try:
                    apply_patch(ws, Path(t["_eval_test_patch"]))
                except subprocess.CalledProcessError:
                    patch_applied = False

                eval_rc = -1
                eval_ms = 0
                eval_out = ""
                full_eval_rc = -1
                full_eval_ms = 0
                if patch_applied:
                    eval_rc, eval_ms, eval_out = run_test_cmd(ws, t["test_cmd"], base_env, timeout_s=300)
                    if eval_rc == 0:
                        if t["full_test_cmd"] == t["test_cmd"]:
                            full_eval_rc, full_eval_ms = 0, 0
                        else:
                            full_eval_rc, full_eval_ms, full_out = run_test_cmd(
                                ws, t["full_test_cmd"], base_env, timeout_s=300
                            )
                            eval_out += "\n=== FULL SUITE ===\n" + full_out
                (t_out_dir / "eval_output.txt").write_text(eval_out)

                allowed_hooks = {"SessionStart", "PreToolUse", "PostToolUse"} if (args.arm == "harness" and args.warmup_hook) else None
                parsed_agent = (
                    parse_claude_stream(stream_path, allowed_hooks)
                    if args.agent == "claude"
                    else parse_codex_stream(stream_path)
                )
                parsed_trace = parse_cmd_trace(trace_log, harness_name)

                resolved = patch_applied and (eval_rc == 0) and (full_eval_rc == 0)
                metrics = {
                    "id": tid,
                    "trial": trial,
                    "repo": t["repo"],
                    "scale": t["scale"],
                    "category": t["category"],
                    "arm": args.arm,
                    "agent": args.agent,
                    "model": args.model,
                    "resolved": resolved,
                    "timed_out": timed_out,
                    "agent_exit_code": agent_rc,
                    "eval_patch_applied": patch_applied,
                    "eval_exit_code": eval_rc,
                    "full_suite_eval_exit_code": full_eval_rc,
                    "agent_wall_time_ms": agent_ms,
                    "eval_wall_time_ms": eval_ms + full_eval_ms,
                    "wall_time_ms": agent_ms + eval_ms + full_eval_ms,
                    "tokens": parsed_agent["tokens"],
                    "num_turns": parsed_agent["num_turns"],
                    "tool_calls_total": parsed_agent["tool_calls_total"],
                    "tool_calls_by_name": parsed_agent["tool_calls_by_name"],
                    "failed_tool_calls": parsed_agent["failed_tool_calls"],
                    "paren_error_count": parsed_agent["paren_error_count"],
                    "host_hooks_fired": parsed_agent["host_hooks_fired"],
                    "mcp_servers_registered": parsed_agent["mcp_servers_registered"],
                    "jvm_cold_starts": parsed_trace["jvm_cold_starts"],
                    "foreground_jvm_starts": parsed_trace["foreground_jvm_starts"],
                    "background_jvm_starts": parsed_trace["background_jvm_starts"],
                    "blocking_jvm_wait_ms": parsed_trace["blocking_jvm_wait_ms"],
                    "harness_cli_wait_ms": parsed_trace["harness_cli_wait_ms"],
                    "daemon_lifetime_ms": parsed_trace["daemon_lifetime_ms"],
                    "nrepl_eval_calls": parsed_trace["harness_cli_calls"] + parsed_agent["mcp_eval_calls"],
                    "shim_cmd_counts": parsed_trace["shim_cmd_counts"],
                }
                (t_out_dir / "metrics.json").write_text(json.dumps(metrics, indent=2) + "\n")
                status = "RESOLVED" if resolved else ("TIMEOUT" if timed_out else "FAILED")
                with print_lock:
                    print(
                        f"  [{label}] -> {status} | wall={agent_ms/1000:.1f}s | fg_jvm={metrics['foreground_jvm_starts']} "
                        f"(wait={metrics['blocking_jvm_wait_ms']/1000:.1f}s) | bg_jvm={metrics['background_jvm_starts']} "
                        f"| cli_wait={metrics['harness_cli_wait_ms']/1000:.1f}s | paren_err={metrics['paren_error_count']} "
                        f"| hooks={metrics['host_hooks_fired']} | turns={metrics['num_turns']}",
                        file=sys.stderr,
                    )
                return metrics
            finally:
                cleanup_workspace_daemons(tmp_path, ws, args.arm, args.harness_bin, run_env)

    all_metrics = []
    if args.jobs <= 1:
        for trial, t in work_items:
            all_metrics.append(run_one(trial, t))
    else:
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            futs = [pool.submit(run_one, trial, t) for trial, t in work_items]
            for fut in as_completed(futs):
                all_metrics.append(fut.result())
        all_metrics.sort(key=lambda r: (r["trial"], r["id"]))

    (run_dir / "summary.json").write_text(json.dumps({"manifest": manifest, "results": all_metrics}, indent=2) + "\n")
    print(f"Run complete: {run_dir}")


def summarize_run(run_dir: Path) -> dict[str, Any]:
    data = json.loads((run_dir / "summary.json").read_text())
    rows = data["results"]
    n = len(rows)
    resolved = sum(1 for r in rows if r["resolved"])
    walls = [r["agent_wall_time_ms"] / 1000.0 for r in rows]
    tot_toks = [
        (r["tokens"].get("input_tokens") or 0)
        + (r["tokens"].get("output_tokens") or 0)
        + (r["tokens"].get("cache_creation_input_tokens") or 0)
        + (r["tokens"].get("cache_read_input_tokens") or 0)
        for r in rows
    ]
    first_in = [r["tokens"]["first_turn_input_tokens"] for r in rows if r["tokens"].get("first_turn_input_tokens") is not None]
    costs = [r["tokens"]["total_cost_usd"] for r in rows if r["tokens"].get("total_cost_usd") is not None]
    fg_wait = [r.get("blocking_jvm_wait_ms", r.get("jvm_total_wait_ms", 0)) / 1000.0 for r in rows]
    cli_wait = [r.get("harness_cli_wait_ms", 0) / 1000.0 for r in rows]
    jvms = [r["jvm_cold_starts"] for r in rows]
    parens = [r["paren_error_count"] for r in rows]
    def iqr(vals: list[float]) -> float:
        if len(vals) < 4:
            return 0.0
        qs = statistics.quantiles(vals, n=4)
        return qs[2] - qs[0]

    return {
        "run_id": data["manifest"]["run_id"],
        "arm": data["manifest"]["arm"],
        "agent": data["manifest"]["agent"],
        "n": n,
        "resolved": resolved,
        "pass_rate": (100.0 * resolved / n) if n else 0.0,
        "median_wall_s": statistics.median(walls) if walls else 0.0,
        "iqr_wall_s": iqr(walls),
        "median_fg_jvm_s": statistics.median(fg_wait) if fg_wait else 0.0,
        "median_cli_wait_s": statistics.median(cli_wait) if cli_wait else 0.0,
        "median_tokens": int(statistics.median(tot_toks)) if tot_toks else 0,
        "median_first_turn_in": int(statistics.median(first_in)) if first_in else None,
        "total_jvm_starts": sum(jvms),
        "total_paren_errors": sum(parens),
        "total_cost_usd": sum(costs) if costs else None,
        "rows": {f"{r['id']}#t{r.get('trial', 1)}": r for r in rows},
    }


def cmd_report(args: argparse.Namespace) -> None:
    summaries = [summarize_run(Path(p)) for p in args.run_dirs]
    print("## Arm Comparison\n")
    print("| Run | Arm | Resolved | Med Wall (s) | IQR (s) | Med FG JVM (s) | Med CLI Wait (s) | Med Tok | 1st-Turn In | JVM Starts | Paren Err | Cost ($) |")
    print("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    for s in summaries:
        ft = f"{s['median_first_turn_in']:,}" if s["median_first_turn_in"] is not None else "-"
        cost = f"{s['total_cost_usd']:.3f}" if s["total_cost_usd"] is not None else "-"
        print(
            f"| `{s['run_id']}` | `{s['arm']}` | {s['resolved']}/{s['n']} ({s['pass_rate']:.0f}%) | "
            f"{s['median_wall_s']:.1f} | {s['iqr_wall_s']:.1f} | {s['median_fg_jvm_s']:.1f} | {s['median_cli_wait_s']:.1f} | "
            f"{s['median_tokens']:,} | {ft} | "
            f"{s['total_jvm_starts']} | {s['total_paren_errors']} | {cost} |"
        )


def main() -> None:
    parser = argparse.ArgumentParser(description="clj-agent-bench harness")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_setup = sub.add_parser("setup", help="Clone/cache upstream repos and resolve clojure binary")
    p_setup.add_argument("--tasks", help="Comma-separated task IDs")
    p_setup.set_defaults(func=cmd_setup)

    p_val = sub.add_parser("validate", help="Verify fail-to-pass on base and pass on gold + full suite for all tasks")
    p_val.add_argument("--tasks", help="Comma-separated task IDs")
    p_val.add_argument("--timeout", type=int, default=300)
    p_val.add_argument("--measure-full-suite", action="store_true")
    p_val.set_defaults(func=cmd_validate)

    p_run = sub.add_parser("run", help="Run a coding agent benchmark arm")
    p_run.add_argument("--arm", required=True, choices=["bare", "clojure-mcp", "clojure-mcp-light", "harness"])
    p_run.add_argument("--agent", default="claude", choices=["claude", "codex"])
    p_run.add_argument("--model", default=None)
    p_run.add_argument("--effort", default=None)
    p_run.add_argument("--tasks", default=None, help="Comma-separated task IDs")
    p_run.add_argument("--timeout", type=int, default=600)
    p_run.add_argument("--run-id", default=None)
    p_run.add_argument("--harness-bin", default=None)
    p_run.add_argument("--harness-settings", default=None)
    p_run.add_argument("--warmup-hook", action="store_true", help="Configure Claude SessionStart hook to run `<harness> repl warm-up --quiet`")
    p_run.add_argument("--light-bin", default=None)
    p_run.add_argument("--mcp-cmd", default=None, help="JSON array overriding pinned clojure-mcp launch command")
    p_run.add_argument("--prompt-hint", default="full", choices=["full", "focused"], help="Give standard full test cmd (realistic) or focused test cmd in prompt")
    p_run.add_argument("--repetitions", type=int, default=1, help="Number of independent trials per task")
    p_run.add_argument("--jobs", type=int, default=1, help="Number of concurrent task workers")
    p_run.set_defaults(func=cmd_run)

    p_rep = sub.add_parser("report", help="Compare one or more benchmark run directories")
    p_rep.add_argument("run_dirs", nargs="+")
    p_rep.set_defaults(func=cmd_report)

    args = parser.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()

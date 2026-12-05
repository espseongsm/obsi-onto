"""Black-box server benchmark: memory, CPU time and wall time over HTTP.

The server is a separate process, so the same script measures any build. It needs only the
Python standard library:

    cargo build --release --locked
    python3 docs/benchmarks/process_baseline.py out.json
    python3 docs/benchmarks/process_baseline.py out.json --data-dir <app data folder>

Synthetic notes, no LLM, no network. The embedding model is used only if --data-dir has one.
The Python results in this folder were measured with the Python server before step 8 removed it.
"""

import argparse
import json
import os
import platform
import shlex
import signal
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PORT = 8799
BASE = f"http://127.0.0.1:{PORT}"
QUESTIONS = ["프로젝트 진행 검토", "담당자와 일정 확인", "요구사항 근거", "연결된 문서 검토"]


def call(path, token=None, body=None):
    request = urllib.request.Request(
        BASE + path,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"X-Obsi-Token": token or "", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=120) as response:
        return json.loads(response.read())


def process(pid):
    """Resident memory (MB) and total CPU seconds of the server process."""
    rss, cpu = subprocess.check_output(["ps", "-o", "rss=,cputime=", "-p", str(pid)]).split()
    seconds = 0.0
    for part in cpu.decode().replace("-", ":").split(":"):
        seconds = seconds * 60 + float(part)
    return round(int(rss) / 1024, 1), seconds


def timed(work, repeats):
    samples = []
    for index in range(repeats):
        start = time.perf_counter()
        work(index)
        samples.append((time.perf_counter() - start) * 1000)
    samples.sort()
    return {
        "median_ms": round(statistics.median(samples), 2),
        "p95_ms": round(samples[int(len(samples) * 0.95) - 1], 2),
        "repeats": repeats,
    }


def write_vault(vault, count):
    for index in range(count):
        (vault / f"note-{index:05d}.md").write_text(
            "---\ndomain: work\ndate: 2026-09-01\n"
            f"topics: [프로젝트{index % 20}]\n---\n"
            f"# 기록 {index}\n\n## 업무\n"
            f"프로젝트 진행 검토 기록 {index}. 담당자와 일정 및 요구사항을 확인했다.\n\n"
            f"연결된 문서 [[note-{(index + 1) % count:05d}#업무]]의 근거를 검토한다.\n",
            encoding="utf-8",
        )


def benchmark(command, count, data_dir, vault):
    vault.mkdir()
    write_vault(vault, count)
    time.sleep(5)  # Let file notifications for the new notes pass before the watcher starts.
    env = {
        **os.environ,
        "OBSI_DATA_DIR": str(data_dir),
        "OBSI_EMBEDDING": "local",
        "OBSI_LLM_URL": "",
        "OBSI_LLM_MODEL": "",
        "OBSI_ALLOW_EXTERNAL_GENERATION": "0",
        "OBSI_ALLOW_EXTERNAL_SUGGESTIONS": "0",
        "OBSI_ALLOW_EXTERNAL_EMBEDDING": "0",
        "BROWSER": "true",  # Do not open a browser tab.
    }
    result = {"notes": count}
    total = time.perf_counter()
    quiet = subprocess.DEVNULL
    server = subprocess.Popen(command, cwd=ROOT, env=env, stdout=quiet, stderr=quiet)
    try:
        while True:
            try:
                token = call("/api/session")["token"]
                break
            except OSError:
                if server.poll() is not None:
                    raise SystemExit("The server stopped before it was ready.") from None
                time.sleep(0.01)
        result["startup_ms"] = round((time.perf_counter() - total) * 1000, 1)
        time.sleep(2)
        result["idle_rss_mb"], cpu_idle = process(server.pid)
        result["startup_cpu_s"] = cpu_idle

        start = time.perf_counter()
        call("/api/vault", token, {"path": str(vault)})
        while True:
            status = call("/api/status", token)
            done = status["counts"]["ready"] == count and status["task"] is None
            if done and status["suggestions"].get("state") not in {"pending", "generating"}:
                break
            time.sleep(0.05)
        result["index_wall_s"] = round(time.perf_counter() - start, 2)
        result["indexed_rss_mb"], cpu_indexed = process(server.pid)
        result["index_cpu_s"] = round(cpu_indexed - cpu_idle, 2)
        result["sections"] = status["counts"]["sections"]
        result["embedding_ready"] = status["embedding_ready"]
        result["storage_usage"] = status["storage_usage"]

        modes = (
            ("lexical", "hybrid", "semantic")
            if status["embedding_ready"]
            else ("lexical", "hybrid")
        )
        for mode in modes:
            result[f"ask_{mode}"] = timed(
                lambda i, mode=mode: call(
                    "/api/ask",
                    token,
                    {"question": QUESTIONS[i % len(QUESTIONS)], "mode": mode, "generate": False},
                ),
                40,
            )
        search = urllib.parse.quote("프로젝트")
        result["graph_overview"] = timed(lambda i: call("/api/graph?overview=true", token), 20)
        result["graph_search"] = timed(lambda i: call(f"/api/graph?q={search}", token), 20)
        result["status"] = timed(lambda i: call("/api/status", token), 20)
        result["final_rss_mb"], cpu_final = process(server.pid)
        result["query_cpu_s"] = round(cpu_final - cpu_indexed, 2)
    finally:
        server.send_signal(signal.SIGINT)
        _, _, usage = os.wait4(server.pid, 0)
    result["total_wall_s"] = round(time.perf_counter() - total, 2)
    result["total_cpu_s"] = round(usage.ru_utime + usage.ru_stime, 2)
    divisor = 1024 * 1024 if sys.platform == "darwin" else 1024  # macOS reports bytes.
    result["peak_rss_mb"] = round(usage.ru_maxrss / divisor, 1)
    return result


def median(runs):
    """Median of each number across runs; nested timing results are handled the same way."""
    first = runs[0]
    if isinstance(first, dict):
        return {key: median([run[key] for run in runs]) for key in first}
    if isinstance(first, bool) or not isinstance(first, (int, float)):
        return first
    return round(statistics.median(runs), 2)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--server", default="target/release/obsi-onto")
    parser.add_argument("--notes", type=int, nargs="+", default=[100, 1000])
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--data-dir", type=Path, help="Reuse a folder that has models/ prepared.")
    args = parser.parse_args()
    command = [*shlex.split(args.server), "--port", str(PORT)]
    payload = {
        "date": time.strftime("%Y-%m-%d"),
        "server": args.server,
        "machine": f"{platform.platform()} · {os.cpu_count()} cores",
        "method": (
            "Separate server process driven over HTTP; synthetic notes; no LLM. "
            "RSS and CPU from ps; peak RSS and total CPU from wait4 at exit. "
            "The index wall time includes 0.05 s status polling. "
            "The total wall time includes a fixed 2 s idle wait. Median of --runs fresh processes."
        ),
        "results": [],
    }
    for count in args.notes:
        runs = []
        for _ in range(args.runs):
            with tempfile.TemporaryDirectory(prefix="obsi-process-") as temp:
                base = Path(temp).resolve()
                data = base / "data"
                if args.data_dir:
                    data = args.data_dir.resolve()
                    for name in ("index.sqlite3", "index.sqlite3-wal", "index.sqlite3-shm"):
                        (data / name).unlink(missing_ok=True)
                runs.append(benchmark(command, count, data, base / "vault"))
        payload["results"].append({"median": median(runs), "runs": runs})
        args.output.write_text(json.dumps(payload, ensure_ascii=False, indent=2))
        print(json.dumps(payload["results"][-1]["median"], ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()

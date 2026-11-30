#!/usr/bin/env python3
"""Report release CLI latency and peak RSS on identical synthetic databases.

python3 scripts/benchmark-cli.py --baseline ~/.local/bin/jt \
    --candidate src-tauri/target/release/job-tracker --output /tmp/jt-cli-benchmark.json
Only temporary databases and their CSV mirrors are modified. No network calls.
"""
import argparse
import json
import pathlib
import re
import sqlite3
import statistics
import subprocess
import tempfile
import time


def seed(binary, directory):
    subprocess.run([binary, "--data-dir", str(directory), "stats", "--json", "-q"],
                   check=True, capture_output=True)
    with sqlite3.connect(directory / "job-tracker.db") as conn:
        stamp = "2026-01-01T00:00:00Z"
        conn.execute("INSERT INTO companies(id,name,created_at,updated_at) VALUES('bench','Benchmark',?,?)", (stamp, stamp))
        jobs = []
        for i in range(5000):
            url = f"https://example.test/jobs/{i}"
            watched = i >= 2500
            jobs.append((f"bench-{i:05}", f"Engineer {i}", url,
                         "greenhouse" if watched else "manual", "D" * 8192,
                         int(watched), "new" if watched else "saved", stamp, stamp))
        conn.executemany("""INSERT INTO jobs(id,company_id,title,url,canonical_url,status,
            posting_state,source,description,is_new_from_watch,watch_disposition,created_at,updated_at)
            VALUES(?,'bench',?,?,?3,'wishlist','active',?,?,?,?,?,?)""", jobs)
        conn.executemany("INSERT INTO job_events(id,job_id,type,note,occurred_at) VALUES(?,'bench-00000','note_added',?,?)",
                         ((f"event-{i}", "History " * 20, stamp) for i in range(6000)))
        # Approximately 100 MiB of retained history, independent of projections.
        conn.executemany("INSERT INTO careers_page_snapshots(id,company_id,content_hash,normalized_text,captured_at) VALUES(?,'bench',?,?,?)",
                         ((f"snapshot-{i}", f"hash-{i}", "H" * (1024 * 1024), stamp) for i in range(100)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--output", required=True, type=pathlib.Path)
    parser.add_argument("--repetitions", type=int, default=30)
    args = parser.parse_args()
    if args.repetitions < 1:
        parser.error("--repetitions must be positive")
    binaries = {key: str(pathlib.Path(value).expanduser().resolve())
                for key, value in (("baseline", args.baseline), ("candidate", args.candidate))}
    results = {"workload": {"jobs": 5000, "descriptionBytesPerJob": 8192,
                             "eventsOnFirstJob": 6000, "retainedHistoryMiB": 100}, "results": {}}
    with tempfile.TemporaryDirectory(prefix="jt-cli-benchmark-") as temporary:
        root = pathlib.Path(temporary)
        template = root / "template"
        template.mkdir()
        seed(binaries["baseline"], template)
        for label, binary in binaries.items():
            directory = root / label
            directory.mkdir()
            # The seeding connection is closed, so its committed SQLite file
            # is complete. Copies ensure each executable gets identical data.
            with sqlite3.connect(template / "job-tracker.db") as src:
                with sqlite3.connect(directory / "job-tracker.db") as dst:
                    src.backup(dst)
            cases = {
                "stats": ["stats"],
                "list_full": ["list"],
                "list_compact": ["list", "--compact"],
                "list_fields_id": ["list", "--fields", "id"],
                "get_full_history": ["get", "bench-00000"],
                "get_compact": ["get", "bench-00000", "--compact"],
                "watches_all": ["watches", "list", "--all"],
                "watches_limit1": ["watches", "list", "--all", "--limit", "1"],
                "batch_unchanged": ["update", "bench-00001", "bench-00002", "--status", "wishlist"],
                "batch_changed": ["update", "bench-00001", "bench-00002"],
            }
            results["results"][label] = {}
            for name, command in cases.items():
                samples, memory = [], []
                for iteration in range(3 + args.repetitions):
                    effective = command[:]
                    if name == "batch_changed":
                        effective += ["--status", "applied" if iteration % 2 == 0 else "wishlist"]
                    cmd = [binary, "--data-dir", str(directory), "--json", "-q", *effective]
                    if pathlib.Path("/usr/bin/time").exists():
                        cmd = ["/usr/bin/time", "-l", *cmd]
                    started = time.perf_counter()
                    result = subprocess.run(cmd, capture_output=True, timeout=30, check=True)
                    elapsed = (time.perf_counter() - started) * 1000
                    json.loads(result.stdout)
                    if iteration >= 3:
                        samples.append(elapsed)
                        rss = re.search(rb"(\d+)\s+maximum resident set size", result.stderr)
                        if rss:
                            memory.append(int(rss[1]))
                measured = {"medianMs": round(statistics.median(samples), 3),
                            "p95Ms": round(sorted(samples)[max(0, (95 * len(samples) + 99) // 100 - 1)], 3),
                            "outputBytes": len(result.stdout), "samplesMs": samples,
                            "peakRssBytes": max(memory) if memory else None}
                results["results"][label][name] = measured
                print(f"{label} {name}: median={measured['medianMs']}ms p95={measured['p95Ms']}ms rss={measured['peakRssBytes']}", flush=True)
    args.output.write_text(json.dumps(results, indent=2) + "\n")


if __name__ == "__main__":
    main()

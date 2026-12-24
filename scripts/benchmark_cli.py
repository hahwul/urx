#!/usr/bin/env python3
"""Compare two release binaries on deterministic, offline file input.

Run with Python 3.11+ on Linux. wait4 reports each process's peak RSS.
The script checks byte-for-byte output equality before reporting medians.
No network requests are made. Both binaries use an isolated, empty config.
"""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time


def file_hash(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--rows", type=int, default=100_000)
    parser.add_argument("--repeat", type=int, default=5)
    parser.add_argument("--case", action="append", help="Run only this named case, repeatable")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.rows < 1 or args.repeat < 1:
        parser.error("rows and repeat must be positive")
    binaries = [p.resolve(strict=True) for p in (args.baseline, args.candidate)]
    with tempfile.TemporaryDirectory(prefix="urx-bench-", dir=args.output.resolve().parent) as scratch:
        root = Path(scratch)
        config = root / "empty.toml"
        config.write_text("")
        source = root / "urls.txt"
        with source.open("w") as dest:
            for i in range(args.rows):
                dest.write(f"https://host{i % 19}.example.com/static/item{i:07d}.js?z=two+words&a={i}&b=%26%3D#f\n")
        compressed = root / "urls.txt.gz"
        with gzip.open(compressed, "wb") as dest:
            dest.write(source.read_bytes())
        env = dict(os.environ, HOME=str(root), APPDATA=str(root), NO_COLOR="1")
        for name in list(env):
            if name.startswith("URX_"):
                del env[name]
        cases = {
            "plain_file": ["--format", "plain"],
            "plain_stdout": ["--format", "plain"],
            "csv": ["--format", "csv", "--show-sources"],
            "json": ["--format", "json"],
            "jsonl": ["--format", "jsonl"],
            "extensions": ["--extensions", "js"],
            "patterns": ["--patterns", "static"],
            "normalize": ["--normalize-url"],
            "host_view": ["--show-only-host"],
            "path_view": ["--show-only-path"],
            "param_view": ["--show-only-param"],
            "metadata": ["--meta-exclude-mime", "image/*"],
            "gzip": [],
            "help": ["--help"],
            "version": ["--version"],
            "completions": ["--completions", "bash"],
        }
        if args.case:
            unknown = set(args.case) - cases.keys()
            if unknown:
                parser.error(f"unknown cases {sorted(unknown)}")
            cases = {name: cases[name] for name in args.case}
        report = {
            "rows": args.rows,
            "repeat": args.repeat,
            "binaries": [str(p) for p in binaries],
            "binary_sha256": [file_hash(p) for p in binaries],
            "cases": {},
        }
        for name, flags in cases.items():
            samples = [[], []]
            hashes = set()
            for iteration in range(args.repeat + 1):
                for index in ([0, 1] if iteration % 2 == 0 else [1, 0]):
                    result = root / "result.txt"
                    standalone = name in {"help", "version", "completions"}
                    writes_stdout = name == "plain_stdout" or standalone
                    # clap includes argv[0] in help text. Keep it identical
                    # even when the two files have different basenames.
                    cmd = ["urx"]
                    if not standalone:
                        cmd += [
                            "--config", str(config), "--no-progress", "--no-color", "--no-cache",
                            "--files", str(compressed if name == "gzip" else source),
                        ]
                    cmd += flags
                    if not writes_stdout:
                        cmd += ["--silent", "--output", str(result)]
                    destination = result if writes_stdout else Path(os.devnull)
                    error_path = root / "stderr.txt"
                    with destination.open("wb") as stdout, error_path.open("wb") as stderr:
                        started = time.perf_counter()
                        child = subprocess.Popen(
                            cmd, executable=str(binaries[index]), env=env, stdout=stdout, stderr=stderr
                        )
                        _, status, usage = os.wait4(child.pid, 0)
                        child.returncode = os.waitstatus_to_exitcode(status)
                        if child.returncode:
                            raise RuntimeError(
                                f"{binaries[index]} failed in {name}\n{error_path.read_text()}"
                            )
                        elapsed = time.perf_counter() - started
                    hashes.add(file_hash(result))
                    if iteration:
                        samples[index].append({
                            "seconds": elapsed,
                            "cpu_seconds": usage.ru_utime + usage.ru_stime,
                            "rss_kib": usage.ru_maxrss,
                        })
            if len(hashes) != 1:
                raise RuntimeError(f"Output mismatch in {name}")
            report["cases"][name] = {
                label: {
                    "seconds": statistics.median(s["seconds"] for s in values),
                    "cpu_seconds": statistics.median(s["cpu_seconds"] for s in values),
                    "rss_kib": statistics.median(s["rss_kib"] for s in values),
                    "samples": values,
                }
                for label, values in zip(("baseline", "candidate"), samples)
            }
            print(name, json.dumps(report["cases"][name]), flush=True)
        args.output.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()

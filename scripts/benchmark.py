#!/usr/bin/env python3
"""Measure a reviewed ZipCI pipeline in a fresh private cache. This executes real jobs."""
import argparse
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import tempfile
import time


def invoke(argv, capture=False):
    result = subprocess.run(
        argv, stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
        env=dict(os.environ, GIT_OPTIONAL_LOCKS="0", GIT_NO_REPLACE_OBJECTS="1",
                 GIT_NO_LAZY_FETCH="1", GIT_ALLOW_PROTOCOL=""),
    )
    if result.returncode:
        action = "Git revision lookup" if argv[0] == "git" else "zipci " + argv[1]
        raise ValueError(f"{action} exited with status {result.returncode}")
    return result.stdout


def preflight(args, selection, rev):
    # Pin moving refs before any workload starts. Check every selected graph
    # independently because the workflow itself can change between commits.
    oid = invoke(["git", "-C", args.repo, "rev-parse", "--verify", "--end-of-options",
                  rev + "^{commit}"], True).strip()
    if not re.fullmatch(rb"[0-9a-f]{40}(?:[0-9a-f]{24})?", oid):
        raise ValueError("invalid Git object ID")
    commit = oid.decode()
    check = invoke([args.zipci, "check", *selection, "--rev", commit], True)
    match = re.fullmatch(rb"([1-9][0-9]*) jobs valid for " + oid, check.strip())
    if not match:
        raise ValueError("could not verify the selected commit and job count")
    return commit, int(match[1])


def sample(command, report, phase, commit, count):
    argv = [*command, "--rev", commit, "--report", report]
    start = time.monotonic_ns()
    invoke(argv)
    wall_ns = time.monotonic_ns() - start
    try:
        data = json.loads(report.read_bytes())
    except (ValueError, RecursionError) as exc:
        raise ValueError("invalid report JSON") from exc
    if not isinstance(data, dict) or data.get("passed") is not True or data.get("commit") != commit:
        raise ValueError("report did not confirm success on the requested commit")
    jobs = data.get("jobs")
    if not isinstance(jobs, dict) or len(jobs) != count:
        raise ValueError("wrong number of jobs in report")
    statuses = [job.get("status") for job in jobs.values() if isinstance(job, dict)]
    if (any(type(data.get(k)) is not int or data[k] < 0 for k in ("elapsed_ms", "hits", "executed"))
            or data["hits"] + data["executed"] != count
            or statuses.count("hit") != data["hits"]
            or statuses.count("executed") != data["executed"]):
        raise ValueError("invalid timings or inconsistent job verdicts in report")
    # Keep only verified scalar metrics. Names, digests and job logs stay private.
    return dict(phase=phase, commit=commit, jobs=count, wall_ms=round(wall_ns / 1e6, 3),
                elapsed_ms=data["elapsed_ms"], hits=data["hits"], executed=data["executed"])


def benchmark(args):
    selection = ["--repo", args.repo]
    if args.pipeline:
        selection.extend(["--pipeline", args.pipeline])
    if args.target:
        selection.extend(["--target", args.target])
    base, *changes = [preflight(args, selection, rev) for rev in [args.rev, *args.change]]
    schedule = [("baseline", base)] + [("repeat", base)] * args.repeats
    schedule.extend(("change", change) for change in changes)
    samples = []
    with tempfile.TemporaryDirectory(prefix="zipci-bench-") as directory:
        root = Path(directory)
        state = root / "state"
        state.mkdir(mode=0o700)
        command = [args.zipci, "run", *selection, "--state", state,
                   "--profile", args.profile, "--jobs", str(args.jobs)]
        if args.workers:
            command.extend(["--workers", args.workers])
        if args.observer:
            command.extend(["--observer", args.observer])
        if args.profiles:
            command.extend(["--profiles", args.profiles])
        if args.bundles:
            command.extend(["--bundles", args.bundles])
        for i, (phase, (commit, count)) in enumerate(schedule):
            samples.append(sample(command, root / f"{i}.json", phase, commit, count))
    medians = {}
    for phase in ("baseline", "repeat", "change"):
        rows = [row for row in samples if row["phase"] == phase]
        if rows:
            medians[phase] = {k: median(r[k] for r in rows)
                              for k in ("wall_ms", "elapsed_ms", "hits", "executed")}
    return dict(slots=args.jobs, samples=samples, medians=medians)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, allow_abbrev=False,
        epilog="Time includes the run CLI through process exit. Preflight and Git fetch are "
               "excluded. Only the result cache starts cold. Uncached jobs run again.",
    )
    parser.add_argument("--zipci", default="zipci", help="runner executable (default zipci)")
    parser.add_argument("--repo", default=".")
    parser.add_argument("--profile", required=True)
    parser.add_argument("--profiles")
    parser.add_argument("--workers", help="trusted worker inventory used by zipci run")
    parser.add_argument("--observer", help="compatible guest observer for auto_inputs jobs")
    parser.add_argument("--bundles")
    parser.add_argument("--pipeline", help="use this fixed local pipeline for every revision")
    parser.add_argument("--target")
    parser.add_argument("--jobs", type=int, default=2, help="scheduling slots (default 2)")
    parser.add_argument("--rev", default="HEAD", help="baseline revision (default HEAD)")
    parser.add_argument("--repeats", type=int, default=3, help="baseline repeats (default 3)")
    parser.add_argument("--change", action="append", default=[], metavar="REV",
                        help="run an additional revision once in the same cache, in argument order")
    args = parser.parse_args()
    if not 1 <= args.jobs <= 64 or not 1 <= args.repeats <= 1000:
        parser.error("expected 1–64 slots and 1–1000 repeats")
    try:
        result = benchmark(args)
    except ValueError as exc:
        parser.error(str(exc))
    except OSError as exc:
        parser.error(f"runner or report unavailable ({exc.strerror})")
    print(json.dumps(result, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()

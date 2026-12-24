"""Measure ZipCI builds side by side on one prepared Linux KVM worker.

Every variant runs the same disposable Git repositories with a private,
fresh state directory per trial. Variants are interleaved inside each trial
so host drift affects all of them. Nothing outside --work is written.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import re
import shutil
import statistics
import subprocess
import sys
import time

GIT = ["git", "-c", "user.name=ZipCI", "-c", "user.email=lab@example.invalid",
       "-c", "commit.gpgSign=false", "-c", "core.autocrlf=false", "-c", "core.hooksPath=/dev/null"]
# Hooks, templates and filters from the user or the system could write elsewhere.
GIT_ENV = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1", GIT_TEMPLATE_DIR="")


def git(repo, *args):
    return subprocess.run(GIT + ["-C", str(repo), *args], check=True, capture_output=True,
                          text=True, env=GIT_ENV).stdout.strip()


def commit(repo, message):
    git(repo, "add", "-A")
    git(repo, "commit", "-qm", message)
    return git(repo, "rev-parse", "HEAD")


def job(command, inputs, needs=(), cache=True):
    return {"command": command, "inputs": list(inputs), "needs": list(needs), "cache": cache}


def toml(jobs):
    out = []
    for name, j in jobs.items():
        out.append(f"[jobs.{name}]")
        for key in ("command", "inputs", "needs", "cache"):
            out.append(f"{key} = {json.dumps(j[key])}")
    return "\n".join(out) + "\n"


def new_repo(root, name):
    repo = root / "repos" / name
    if repo.exists():
        shutil.rmtree(repo)
    repo.mkdir(parents=True)
    git(repo, "init", "-q")
    return repo


def restore(root, count=24):
    """Independent leaves. Cold wall time divided by jobs is one VM cycle."""
    repo = new_repo(root, "restore")
    jobs = {}
    for i in range(count):
        (repo / f"in{i}").write_text(f"{i}\n")
        jobs[f"leaf{i}"] = job(f'cat in{i} > "$ZIPCI_OUT/out"', [f"in{i}"])
    (repo / "zipci.toml").write_text(toml(jobs))
    base = commit(repo, "base")
    return repo, [("cold", base, count), ("warm", base, 0)]


def graph(root, layers=6, width=40):
    """A layered DAG. Each job hashes its file and two upstream artifacts."""
    repo = new_repo(root, "graph")
    (repo / "src").mkdir()
    jobs = {}
    for layer in range(layers):
        for i in range(width):
            name = f"l{layer}_{i}"
            (repo / "src" / name).write_text(name + "\n")
            needs = [] if layer == 0 else [f"l{layer - 1}_{i}", f"l{layer - 1}_{(i + 1) % width}"]
            deps = "".join(f' "$ZIPCI_DEPS/{n}/out"' for n in needs)
            jobs[name] = job(f'cat src/{name}{deps} | sha256sum > "$ZIPCI_OUT/out"',
                             [f"src/{name}"], needs)
    (repo / "zipci.toml").write_text(toml(jobs))
    (repo / "README").write_text("one\n")
    base = commit(repo, "base")
    (repo / "README").write_text("two\n")
    unrelated = commit(repo, "unrelated")
    (repo / "src" / f"l{layers - 1}_0").write_text("leaf edit\n")
    leaf = commit(repo, "leaf")
    (repo / "src" / "l0_0").write_text("root edit\n")
    cone = commit(repo, "root")
    # A root edit invalidates one more job in every later layer.
    return repo, [("cold", base, layers * width), ("warm", base, 0),
                  ("unrelated", unrelated, 0), ("leaf-edit", leaf, 1),
                  ("root-edit", cone, layers * (layers + 1) // 2), ("repeat", cone, 0)]


def artifact(root, mib=128):
    """One incompressible file through Git, the guest, the cache and a consumer."""
    repo = new_repo(root, "artifact")
    with (repo / "big.bin").open("wb") as out:
        rng = random.Random(1224)
        for _ in range(mib):
            out.write(rng.randbytes(1024 * 1024))
    (repo / "note").write_text("one\n")
    (repo / "zipci.toml").write_text(toml({
        "produce": job('cp big.bin "$ZIPCI_OUT/big.bin"', ["big.bin"]),
        "consume": job('cat note > /dev/null; sha256sum < "$ZIPCI_DEPS/produce/big.bin" > "$ZIPCI_OUT/sum"',
                       ["note"], ["produce"]),
    }))
    base = commit(repo, "base")
    (repo / "note").write_text("two\n")
    edit = commit(repo, "consumer edit")
    return repo, [("cold", base, 2), ("warm", base, 0), ("consumer-edit", edit, 1), ("repeat", edit, 0)]


def outputs(root, producers=8, mib=48):
    """Several large cached results. A warm run has to verify every byte."""
    repo = new_repo(root, "outputs")
    jobs = {}
    for i in range(producers):
        (repo / f"seed{i}").write_text(f"{i}\n")
        jobs[f"make{i}"] = job(f'cat seed{i} > "$ZIPCI_OUT/blob"; '
                               f'head -c {mib * 1024 * 1024} /dev/zero >> "$ZIPCI_OUT/blob"', [f"seed{i}"])
    (repo / "note").write_text("one\n")
    jobs["lint"] = job('cat note > "$ZIPCI_OUT/out"', ["note"])
    (repo / "zipci.toml").write_text(toml(jobs))
    base = commit(repo, "base")
    (repo / "note").write_text("two\n")
    edit = commit(repo, "note edit")
    return repo, [("cold", base, producers + 1), ("warm", base, 0), ("note-edit", edit, 1), ("repeat", edit, 0)]


def inputs(root, files=4000, size=4096, consumers=8):
    """Several jobs select the same wide tree. One edit invalidates all."""
    repo = new_repo(root, "inputs")
    rng = random.Random(7)
    for i in range(files):
        path = repo / "tree" / f"d{i % 50}" / f"f{i}"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(rng.randbytes(size))
    jobs = {f"scan{i}": job(f'find tree -type f | wc -l > "$ZIPCI_OUT/count"; echo {i} >> "$ZIPCI_OUT/count"',
                            ["tree"]) for i in range(consumers)}
    (repo / "zipci.toml").write_text(toml(jobs))
    base = commit(repo, "base")
    (repo / "tree" / "d0" / "f0").write_bytes(rng.randbytes(size))
    edit = commit(repo, "edit")
    return repo, [("cold", base, consumers), ("warm", base, 0), ("one-file-edit", edit, consumers),
                  ("repeat", edit, 0)]


WORKLOADS = {"restore": (restore, "small"), "graph": (graph, "small"),
             "artifact": (artifact, "big"), "inputs": (inputs, "big"), "outputs": (outputs, "big")}


def busy():
    """Fraction of all CPU time spent outside idle over half a second."""
    def read():
        with open("/proc/stat") as source:
            values = [int(v) for v in source.readline().split()[1:]]
        return values[3] + values[4], sum(values)
    idle, total = read()
    time.sleep(0.5)
    later_idle, later_total = read()
    return 1 - (later_idle - idle) / max(1, later_total - total)


def settle(limit, patience):
    """Other tenants share this worker. Wait for a calm host before a sequence.

    When patience runs out the sequence runs anyway. Every sample carries the
    load it started under, and the summary counts the ones above the limit.
    """
    deadline = time.monotonic() + patience
    while True:
        load = busy()
        if load <= limit or time.monotonic() > deadline:
            return round(load, 3)
        time.sleep(2)


def invoke(variant, bundle, repo, rev, state, jobs, extra=()):
    report = state.parent / f"report-{time.monotonic_ns()}.json"
    command = [variant["zipci"], "run", "--repo", str(repo), "--rev", rev, "--state", str(state),
               "--profile", variant[bundle], "--jobs", str(jobs), "--report", str(report), *extra]
    env = dict(os.environ, ZIPCI_BENCHMARK_METRICS="1", GIT_ALLOW_PROTOCOL="", GIT_NO_LAZY_FETCH="1")
    before = os.times()
    start = time.perf_counter()
    done = subprocess.run(command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                          stderr=subprocess.PIPE, text=True)
    wall = (time.perf_counter() - start) * 1000
    after = os.times()
    if done.returncode:
        raise RuntimeError(f"{variant['label']} failed: {done.stderr[-2000:]}")
    data = json.loads(report.read_text())
    report.unlink()
    if not data["passed"]:
        raise RuntimeError("run did not pass")
    guest = {}
    for line in re.findall(r"^guest timings \(us\): (.*)$", done.stderr, re.M):
        for key, value in json.loads(line).items():
            guest[key] = guest.get(key, 0) + value
    return {"wall_ms": round(wall, 3), "guest_us": guest,
            "cpu_ms": round((after.children_user + after.children_system
                             - before.children_user - before.children_system) * 1000, 1),
            "scheduler_ms": data["elapsed_ms"], "executed": data["executed"], "hits": data["hits"],
            "shared_hits": data["shared_hits"], "waited_hits": data["waited_hits"],
            "retries": len(re.findall(r"^Transient VM startup failure", done.stderr, re.M)),
            "benchmark": data.get("benchmark"),
            "digests": hashlib.sha256(json.dumps(
                {n: j.get("digest") for n, j in sorted(data["jobs"].items())}).encode()).hexdigest()}


def sequence(variant, bundle, repo, phases, work, jobs, extra=()):
    state = work / "state"
    rows = []
    for phase, rev, expected in phases:
        row = invoke(variant, bundle, repo, rev, state, jobs, extra)
        if row["executed"] != expected:
            raise RuntimeError(f"{phase}: expected {expected} executions, got {row['executed']}")
        rows.append(dict(row, phase=phase))
    return rows


def concurrent(variant, repo, rev, work, jobs, writers, count):
    """Several clients race one cold state. Every job must run exactly once."""
    state = work / "state"
    start = time.perf_counter()
    reports = [work / f"race-{i}.json" for i in range(writers)]
    env = dict(os.environ, ZIPCI_BENCHMARK_METRICS="1")
    procs = [subprocess.Popen([variant["zipci"], "run", "--repo", str(repo), "--rev", rev,
                               "--state", str(state), "--profile", variant["small"], "--jobs", str(jobs),
                               "--report", str(r)], env=env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
             for r in reports]
    errors = [p.communicate()[1] for p in procs]
    wall = (time.perf_counter() - start) * 1000
    if any(p.returncode for p in procs):
        raise RuntimeError("concurrent run failed: " + errors[0][-2000:])
    data = [json.loads(r.read_text()) for r in reports]
    executed = sum(d["executed"] for d in data)
    digests = {json.dumps({n: j["digest"] for n, j in sorted(d["jobs"].items())}) for d in data}
    if executed != count or len(digests) != 1 or not all(d["passed"] for d in data):
        raise RuntimeError(f"concurrent writers executed {executed} of {count} jobs")
    return {"phase": f"{writers}-writers-cold", "wall_ms": round(wall, 3), "executed": executed,
            "digests": hashlib.sha256(digests.pop().encode()).hexdigest(),
            "waited_hits": sum(d["waited_hits"] for d in data),
            "retries": sum(len(re.findall(r"^Transient VM startup failure", e, re.M)) for e in errors)}


def shared(variant, bundle, repo, phases, work, jobs):
    """A second worker with empty local state imports every result."""
    cache = work / "shared"
    cache.mkdir()
    _, rev, count = phases[0]
    first = invoke(variant, bundle, repo, rev, work / "state-a", jobs, ("--shared-cache", str(cache)))
    second = invoke(variant, bundle, repo, rev, work / "state-b", jobs, ("--shared-cache", str(cache)))
    third = invoke(variant, bundle, repo, rev, work / "state-b", jobs, ("--shared-cache", str(cache)))
    if (first["executed"], second["executed"], second["shared_hits"], third["executed"]) != (count, 0, count, 0):
        raise RuntimeError("shared cache did not serve every result")
    if len({first["digests"], second["digests"], third["digests"]}) != 1:
        raise RuntimeError("shared cache changed an artifact")
    return [dict(first, phase="shared-publish"), dict(second, phase="shared-import"),
            dict(third, phase="shared-warm")]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--variant", action="append", required=True,
                        help="LABEL,ZIPCI,SMALL_PROFILE,BIG_PROFILE (repeat to compare)")
    parser.add_argument("--work", type=Path, required=True, help="new or empty private directory")
    parser.add_argument("--trials", type=int, default=5)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--only", action="append", choices=[*WORKLOADS, "concurrent", "shared"])
    parser.add_argument("--artifact-mib", type=int, default=128)
    parser.add_argument("--max-busy", type=float, default=0.25,
                        help="wait until at most this CPU fraction is in use before each sequence")
    parser.add_argument("--patience", type=int, default=1800,
                        help="seconds to wait for a calm host before measuring a sequence anyway")
    args = parser.parse_args()
    if args.trials < 1:
        parser.error("--trials must be at least 1")
    variants = []
    for text in args.variant:
        label, zipci, small, big = text.split(",")
        variants.append({"label": label, "zipci": str(Path(zipci).resolve(strict=True)),
                         "small": str(Path(small).resolve(strict=True)),
                         "big": str(Path(big).resolve(strict=True)),
                         "sha256": hashlib.file_digest(open(zipci, "rb"), "sha256").hexdigest()})
    args.work.mkdir(parents=True, exist_ok=True)
    if any(args.work.iterdir()):
        parser.error("--work must be empty")
    os.umask(0o077)
    chosen = args.only or [*WORKLOADS, "concurrent", "shared"]
    samples = []
    built = {}
    for name in WORKLOADS:
        if (name in chosen or (name == "restore" and {"concurrent", "shared"} & set(chosen))
                or (name == "artifact" and "shared" in chosen)):
            maker = WORKLOADS[name][0]
            built[name] = maker(args.work, args.artifact_mib) if name == "artifact" else maker(args.work)
            # A fetched checkout is packed. Loose objects would overstate Git costs.
            git(built[name][0], "repack", "-adq")
    for trial in range(1, args.trials + 1):
        order = variants if trial % 2 else variants[::-1]
        for name, (repo, phases) in built.items():
            for variant in order:
                rows = []
                bundle = WORKLOADS[name][1]
                calm = settle(args.max_busy, args.patience)
                scratch = args.work / "trial"
                if name in chosen:
                    scratch.mkdir()
                    rows += [dict(r, workload=name) for r in
                             sequence(variant, bundle, repo, phases, scratch, args.jobs)]
                    shutil.rmtree(scratch)
                if name == "restore" and "concurrent" in chosen:
                    scratch.mkdir()
                    rows.append(dict(concurrent(variant, repo, phases[0][1], scratch, args.jobs, 4,
                                                phases[0][2]), workload="concurrent"))
                    shutil.rmtree(scratch)
                if name in ("restore", "artifact") and "shared" in chosen:
                    scratch.mkdir()
                    rows += [dict(r, workload=f"shared-{name}") for r in
                             shared(variant, bundle, repo, phases, scratch, args.jobs)]
                    shutil.rmtree(scratch)
                for row in rows:
                    samples.append(dict(row, trial=trial, variant=variant["label"], host_busy=calm))
                print(f"trial {trial} {name} {variant['label']}: "
                      + " ".join(f"{r['phase']}={r['wall_ms']:.0f}" for r in rows), file=sys.stderr)
    shutil.rmtree(args.work / "repos")
    groups = {}
    for s in samples:
        groups.setdefault((s["workload"], s["phase"], s["variant"]), []).append(s)
    summary = []
    for (workload, phase, variant), rows in groups.items():
        walls = [r["wall_ms"] for r in rows]
        if len({r.get("digests") for r in rows}) != 1:
            raise RuntimeError(f"{workload} {phase}: artifacts differ between trials")
        phases = {}
        for r in rows:
            for name, cell in ((r.get("benchmark") or {}).get("phases") or {}).items():
                phases.setdefault(name, []).append(cell["us"] / 1000)
            for name, us in (r.get("guest_us") or {}).items():
                phases.setdefault("guest_" + name, []).append(us / 1000)
        summary.append({"workload": workload, "phase": phase, "variant": variant,
                        "executed": rows[0]["executed"], "median_ms": round(statistics.median(walls), 2),
                        "min_ms": min(walls), "max_ms": max(walls),
                        "retries": sum(r.get("retries", 0) for r in rows),
                        "host_busy_median": statistics.median(r["host_busy"] for r in rows),
                        "busy_samples": sum(r["host_busy"] > args.max_busy for r in rows),
                        "phase_median_ms": {n: round(statistics.median(v), 2)
                                            for n, v in sorted(phases.items())}})
    # Different builds must agree on every artifact, not only on speed.
    by_phase = {}
    for s in samples:
        if "digests" in s:
            by_phase.setdefault((s["workload"], s["phase"]), set()).add(s["digests"])
    if any(len(v) != 1 for v in by_phase.values()):
        raise RuntimeError("variants produced different artifacts")
    json.dump({"version": 1, "host": os.uname().release, "cpus": os.cpu_count(), "jobs": args.jobs,
               "trials": args.trials, "max_busy": args.max_busy,
               "variants": [{k: v[k] for k in ("label", "sha256")} for v in variants],
               "summary": summary, "samples": samples}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()

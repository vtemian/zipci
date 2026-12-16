"""Convert downloaded results and recorded run metadata to ZipCI comparison JSON."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import stat

HERE = Path(__file__).resolve().parent
SUITES = ("codec", "records")
HITS = {"cold": [], "change-1": ["records"], "warm": list(SUITES)}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def artifact(path, suite, toolchain):
    info = path.lstat()
    require(stat.S_ISREG(info.st_mode) and not info.st_mode & 0o111 and info.st_size < 1024,
            f"Invalid artifact {path}")
    data = path.read_bytes()
    record = json.loads(data)
    digest = record["sha256"]
    require(re.fullmatch(r"[a-f0-9]{64}", digest)
            and record == {"suite": suite, "sha256": digest, **toolchain},
            f"Invalid output for {suite}")
    # Reproduce src/wire.rs for one non-executable file.
    name = b"result.json"
    return sha(len(name).to_bytes(8, "little") + name
               + len(data).to_bytes(8, "little") + b"\0" + data)


def collect(report, evidence, root):
    toolchain = (HERE / "toolchain.json").read_bytes()
    require(report["version"] == 1 and report["provider"] == "zipci"
            and report["toolchain_sha256"] == sha(toolchain), "Use the matched ZipCI toolchain")
    require(evidence["provider"] in ("github-actions", "rwx"), "Unknown provider")
    samples = evidence["samples"]
    require(len(samples) == len(report["samples"]) > 0, "Sample count differs from ZipCI")
    scopes, ids, output = {}, set(), []
    for sample, local in zip(samples, report["samples"]):
        trial, phase, run_id = sample["trial"], sample["phase"], sample["run_id"]
        require(type(trial) is int and phase in HITS
                and all(sample[k] == local[k] for k in ("trial", "phase", "commit"))
                and sample["passed"] is True and local["passed"] is True,
                "Expected matching successful runs in ZipCI sample order")
        require(set(local["jobs"]) == set(SUITES)
                and sorted(sample["hits"]) == HITS[phase]
                and sorted(k for k, v in local["jobs"].items() if v["status"] == "hit") == HITS[phase],
                f"Unexpected cache hits for {phase}")
        scope = sample["scope"]
        require(re.fullmatch(r"[a-zA-Z0-9._-]{1,80}", scope)
                and scopes.setdefault(trial, scope) == scope and len(set(scopes.values())) == len(scopes),
                "Use one distinct cache scope per trial")
        require(re.fullmatch(r"[a-zA-Z0-9_-]{1,120}", run_id) and run_id not in ids, "Invalid run ID")
        ids.add(run_id)
        wall = sample["wall_ms"]
        require(type(wall) in (float, int) and math.isfinite(wall) and wall > 0, "Invalid elapsed time")
        hashes = {
            suite: artifact(root / run_id / suite / "result.json", suite, json.loads(toolchain))
            for suite in SUITES
        }
        digest = sha(json.dumps(hashes, sort_keys=True, separators=(",", ":")).encode())
        require(digest == local["output_sha256"], f"Different artifacts in run {run_id}")
        row = {k: sample[k] for k in ("trial", "phase", "run_id", "wall_ms", "passed", "commit")}
        output.append({**row, "output_sha256": digest})
    return {
        "version": 1, "provider": evidence["provider"], "hardware": evidence["hardware"],
        "toolchain_sha256": sha(toolchain), "workload_sha256": report["workload_sha256"],
        "samples": output,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("zipci", type=Path, help="ZipCI JSON report")
    parser.add_argument("evidence", type=Path, help="Metadata JSON alongside run ID directories")
    args = parser.parse_args()
    try:
        result = collect(json.loads(args.zipci.read_bytes()), json.loads(args.evidence.read_bytes()),
                         args.evidence.parent)
    except (OSError, KeyError, TypeError, ValueError, OverflowError) as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()

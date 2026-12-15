"""Convert reviewed GitHub Actions shell jobs to a ZipCI pipeline."""
import argparse
import json
import re
import shlex
import sys

import yaml


def allowed(mapping, fields):
    extra = mapping.keys() - set(fields.split())
    if extra:
        raise ValueError(f"manual migration required for {sorted(extra)}")


def selection(jobs, mappings):
    result = {}
    for pair in mappings:
        job, sep, path = pair.partition("=")
        if not sep or job not in jobs:
            raise ValueError(f"expected JOB=PATH for an existing job, got {pair!r}")
        if path != "." and (
            any(p.lower() in ("", ".", "..", ".git") for p in path.split("/"))
            or "\\" in path or not path.isprintable()
        ):
            raise ValueError(f"invalid input path {path!r}")
        result.setdefault(job, set()).add(path)
    return {name: sorted(paths) for name, paths in result.items()}


def migrate(workflow, baked, cache, mappings=(), cache_jobs=()):
    allowed(workflow, "name on concurrency jobs permissions")
    inputs = selection(workflow["jobs"], mappings)
    unknown = set(cache_jobs) - workflow["jobs"].keys()
    if unknown:
        raise ValueError(f"unknown cache jobs {sorted(unknown)}")
    result = []
    for name, job in workflow["jobs"].items():
        if not re.fullmatch(r"[a-zA-Z0-9_-]+", name):
            raise ValueError("invalid job identifier")
        allowed(job, "name runs-on timeout-minutes services steps needs env")
        if not job["runs-on"].startswith("ubuntu-"):
            raise ValueError("requires Linux runner")
        commands = ["export PATH=/opt/venv/bin:$PATH"] if baked else []
        for service, config in job.get("services", {}).items():
            if not baked or service not in ("postgres", "redis"):
                raise ValueError("supply a snapshot with the required services")
            print(f"{name}: verify snapshot service {config['image']} and ports", file=sys.stderr)
            commands.append("pg_isready -h 127.0.0.1" if service == "postgres" else "redis-cli ping | grep -qx PONG")
        for step in job["steps"]:
            allowed(step, "name run uses env with")
            if "uses" in step:
                action = step["uses"].split("@")[0]
                if action == "actions/checkout" and not step.get("with"):
                    continue
                if baked and action == "actions/setup-node":
                    version = step.get("with", {}).get("node-version", "")
                    if not re.fullmatch(r"[0-9]+[.][0-9]+[.][0-9]+", version):
                        raise ValueError("pin a full Node version in the guest")
                    commands.append(f'test "$(node --version)" = v{version}')
                    continue
                if baked and action in ("actions/setup-python", "astral-sh/setup-uv"):
                    print(f"{name}: verify snapshot provides {action} {step.get('with')}", file=sys.stderr)
                    continue
                raise ValueError(f"unsupported action {action}")
            command = step["run"].strip()
            if baked and command == "uv pip install --system -r dev-requirements.txt":
                commands.append("sha256sum --quiet -c /etc/zipci-dependencies")
                continue
            env = {**job.get("env", {}), **step.get("env", {})}
            if not all(re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*", key) for key in env):
                raise ValueError("invalid environment name")
            argv = ["env", *(f"{key}={value}" for key, value in env.items()), "bash", "-ec", command]
            commands.append(shlex.join(argv))
        needs = job.get("needs", [])
        if isinstance(needs, str):
            needs = [needs]
        if not any("run" in step for step in job["steps"]) or "${{" in str(job):
            raise ValueError(f"{name}: unresolved expression or empty job")
        paths = inputs.get(name, ["."])
        result.extend([f"[jobs.{name}]", f"inputs = {json.dumps(paths, ensure_ascii=False)}", f"needs = {json.dumps(needs)}",
                       f"cache = {json.dumps(cache or name in cache_jobs)}", f"timeout_secs = {60 * int(job.get('timeout-minutes', 360))}",
                       "command = " + json.dumps("\n".join(commands), ensure_ascii=False), ""])
    return "\n".join(result)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workflow", type=argparse.FileType())
    parser.add_argument("--baked", action="store_true", help="use reviewed Python, uv, dependencies and services in the snapshot")
    parser.add_argument("--input", action="append", default=[], metavar="JOB=PATH",
                        help="select one literal file or directory for a job, repeat for more inputs")
    caching = parser.add_mutually_exclusive_group()
    caching.add_argument("--cache", action="store_true", help="cache every deterministic job result")
    caching.add_argument("--cache-job", action="append", default=[], metavar="JOB",
                         help="opt an individual deterministic job into caching, repeat for more jobs")
    options = parser.parse_args()
    try:
        print(migrate(yaml.load(options.workflow, Loader=yaml.BaseLoader), options.baked, options.cache,
                      options.input, options.cache_job))
    except (ValueError, KeyError, yaml.YAMLError) as exc:
        parser.error(str(exc))

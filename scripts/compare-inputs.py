#!/usr/bin/env python3
"""Compare two fixed ZipCI pipelines against local first-parent Git history."""
import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tomllib


def changes(repo, rev, count):
    def git(*args):
        return subprocess.check_output(
            ["git", "-c", "protocol.allow=never", "-C", str(repo), *args],
            env=dict(os.environ, GIT_OPTIONAL_LOCKS="0", GIT_NO_REPLACE_OBJECTS="1",
                     GIT_NO_LAZY_FETCH="1"),
        )

    tip = git("rev-parse", "--verify", "--end-of-options", rev + "^{commit}").decode().strip()
    chain = git("rev-list", "--first-parent", f"--max-count={count+1}", tip).decode().splitlines()
    if len(chain) < 2:
        raise ValueError("need a commit and its first parent locally")
    for child, parent in zip(chain, chain[1:]):
        # A rename can invalidate both an old and a new selector. Preserve
        # filenames containing whitespace, including tabs and newlines.
        names = git("diff-tree", "-r", "--no-commit-id", "--name-only", "-z",
                    "--no-renames", "--no-ext-diff", "--no-textconv",
                    "--ignore-submodules=none", parent, child, "--")
        yield child, [name.decode() for name in names.split(b"\0") if name]


def job_inputs(name, spec, yaml_input):
    """Expand fixed case selectors before filtering on the generated job names."""
    if "discover" in spec:
        raise ValueError(f"{name}: discover can change the job set across commits. "
                         "Use explicit cases for a fixed input comparison.")
    inputs = spec.get("inputs", ["."] if yaml_input else None)
    if not isinstance(inputs, list):
        raise ValueError(f"{name}: expected an input list")
    if "cases" not in spec:
        yield name, inputs
        return
    cases = spec["cases"]
    if not isinstance(cases, list) or not cases:
        raise ValueError(f"{name}: expected a nonempty list of cases")
    for case in cases:
        if not isinstance(case, dict) or not isinstance(case.get("name"), str) or not case["name"]:
            raise ValueError(f"{name}: expected a named case")
        expanded = f"{name}__{case['name']}"
        extra = case.get("inputs", [])
        if not isinstance(extra, list):
            raise ValueError(f"{expanded}: expected a case input list")
        yield expanded, inputs + extra


class Projection:
    def __init__(self, path, prefix):
        data = path.read_bytes()
        self.digest = hashlib.sha256(data).hexdigest()
        yaml_input = path.suffix in (".yaml", ".yml")
        if yaml_input:
            try:
                import yaml
            except ImportError as exc:
                raise ValueError("YAML comparison requires PyYAML") from exc
            try:
                doc = yaml.safe_load(data)
            except yaml.YAMLError as exc:
                raise ValueError(f"{path}: invalid YAML") from exc
        else:
            doc = tomllib.loads(data.decode())
        jobs = doc.get("tasks" if yaml_input else "jobs") if isinstance(doc, dict) else None
        if not isinstance(jobs, dict):
            raise ValueError(f"{path}: expected a ZipCI pipeline")
        self.index = defaultdict(set)
        self.excluded = defaultdict(set)
        self.counts = {}
        self.any = self.all = 0
        for job, spec in jobs.items():
            if not isinstance(job, str) or not isinstance(spec, dict):
                raise ValueError(f"{path}: expected named jobs")
            for name, inputs in job_inputs(job, spec, yaml_input):
                if not name.startswith(prefix):
                    continue
                if name in self.counts or (name != job and name in jobs):
                    raise ValueError(f"{path}: duplicate expanded job {name}")
                self.counts[name] = 0
                excluded = spec.get("exclude_inputs", [])
                if not isinstance(excluded, list):
                    raise ValueError(f"{name}: expected an exclusion list")
                for item in excluded:
                    if (not isinstance(item, str) or item in inputs
                            or any(p in ("", ".", "..") for p in item.split("/"))
                            or name in self.excluded[item]):
                        raise ValueError(f"{name}: invalid or conflicting file exclusion")
                    self.excluded[item].add(name)
                for selector in inputs:
                    if not isinstance(selector, str) or (
                        selector != "." and any(p in ("", ".", "..") for p in selector.split("/"))
                    ):
                        raise ValueError(f"{name}: invalid input path")
                    self.index[selector].add(name)
        if not self.counts:
            raise ValueError(f"{path}: no jobs match the selected prefix")

    def record(self, paths):
        hits = set()
        for path in paths:
            omitted = self.excluded.get(path, set())
            selected = set(self.index.get(".", ()))
            # Ancestor lookup respects directory boundaries. Every job is
            # counted once per change even with overlapping selectors.
            while path:
                selected.update(self.index.get(path, ()))
                path = path.rpartition("/")[0]
            hits.update(selected - omitted)
        for name in hits:
            self.counts[name] += 1
        self.any += bool(hits)
        self.all += len(hits) == len(self.counts)
        return sorted(hits)

    def report(self):
        return dict(manifest_sha256=self.digest, jobs=len(self.counts),
                    changes_touching_any=self.any, changes_touching_all=self.all,
                    job_intersections=sum(self.counts.values()), by_job=self.counts)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--repo", type=Path, default=Path("."))
    parser.add_argument("--rev", default="HEAD")
    parser.add_argument("--count", type=int, default=100)
    parser.add_argument("--prefix", default="", help="select expanded job names starting with this string")
    parser.add_argument("--details", action="store_true", help="include matching jobs by commit")
    args = parser.parse_args()
    if not 1 <= args.count <= 10000:
        parser.error("--count must be between 1 and 10000")
    try:
        scopes = {key: Projection(getattr(args, key), args.prefix)
                  for key in ("baseline", "candidate")}
        out = {"scope": "Direct input overlaps only. Cache state, recipes, dependency outputs, "
                        "observed reads and runtime are outside this projection.",
               "requested_changes": args.count, "prefix": args.prefix}
        for n, (commit, paths) in enumerate(changes(args.repo, args.rev, args.count), 1):
            out.setdefault("revision", commit)
            out["first_parent_changes"] = n
            row = {key: scope.record(paths) for key, scope in scopes.items()}
            if args.details:
                out.setdefault("changes", {})[commit] = row
        out.update((key, scope.report()) for key, scope in scopes.items())
        print(json.dumps(out, indent=2, sort_keys=True))
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()

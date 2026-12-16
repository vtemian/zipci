"""Run one deterministic suite, or validate a restored result before reuse."""
import argparse
import json
import os
from pathlib import Path
import platform
import re
import runpy
import sys

HERE = Path(__file__).resolve().parent


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=["codec", "records"])
    parser.add_argument("--verify", action="store_true")
    args = parser.parse_args()
    if "MATCHED_TRIAL" in os.environ and not re.fullmatch(
        r"[a-zA-Z0-9._-]{1,80}", os.environ["MATCHED_TRIAL"]
    ):
        parser.error("Use a unique alphanumeric trial name")
    runtime = {"implementation": sys.implementation.name, "version": platform.python_version()}
    if runtime != json.loads((HERE / "toolchain.json").read_text()):
        parser.error(f"Runtime {runtime} does not match toolchain.json")
    suite = runpy.run_path(str(HERE / f"{args.suite}.py"))
    digest = suite["EXPECTED"] if args.verify else suite["check"]()
    if digest != suite["EXPECTED"]:
        raise AssertionError(f"{args.suite} produced unexpected digest {digest}")
    record = json.dumps(
        {"suite": args.suite, "sha256": digest, **runtime},
        sort_keys=True, separators=(",", ":"),
    )
    output = Path(os.environ["ZIPCI_OUT"]) / "result.json"
    data = (record + "\n").encode()
    if args.verify:
        if output.is_symlink() or output.read_bytes() != data:
            parser.error("Restored result does not match the selected suite")
    else:
        output.parent.mkdir(exist_ok=True, parents=True)
        with output.open("xb") as file:
            file.write(data)
    print(record)


if __name__ == "__main__":
    main()

"""Prove the conformance suite fails when the server is wrong.

    python conformance/check_sensitivity.py            # every mutant
    python conformance/check_sensitivity.py no-csp     # just some

For each mutant in ``mutants.py`` the suite's relevant files are run against a
deliberately broken reference server. A mutant that no test notices is a hole
in the contract kit, and this script exits non-zero.

It always starts with the ``identity`` mutant (the wrapper with no change)
over every file a mutant names, which must pass: otherwise a failure could be
caused by the wrapper rather than by the mutation.
"""

from __future__ import annotations

import os
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from mutants import MUTANTS  # noqa: E402


def run(mutant: str, files: list[str]) -> tuple[int, float, str]:
    env = {**os.environ, "CONFORMANCE_MUTANT": mutant}
    env.pop("TAILCAM_BIN", None)  # mutants exist only for the Python reference
    started = time.monotonic()
    result = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-x",
            "-p",
            "no:cacheprovider",
            *[str(HERE / name) for name in files],
        ],
        cwd=HERE.parent,
        env=env,
        capture_output=True,
        text=True,
    )
    tail = "\n".join(result.stdout.strip().splitlines()[-3:])
    return result.returncode, time.monotonic() - started, tail


def reference_version() -> tuple[int, int]:
    """The release of the Python reference installed here, as (major, minor)."""
    shown = subprocess.run(
        [sys.executable, "-c", "import tailcam; print(tailcam.__version__)"],
        capture_output=True,
        text=True,
    ).stdout.strip()
    major, minor = (shown.split(".") + ["0", "0"])[:2]
    return (int(major), int(minor)) if major.isdigit() and minor.isdigit() else (0, 0)


def main() -> int:
    wanted = sys.argv[1:] or [name for name in MUTANTS if name != "identity"]
    unknown = [name for name in wanted if name not in MUTANTS]
    if unknown:
        print(f"unknown mutants: {unknown}; choose from {sorted(MUTANTS)}", file=sys.stderr)
        return 2
    # A mutant of something newer than the reference installed here cannot
    # be noticed: the tests for it are skipped. It is named, and not run.
    installed = reference_version()
    for name in [name for name in wanted if MUTANTS[name].since > installed]:
        since = ".".join(str(part) for part in MUTANTS[name].since)
        print(f"not yet   {name:28s}        needs a {since} reference")
        wanted.remove(name)

    files = sorted({name for mutant in wanted for name in MUTANTS[mutant].caught_by})
    code, seconds, tail = run("identity", files)
    print(f"baseline (identity wrapper) over {len(files)} files: exit {code} in {seconds:.0f}s")
    if code != 0:
        print(tail)
        print(
            "The unmodified reference fails under the wrapper; mutant results would mean nothing."
        )
        return 1

    survivors = []
    for name in wanted:
        mutant = MUTANTS[name]
        code, seconds, tail = run(name, mutant.caught_by)
        # 1 = tests ran and failed. Anything else (0 = passed, 2+ = pytest
        # could not run) does not count as the suite noticing.
        caught = code == 1
        verdict = "caught  " if caught else "SURVIVED"
        print(f"{verdict}  {name:28s} {seconds:5.0f}s  {mutant.description}")
        if not caught:
            survivors.append(name)
            print("    " + tail.replace("\n", "\n    "))
    print(f"\n{len(wanted) - len(survivors)} of {len(wanted)} mutants caught")
    if survivors:
        print("Not noticed by the suite: " + ", ".join(survivors), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

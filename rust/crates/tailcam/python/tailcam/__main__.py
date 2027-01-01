"""``python -m tailcam ...``: hand over to the native program.

A service registered by TailCam 1.x starts ``python -m tailcam run``. After an
upgrade that command line is still what the system runs, so it has to work:
this replaces the Python process with the program, same arguments.
"""

from __future__ import annotations

import os
import subprocess
import sys
import sysconfig


def _is_program(path: str) -> bool:
    """A real executable, not a Python launcher script that would come back here."""
    try:
        with open(path, "rb") as handle:
            return handle.read(2) != b"#!"
    except OSError:
        return False


def find_native(name: str = "tailcam") -> str:
    """The path of the native program installed with this package."""
    exe = name + (".exe" if os.name == "nt" else "")
    folders = [os.path.dirname(sys.executable), sysconfig.get_path("scripts")]
    if os.name == "nt":
        folders.append(os.path.join(os.path.dirname(sys.executable), "Scripts"))
    try:
        user = sysconfig.get_preferred_scheme("user")  # Python 3.10+
    except AttributeError:
        user = "nt_user" if os.name == "nt" else "posix_user"
    try:
        folders.append(sysconfig.get_path("scripts", scheme=user))
    except KeyError:
        pass
    for folder in folders:
        if not folder:
            continue
        path = os.path.join(folder, exe)
        if os.path.isfile(path) and _is_program(path):
            return path
    raise FileNotFoundError(
        "The tailcam program is not installed beside this Python "
        f"(looked in {', '.join(f for f in folders if f)}). Reinstall TailCam."
    )


def main() -> None:
    try:
        native = find_native()
    except FileNotFoundError as error:
        sys.exit(str(error))
    arguments = [native, *sys.argv[1:]]
    if os.name == "nt":
        # Windows has no exec: wait for the program and pass its answer on.
        sys.exit(subprocess.call(arguments))
    os.execv(native, arguments)


if __name__ == "__main__":
    main()

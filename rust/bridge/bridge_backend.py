"""Builds the package that ``pip install <the main branch>`` installs.

Every TailCam 1.x node updates itself by pip-installing the zip of the main
branch into its own environment. Once main is TailCam 2 there is no Python
application left to install, so this backend turns that same command into
"put the native program here":

1. work out which release build this machine needs, and refuse in words if
   there is none (a processor or a C library that is too old);
2. download that build from the published release and check it against the
   release's SHA256SUMS;
3. run it once (``tailcam --version``); a program that cannot start on this
   machine ends the install here, before pip has changed anything;
4. write a wheel holding the program, as the ``tailcam`` command, and the few
   lines of Python that keep ``python -m tailcam`` and 1.x's updater working
   (``rust/crates/tailcam/python``).

Any failure is raised, which fails pip's build step: pip has not touched the
old install by then, so the node stays on the version it was running.

Standard library only (``certifi`` is used for its certificates when the
build environment has it). It runs on whatever Python a 1.x node has, so it
is written for 3.8 and newer.
"""

from __future__ import annotations

import base64
import hashlib
import io
import os
import platform
import re
import ssl
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

REPO = os.environ.get("TAILCAM_REPO", "factshin/tailcam")
# A folder or URL prefix holding SHA256SUMS and the release archives: a mirror,
# or a build of your own. The same variable the install scripts read.
RELEASE_BASE = os.environ.get("TAILCAM_RELEASE_BASE", "")
# A particular release instead of the latest one.
VERSION = os.environ.get("TAILCAM_VERSION", "")

HERE = Path(__file__).resolve().parent
# The Python that rides along; the same files the PyPI wheel carries.
SHIM = HERE.parent / "crates" / "tailcam" / "python"
OLDEST_GLIBC = (2, 28)
PROGRAMS = ("tailcam", "tailcam.exe", "tailcamw.exe")


class CannotInstall(Exception):
    """Why this machine is not getting TailCam 2, in words for the person."""


def say(message: str) -> None:
    # pip shows a build's stderr when the build fails, and with -v otherwise.
    print(f"tailcam: {message}", file=sys.stderr, flush=True)


# --- which build ------------------------------------------------------------------


def this_platform() -> str:
    """The release name for this machine, e.g. ``linux-arm64``."""
    system = {"linux": "linux", "darwin": "macos", "win32": "windows"}.get(sys.platform)
    if system is None:
        raise CannotInstall(f"TailCam 2 has no build for this system ({sys.platform}).")
    machine = platform.machine().lower()
    arch = {"x86_64": "x86_64", "amd64": "x86_64", "aarch64": "arm64", "arm64": "arm64"}.get(
        machine
    )
    if system == "linux":
        # A 64-bit kernel under 32-bit software (the 32-bit Raspberry Pi OS on
        # a Pi 4) reports a 64-bit processor. What matters is what can run
        # here, and this Python is the evidence.
        narrow = struct.calcsize("P") * 8 == 32
        if machine in ("armv7l", "armv8l") or (arch == "arm64" and narrow):
            arch = "armv7"
        elif machine == "armv6l":
            raise CannotInstall(
                "This processor (ARMv6: a Raspberry Pi Zero or Pi 1) is too old for "
                "TailCam 2. This node stays on TailCam 1.x."
            )
        elif narrow:
            raise CannotInstall(
                "TailCam 2 needs a 64-bit system on Intel and AMD processors, and this one "
                "runs 32-bit software. This node stays on TailCam 1.x."
            )
    if arch is None:
        raise CannotInstall(
            f"TailCam 2 has no build for this processor ({machine or 'unknown'}). "
            "This node stays on TailCam 1.x."
        )
    if system == "windows" and arch != "x86_64":
        raise CannotInstall("TailCam 2 has no build for Windows on ARM yet.")
    if system == "linux":
        check_c_library()
    return f"{system}-{arch}"


def check_c_library() -> None:
    name, version = platform.libc_ver()
    if name != "glibc":
        # No answer is not a refusal: the trial run of the program decides.
        return
    found = tuple(int(part) for part in re.findall(r"\d+", version)[:2])
    if len(found) == 2 and found < OLDEST_GLIBC:
        raise CannotInstall(
            f"This system is too old for TailCam 2: it has glibc {version}, and "
            f"{OLDEST_GLIBC[0]}.{OLDEST_GLIBC[1]} or newer is needed (Debian 10, Ubuntu 20.04, "
            "Raspberry Pi OS Buster or later). This node stays on TailCam 1.x."
        )


# --- the release ------------------------------------------------------------------


def _context() -> ssl.SSLContext:
    try:
        import certifi  # in the build environment when pyproject.toml asks for it
    except ImportError:
        return ssl.create_default_context()
    return ssl.create_default_context(cafile=certifi.where())


def fetch(source: str) -> bytes:
    """The bytes at a URL, or of a local file."""
    if not re.match(r"^https?://", source):
        return Path(source).read_bytes()
    request = urllib.request.Request(source, headers={"User-Agent": "tailcam-install"})
    problem: Exception = RuntimeError("no attempt made")
    for attempt in range(3):
        try:
            with urllib.request.urlopen(request, timeout=60, context=_context()) as reply:  # noqa: S310
                return reply.read()
        except urllib.error.HTTPError as error:
            if error.code in (401, 403, 404):
                raise CannotInstall(f"{source} is not there (HTTP {error.code}).") from error
            problem = error
        except (OSError, urllib.error.URLError) as error:
            problem = error
        time.sleep(2 * (attempt + 1))
    raise CannotInstall(f"Could not download {source}: {problem}")


def release_base() -> str:
    if RELEASE_BASE:
        return RELEASE_BASE.rstrip("/")
    if VERSION:
        return f"https://github.com/{REPO}/releases/download/v{VERSION.lstrip('v')}"
    # GitHub's name for "the newest published release". Drafts and
    # pre-releases are never it.
    return f"https://github.com/{REPO}/releases/latest/download"


def find_release(target: str) -> tuple[str, str, str]:
    """``(version, archive name, sha256)`` of the build for ``target``."""
    base = release_base()
    listing = fetch(f"{base}/SHA256SUMS").decode("utf-8", "replace")
    pattern = re.compile(
        r"^([0-9a-fA-F]{64})\s+\*?(tailcam-(.+)-" + re.escape(target) + r"\.tar\.gz)\s*$"
    )
    found = [match.groups() for match in map(pattern.match, listing.splitlines()) if match]
    if VERSION:
        found = [entry for entry in found if entry[2] == VERSION.lstrip("v")]
    if not found:
        raise CannotInstall(f"The TailCam release at {base} has no build for {target}.")
    digest, name, version = found[0]
    return version, name, digest.lower()


def download(target: str) -> tuple[str, dict[str, bytes]]:
    """The release's version and its programs, checked against the checksum list."""
    version, name, expected = find_release(target)
    base = release_base()
    if not RELEASE_BASE and not VERSION:
        # Named by "latest" a moment ago; fetch it by its own name, so a
        # release published in between cannot swap what the checksum is for.
        base = f"https://github.com/{REPO}/releases/download/v{version}"
    say(f"downloading TailCam {version} for {target}")
    archive = fetch(f"{base}/{name}")
    actual = hashlib.sha256(archive).hexdigest()
    if actual != expected:
        raise CannotInstall(
            f"Checksum mismatch for {name}: the release lists {expected}, the download is "
            f"{actual}. Nothing was installed."
        )
    programs: dict[str, bytes] = {}
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as tar:
        for member in tar:
            base_name = member.name.rsplit("/", 1)[-1]
            if member.isfile() and base_name in PROGRAMS:
                handle = tar.extractfile(member)
                if handle is not None:
                    programs[base_name] = handle.read()
    main = "tailcam.exe" if target.startswith("windows") else "tailcam"
    if main not in programs:
        raise CannotInstall(f"{name} does not contain the {main} program.")
    return version, programs


def prove_it_runs(version: str, programs: dict[str, bytes]) -> None:
    """Start the program once. One that cannot run here must not be installed."""
    main = "tailcam.exe" if "tailcam.exe" in programs else "tailcam"
    with tempfile.TemporaryDirectory(prefix="tailcam-bridge-") as folder:
        path = Path(folder) / main
        path.write_bytes(programs[main])
        path.chmod(0o755)
        try:
            done = subprocess.run(  # noqa: S603 - the program just verified
                [str(path), "--version"], capture_output=True, text=True, timeout=60, check=False
            )
        except (OSError, subprocess.SubprocessError) as error:
            raise CannotInstall(
                f"The TailCam {version} program does not start on this system ({error}). "
                "This node stays on the version it has."
            ) from error
    if done.returncode != 0 or version not in done.stdout:
        said = (done.stdout + done.stderr).strip() or f"status {done.returncode}"
        raise CannotInstall(
            f"The TailCam {version} program does not run on this system: {said}. "
            "This node stays on the version it has."
        )


# --- the wheel --------------------------------------------------------------------


def python_version(version: str) -> str:
    """A release version as Python spells it: ``2.0.0-alpha.1`` is ``2.0.0a1``."""
    match = re.match(r"^(\d+(?:\.\d+)*)(?:-(alpha|beta|rc)\.?(\d+))?$", version)
    if not match:
        return version
    number, stage, count = match.groups()
    if not stage:
        return number
    return number + {"alpha": "a", "beta": "b", "rc": "rc"}[stage] + count


def shim_files(version: str) -> dict[str, bytes]:
    files: dict[str, bytes] = {}
    for path in sorted(SHIM.rglob("*.py")):
        files[path.relative_to(SHIM).as_posix()] = path.read_bytes()
    if "tailcam/__init__.py" not in files or "tailcam/__main__.py" not in files:
        raise CannotInstall(f"The TailCam source tree is incomplete: nothing at {SHIM}.")
    # The version is the one actually fetched, whatever the tree was at.
    text, count = re.subn(
        r'(?m)^__version__\s*=\s*".*"$',
        f'__version__ = "{version}"',
        files["tailcam/__init__.py"].decode("utf-8"),
    )
    if count != 1:
        raise CannotInstall("The TailCam source tree is damaged: no version line in the package.")
    files["tailcam/__init__.py"] = text.encode("utf-8")
    return files


def write_wheel(folder: str, version: str, programs: dict[str, bytes]) -> str:
    pep = python_version(version)
    name = f"tailcam-{pep}-py3-none-any.whl"
    info = f"tailcam-{pep}.dist-info"
    entries: list[tuple[str, bytes, int]] = [
        (path, data, 0o644) for path, data in shim_files(version).items()
    ]
    # pip copies everything under .data/scripts into the environment's own
    # scripts folder: the program becomes the `tailcam` command.
    entries += [
        (f"tailcam-{pep}.data/scripts/{program}", data, 0o755)
        for program, data in sorted(programs.items())
    ]
    metadata = (
        "Metadata-Version: 2.1\n"
        "Name: tailcam\n"
        f"Version: {pep}\n"
        "Summary: TailCam: view any webcam from anywhere over Tailscale, with a web UI.\n"
        "Home-page: https://github.com/factshin/tailcam\n"
        "License: MIT\n"
        "Requires-Python: >=3.8\n"
    )
    wheel = (
        "Wheel-Version: 1.0\n"
        "Generator: tailcam-bridge\n"
        # Built on this machine for this machine, and never uploaded anywhere.
        "Root-Is-Purelib: true\n"
        "Tag: py3-none-any\n"
    )
    entries.append((f"{info}/METADATA", metadata.encode(), 0o644))
    entries.append((f"{info}/WHEEL", wheel.encode(), 0o644))
    record = []
    for path, data, _mode in entries:
        digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
        record.append(f"{path},sha256={digest},{len(data)}")
    record.append(f"{info}/RECORD,,")
    entries.append((f"{info}/RECORD", ("\n".join(record) + "\n").encode(), 0o644))

    with zipfile.ZipFile(Path(folder) / name, "w") as archive:
        for path, data, mode in entries:
            entry = zipfile.ZipInfo(path, date_time=(2020, 1, 1, 0, 0, 0))
            # pip unpacks this wheel the moment it is built; squeezing the
            # program into it would only be undone.
            entry.compress_type = zipfile.ZIP_STORED if mode == 0o755 else zipfile.ZIP_DEFLATED
            entry.external_attr = (stat.S_IFREG | mode) << 16
            archive.writestr(entry, data)
    return name


# --- what pip calls ---------------------------------------------------------------


def get_requires_for_build_wheel(config_settings: object = None) -> list[str]:
    return []


def build_wheel(
    wheel_directory: str, config_settings: object = None, metadata_directory: object = None
) -> str:
    try:
        target = this_platform()
        version, programs = download(target)
        prove_it_runs(version, programs)
        return write_wheel(wheel_directory, version, programs)
    except CannotInstall as error:
        say(str(error))
        raise SystemExit(f"tailcam: {error}") from error


def build_sdist(sdist_directory: str, config_settings: object = None) -> str:
    raise SystemExit(
        "tailcam: this tree installs a released build of the program and makes no source "
        "package. The PyPI package is built from rust/crates/tailcam."
    )

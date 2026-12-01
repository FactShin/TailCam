"""A 1.x node presses "update" and lands on the native program.

Every TailCam 1.x node updates the same way: its own updater runs
``pip install`` on the zip of the main branch, into the environment it is
running from, then re-registers its service and reads back the version. Those
nodes cannot be changed any more, so the main branch has to be something that
this exact procedure turns into a working TailCam 2.

This runs the procedure for real. A 1.x node makes a snapshot. Its updater,
unmodified except for where it downloads from, is pointed at a zip laid out as
the main branch will be, and at a release folder holding the build under
test. Then the command line 1.x registered its service with,
``python -m tailcam run``, is started again on the same folders: it must now
be the new program, on the same identity, with the snapshot still there.

It needs both implementations, like ``test_upgrade.py``. Not on Windows:
there 1.x hands the update to ``install.ps1``, which CI runs separately.
Source: src/tailcam/update.py, cli.py (``update``), service/installer.py.
"""

from __future__ import annotations

import hashlib
import os
import platform
import shlex
import site
import subprocess
import sys
import tarfile
import venv
import zipfile
from collections.abc import Callable
from pathlib import Path

import pytest
from harness.node import Node, command

REPO = Path(__file__).resolve().parent.parent
PYREF = Path(__file__).resolve().parent / "pyref.py"
BRIDGE = REPO / "rust" / "bridge"
SHIM = REPO / "rust" / "crates" / "tailcam" / "python"

# `tailcam update` as a 1.x node runs it, with the two addresses it would
# fetch from GitHub replaced: the zip of main, and the version main is at.
UPDATE = """
import sys
import tailcam
import tailcam.update as update
assert tailcam.__version__.startswith("1."), tailcam.__version__
update.ZIP_URL = sys.argv[1]
update.latest_version = lambda timeout=6.0: sys.argv[2]
from tailcam.cli import app
app(["update"])
"""


def release_name() -> str:
    system = {"linux": "linux", "darwin": "macos"}[sys.platform]
    machine = platform.machine().lower()
    arch = {"x86_64": "x86_64", "amd64": "x86_64", "aarch64": "arm64", "arm64": "arm64"}[machine]
    return f"{system}-{arch}"


def make_release(binary: Path, version: str, folder: Path) -> Path:
    """The build under test, packaged the way a release is."""
    folder.mkdir()
    package = f"tailcam-{version}-{release_name()}"
    archive = folder / f"{package}.tar.gz"
    # A test build is hundreds of megabytes; do not spend the test squeezing it.
    with tarfile.open(archive, "w:gz", compresslevel=1) as tar:
        tar.add(binary, arcname=f"{package}/tailcam")
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (folder / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n")
    return folder


def make_main_zip(path: Path) -> Path:
    """The main branch as GitHub will serve it: one folder, the tree inside."""
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
        top = "TailCam-main"
        for file in sorted((BRIDGE / "cutover").rglob("*")):
            if file.is_file():
                archive.write(file, f"{top}/{file.relative_to(BRIDGE / 'cutover').as_posix()}")
        archive.write(BRIDGE / "bridge_backend.py", f"{top}/rust/bridge/bridge_backend.py")
        for file in sorted(SHIM.rglob("*.py")):
            archive.write(file, f"{top}/rust/crates/tailcam/python/{file.relative_to(SHIM)}")
    return path


def make_environment(folder: Path) -> Path:
    """A 1.x node's own Python environment: the reference, and room to change it."""
    venv.EnvBuilder(with_pip=True).create(folder)
    python = folder / "bin" / "python"
    purelib = subprocess.run(
        [str(python), "-c", "import sysconfig; print(sysconfig.get_path('purelib'))"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    # The reference is installed for the Python running this suite. Borrow it
    # rather than install it again: everything that Python can import, this
    # environment can too, after its own packages.
    lines = [f"import site; site.addsitedir({folder!r})" for folder in site.getsitepackages()]
    (Path(purelib) / "reference.pth").write_text("\n".join(lines) + "\n")
    return python


def run(arguments: list[str], **options: object) -> subprocess.CompletedProcess[str]:
    return subprocess.run(arguments, capture_output=True, text=True, timeout=600, **options)  # type: ignore[call-overload]


@pytest.mark.v2
@pytest.mark.both
@pytest.mark.skipif(sys.platform == "win32", reason="1.x on Windows updates through install.ps1")
def test_the_1x_updater_lands_on_the_native_program(
    make_node: Callable[..., Node], tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    build = command()
    if len(build) != 1 or not Path(build[0]).is_file():
        pytest.skip("the build under test is not a single program file")
    binary = Path(build[0])
    version = run([str(binary), "--version"]).stdout.split()[-1]
    release = make_release(binary, version, tmp_path / "release")
    main_zip = make_main_zip(tmp_path / "main.zip")
    python = make_environment(tmp_path / "environment")
    quoted = shlex.quote(str(python))

    # -- the node on 1.x ----------------------------------------------------------
    node = make_node("bridge", start=False)
    monkeypatch.setenv("TAILCAM_BIN_BRIDGE", f"{quoted} {shlex.quote(str(PYREF))}")
    node.start()
    assert node.system()["version"].startswith("1.")
    identity = node.system()["node_id"]
    camera = node.camera_id()
    snapshot = node.client.post(f"/api/cameras/{camera}/snapshot", expect=200).json()["media_id"]
    picture = node.client.get(f"/media/{snapshot}/file", expect=200).content
    node.stop()

    # -- its own updater ------------------------------------------------------------
    home = tmp_path / "home"
    home.mkdir()
    updated = run(
        [str(python), "-c", UPDATE, str(main_zip), version],
        env={
            **os.environ,
            "HOME": str(home),
            "TAILCAM_RELEASE_BASE": str(release),
            "PIP_DISABLE_PIP_VERSION_CHECK": "1",
        },
        cwd=tmp_path,
    )
    said = updated.stdout + updated.stderr
    assert updated.returncode == 0, said
    # 1.x's own words for success: it read the new version back from disk.
    assert f"Updated to {version}." in said, said

    # -- what is in the environment now ----------------------------------------------
    program = python.parent / "tailcam"
    assert program.read_bytes() == binary.read_bytes(), "the command is the released program"
    for line in (
        run([str(program), "--version"]),
        # How a service registered by 1.x starts.
        run([str(python), "-m", "tailcam", "--version"]),
    ):
        assert line.returncode == 0, line.stderr
        assert line.stdout.split()[-1] == version

    # -- the same service command line, on the same folders ---------------------------
    monkeypatch.setenv("TAILCAM_BIN_BRIDGE", f"{quoted} -m tailcam")
    node.start()
    assert node.system()["version"] == version
    assert node.system()["node_id"] == identity, "the node kept its identity"
    assert node.camera_id() == camera
    assert node.client.get(f"/media/{snapshot}/file", expect=200).content == picture


@pytest.mark.v2
@pytest.mark.both
@pytest.mark.skipif(sys.platform == "win32", reason="1.x on Windows updates through install.ps1")
def test_an_update_that_cannot_work_leaves_1x_as_it_was(tmp_path: Path) -> None:
    """A download that does not match its checksum: pip fails, nothing changed."""
    build = command()
    if len(build) != 1 or not Path(build[0]).is_file():
        pytest.skip("the build under test is not a single program file")
    binary = Path(build[0])
    version = run([str(binary), "--version"]).stdout.split()[-1]
    release = make_release(binary, version, tmp_path / "release")
    archive = next(release.glob("*.tar.gz"))
    archive.write_bytes(archive.read_bytes()[:-2000])
    main_zip = make_main_zip(tmp_path / "main.zip")
    python = make_environment(tmp_path / "environment")
    home = tmp_path / "home"
    home.mkdir()

    updated = run(
        [str(python), "-c", UPDATE, str(main_zip), version],
        env={
            **os.environ,
            "HOME": str(home),
            "TAILCAM_RELEASE_BASE": str(release),
            "PIP_DISABLE_PIP_VERSION_CHECK": "1",
        },
        cwd=tmp_path,
    )
    said = updated.stdout + updated.stderr
    assert updated.returncode != 0, said
    assert "Checksum mismatch" in said, said
    assert "pip install failed" in said, said
    # Still 1.x, still whole: the application imports and says who it is.
    still = run([str(python), "-c", "import tailcam.cli, tailcam; print(tailcam.__version__)"])
    assert still.returncode == 0, still.stderr
    assert still.stdout.strip().startswith("1.")

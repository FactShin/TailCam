# The bridge: how a 1.x node becomes a 2.x node

Every installed TailCam 1.x node updates itself the same way, and none of them can be changed any
more. So the plan is not to teach old nodes a new trick. It is to make the main branch something
their existing procedure turns into a working TailCam 2.

## What a 1.x node does when it updates

From `src/tailcam/update.py` and the `update` command in `src/tailcam/cli.py`:

| Step | Linux and macOS | Windows |
|---|---|---|
| Is there something newer? | Reads `__version__` out of `main/src/tailcam/__init__.py`. | The same. |
| Install it | `pip install --upgrade` on the zip of the main branch, into the environment it runs from. | Runs `main/install.ps1`. |
| Restart | Imports `tailcam.service.installer` (from the package pip just installed) and re-registers the service. The service's command line is `python -m tailcam run`. | The installer does it. |
| Check | Imports `tailcam` in a fresh Python and reads `__version__` back. | Nothing. |

## What the main branch gives it

| What 1.x asks for | What it gets | Where it lives |
|---|---|---|
| `main/src/tailcam/__init__.py` | One line that matters: the version of the latest release. | `cutover/src/tailcam/__init__.py` |
| `pip install <zip of main>` | A project with its own small build step, `bridge_backend.py`. It works out which release build the machine needs, downloads it, checks it against the release's `SHA256SUMS`, **runs it once**, and only then builds a package holding the program as the `tailcam` command. | `cutover/pyproject.toml`, `bridge_backend.py` |
| `import tailcam.service.installer` | Three small functions that hand the job to the program: `tailcam install-service` rewrites the service to start the program directly, under the same name. | `../crates/tailcam/python/tailcam/service/installer.py` |
| `python -m tailcam run` | Replaces itself with the program, same arguments. | `../crates/tailcam/python/tailcam/__main__.py` |
| `import tailcam; tailcam.__version__` | The version that was actually installed. | `../crates/tailcam/python/tailcam/__init__.py` |
| `main/install.ps1`, `main/install.sh` | The native installers, which upgrade a 1.x install in place. | `../install/` |

The same few lines of Python ride in the PyPI wheel, so a node that was installed with
`pip install tailcam` and upgrades that way keeps a working service too.

## What cannot go wrong, and why

pip builds a package before it removes the old one. Everything that can fail here fails inside the
build: no build for this machine (a Pi Zero or Pi 1, 32-bit Intel, glibc older than 2.28), GitHub unreachable, a
download that does not match its checksum, a program that does not start. In each case pip stops,
says why, and the node is exactly as it was: still on 1.x, still running. `conformance/test_bridge.py`
holds both halves: the update that works, and the one that must not half-happen.

The node's Python environment is left in place with everything in it. TailCam 2 does not need it to
run; its optional Python add-on finds it beside the program and uses it, so HomeKit, training and
plugins that were installed under 1.x keep working without reinstalling anything.

## What is checked, and how

`conformance/test_bridge.py` runs the real thing: a 1.x node makes a snapshot; its own `update`
command (unmodified, with only the two download addresses pointed at local files) installs from a
zip laid out as the main branch will be; `python -m tailcam run` is started again on the same folders
and must now be the new program, with the same identity and the snapshot still there. CI runs it on
every push, with `test_upgrade.py`.

Not checked from here: the same update on a machine with a registered systemd or launchd service,
and on Windows (where the path is `install.ps1`, which CI does run). Those are on the hardware
checklist.

## Cutover, with this in place

No separate "bridge release" of 1.x is needed: every 1.x version already does the right thing.

1. Publish 2.0.0: push the tag, check the draft release the workflow makes, publish it. Upload the
   wheels to PyPI.
2. Replace the tree on the main branch in one commit:
   - `cutover/pyproject.toml` becomes the top-level `pyproject.toml`;
   - the Python application under `src/tailcam/` goes, and `cutover/src/tailcam/__init__.py` takes
     the place of its `__init__.py` (with the released version; `rust/crates/tailcam/tests/packaging.rs`
     fails if it disagrees with the workspace). Three folders there are not Python and stay, because
     the program is built from them: `web/spa` (the dashboard build), `web/static` and
     `desktop/assets`. So do `contract/` and `marketplace/` at the top;
   - `tests/` (the Python unit tests) goes with the application. `conformance/` stays: it is the
     suite the program is held to. Its two tests that need a 1.x node to compare against
     (`test_upgrade.py`, `test_bridge.py`) then get theirs from `pip install 'tailcam<2'`;
   - a copy of `rust/install/install.sh` replaces both `install-linux.sh` and `install-macos.sh` (the
     addresses people have written down keep working, and so do the 1.x options `--ref` and
     `--desktop`), `rust/install/install.ps1` replaces `install.ps1`, `rust/Dockerfile` and
     `rust/docker-compose.hub.yml` replace the top-level ones;
   - copies, not moves: the manual inside the released program gives the `rust/install/` addresses;
   - `install-docker.sh` and the three uninstall scripts stay: they work on the image and on
     the files a native install leaves, but read them once against a real install first;
   - `marketplace/index.json` stays where it is: nodes read it from there.
3. Run `tailcam update` on one 1.x node of each kind you have before telling anyone.

Step 1 must come first. If the tree is replaced while no release is published, a 1.x node that
tries to update finds nothing to download; its update fails cleanly and it tries again next time,
but nothing moves until the release exists.

After cutover, each release bumps the version in that one file under `src/tailcam/`, so 1.x nodes
that are still out there see that there is something to move to. What they install is always the
latest published release, whatever that file says.

## Trying it

```bash
cargo build -p tailcam
# package the build as a release folder (tailcam-<version>-<platform>.tar.gz and SHA256SUMS), then:
TAILCAM_RELEASE_BASE=/path/to/that/folder pip install ./rust/bridge
```

`TAILCAM_RELEASE_BASE` (a folder or URL prefix), `TAILCAM_VERSION` and `TAILCAM_REPO` mean what they
mean to the install scripts.

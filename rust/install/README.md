# Installers for the native build

| File | For |
|---|---|
| `install.sh` | Linux and macOS |
| `install.ps1` | Windows |
| `ci-check.sh`, `ci-check.ps1` | Run the installer for real against a local build; CI does this on all three systems |

Each installer downloads the release archive for the machine, checks it against the release's
`SHA256SUMS`, and refuses anything that does not match. It then puts the program in place, runs
`tailcam setup`, registers the background service, and waits until the server answers.

An existing TailCam is upgraded in place. Recordings, settings, the database and the service's name
are kept. The previous program is held until the new service has answered, and put back if it does
not. A 1.x install's Python environment is left where it is: TailCam 2 does not need it to run, and
its optional Python add-on uses it, so HomeKit, model training and your own plugins keep working
without reinstalling anything (`tailcam addon status`).

The Linux builds need glibc 2.28 or newer: Debian 10, Ubuntu 20.04, Raspberry Pi OS "Buster", RHEL 8
and everything after them. There are three: 64-bit Intel/AMD, 64-bit ARM, and 32-bit ARM (ARMv7:
the 32-bit Raspberry Pi OS on a Pi 2 or newer; the installer picks it when the system is 32-bit even
on a 64-bit Pi). The release workflow builds each for exactly that C library and fails if the
program asks for more; the installer checks the machine before it touches anything and says so in
words. A Pi Zero or Pi 1 (ARMv6) and 32-bit Intel are not served. Alpine (musl) is served by the
Docker image.

Until 2.0 is released, the scripts at the top of the repository still install TailCam 1.x, and
these are not yet what `curl ... | bash` fetches. To try a build of your own:

```bash
cargo build --release -p tailcam
# package target/release/tailcam as tailcam-<version>-<platform>.tar.gz with a SHA256SUMS beside it
TAILCAM_RELEASE_BASE=/path/to/that/folder bash rust/install/install.sh --version <version>
```

`ci-check.sh` does exactly that packaging, into a scratch home directory.

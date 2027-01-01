# Hardware checklist

Everything in the Rust build is tested against the test camera and against Python 1.10 nodes, on
Linux, in CI. What cannot be tested there is anything that needs a real device, a real service
manager or a real account. This is that list, in the order worth doing it.

Each item says what to do, what you should see, and what to send back if you do not.

## Before you start

**The easy way:** on the pull request, add the label `binaries`. About fifteen minutes later the
run under Actions › rust-binaries has a download for Linux (x86-64, 64-bit ARM and 32-bit ARM),
macOS (Apple silicon and Intel) and Windows. Unpack it and use the `tailcam` inside wherever the
steps below say `./target/release/tailcam`.

On a Raspberry Pi, `getconf LONG_BIT` says which one you need: `64` is `linux-arm64`, `32` is
`linux-armv7` (the 32-bit Raspberry Pi OS, even on a Pi 4). The 32-bit build has passed the whole
conformance suite under emulation, and has never run on a real Pi: if you have one on the 32-bit
OS, sections 1 to 4 on it are the most valuable thing on this list.

**Or build it yourself** on the machine you are testing (Rust from <https://rustup.rs>). Either
way you need `ffmpeg` on the PATH for recordings:

```bash
git fetch origin claude/rust-conversion-strategy-ken81r
```

```bash
git checkout claude/rust-conversion-strategy-ken81r
```

```bash
cd rust && cargo build --release -p tailcam
```

The binary is `rust/target/release/tailcam`. The first build takes several minutes.

**Do not point it at your real data yet.** Give it its own folders so your 1.10 install is untouched:

```bash
export TAILCAM_DATA_DIR=~/tailcam-rust-test/data TAILCAM_CONFIG_DIR=~/tailcam-rust-test/config
```

```bash
./target/release/tailcam run --port 8090
```

Then open <http://localhost:8090/>.

If anything below fails, the most useful thing to send is the last 50 lines the server printed and
the output of `./target/release/tailcam doctor`.

## 1. A USB camera on Linux or a Raspberry Pi

This is the most important one: the Linux camera code has never run on a physical camera.

| Do | Expect |
|---|---|
| Plug in one webcam, start the server, open the dashboard. | The camera is listed, online within a few seconds, and the picture is live. |
| Open the camera's page and look at **Capture**. | "delivering MJPG" at the size you asked for. |
| Look at **Picture**. | The camera's own controls (brightness, exposure, white balance, focus if it has them), each with a sensible range. |
| Switch an "auto" control to manual (exposure is the usual one) and move its slider. | The picture changes. The manual slider was greyed out with "held by an automatic mode" until you switched. |
| Press **reset** on a control. | It returns to the device's own value. |
| Unplug the camera, wait ten seconds, plug it back in. | It goes offline, then comes back by itself within about half a minute, with your control settings applied again. |
| Change **Resolution** to something the list offers. | The picture reopens at the new size. |
| Set **Picture source** to Uncompressed. | Still a picture; "delivering YUYV". Probably a lower frame rate at 1080p. |

What to send back if a control does nothing: the output of

```bash
curl -s http://localhost:8090/api/v2/nodes/local/cameras//dev/video0/capabilities
```

## 2. Two cameras on one USB bus (Raspberry Pi)

| Do | Expect |
|---|---|
| Plug two webcams into one Pi, both at 720p. | Both online. If one says "running at 640x480: 1280x720 refused (USB bandwidth?)", that is the designed fallback, not a failure. |

## 3. The built-in detector

| Do | Expect |
|---|---|
| With detection on (the default), open **AI Studio**. | "Built-in detector" shows Downloading with a moving bar, then Ready. The model is about 23 MB. |
| Open a camera page with a person or a cup in view. | A labelled box, within a second or two. |
| In AI Studio, pick a camera under "Try it on a live frame" and press **Run check**. | What it found and how many milliseconds it took. On a laptop expect 50 to 200 ms; on a Pi 4, more than a second (send the number). |
| On the camera page, raise "Only show boxes at least this sure" to 90%. | Weak boxes disappear for that camera only. |

If the download fails, AI Studio shows the reason and a next step. Send that text.

## 4. Recording and motion

| Do | Expect |
|---|---|
| Press **Record**, wait ten seconds, press **Stop**, open the Gallery. | A clip that plays and is the right length. |
| Turn **Motion** on for a camera and walk past. | An event in Events with a thumbnail, a clip and a label. |

## 5. Your existing install (after the above works)

Copy your real data and config folders, never the originals:

```bash
cp -a ~/.local/share/tailcam ~/tailcam-rust-test/data-copy && cp -a ~/.config/tailcam ~/tailcam-rust-test/config-copy
```

Those are the Linux locations. On macOS both folders are `~/Library/Application Support/TailCam`;
on Windows they are `%LOCALAPPDATA%\TailCam` and `%APPDATA%\TailCam`.

Start the Rust binary on the copies. Expect every camera name, setting, recording, event and
timelapse you had. If anything is missing, that is the most valuable bug you can find.

## 6. In a fleet with 1.10 nodes

| Do | Expect |
|---|---|
| Run the Rust binary as a camera node next to your Python hub. | The hub lists its cameras, shows them live, and can record from them. |
| Open the Rust node's dashboard. | Cameras on the Python nodes are listed and viewable. Their new settings sections are absent (those nodes are on 1.x), and the older controls show instead. |

## 7. Alerts and Home Assistant

| Do | Expect |
|---|---|
| Settings › Notifications: paste a Discord webhook, press **Send test**. | The test message arrives. |
| The same for Telegram, if you use it. | The same. |
| Settings › Integrations: enter your MQTT broker and enable Home Assistant. | "Connected", and each camera appears in Home Assistant with a motion sensor and a connectivity sensor. Existing entities are reused, not duplicated. |

## 8. Running as a service

Only on a machine you are happy to experiment on.

| Do | Expect |
|---|---|
| `tailcam install-service`, then reboot. | The server is running after the reboot. On Windows, no console window appears. |
| `tailcam status`, `tailcam stop`, `tailcam start`. | Each does what it says. |
| `tailcam uninstall-service`. | The service is gone; your data is untouched. |

## 9. A camera on Windows or macOS

Written but never run on a real camera, so this is as valuable as item 1.

| Do | Expect |
|---|---|
| Start the server with a webcam attached (on a Mac, the built-in one counts). | On macOS, a prompt asking to allow camera access the first time. Allow it, then press **Re-scan** on the dashboard. Until the builds are signed with a Developer ID, expect the same prompt again after each update, and say if it does *not* appear when the service runs in the background (then the camera stays dark until `tailcam run` is started once from a terminal). |
| Open the dashboard. | The camera is listed under its own name, online, with a live picture in the right colours. |
| Look at **Capture** on the camera page. | "delivering MJPG" on most USB webcams; built-in Mac cameras deliver uncompressed. |
| Look at **Picture**. | The controls the system reports. Move one; the picture changes. |
| Record ten seconds and play it back. | A clip of the right length. |

If the picture is green, purple or striped, send a snapshot and the "delivering" line: that is a
pixel-format mix-up I can fix from that information alone.

## 10. HomeKit and your own plugins (only if you use them)

Both run in the optional Python add-on. The bridge has been run against the real HAP-python
library here (it starts, hands out a setup code and QR, and comes back after its process is
killed), but nothing here has an iPhone to pair with.

| Do | Expect |
|---|---|
| `tailcam addon status` | The Python it found, and which parts are installed. |
| `tailcam addon install homekit` | A private environment under the data directory, with HAP-python in it. Nothing else on the machine changes. |
| Open **Settings → Integrations** within a minute. | The HomeKit switch is no longer greyed out. Turn it on: a setup code and a QR code appear. |
| In the Home app: **+ → Add Accessory → More options**, scan the QR. | The bridge pairs, and each camera appears as a tile with a still picture. |
| Open a camera tile. | Live video within a few seconds (this needs `ffmpeg` on the node). |
| If you have a plugin of your own in the plugins folder: open **Settings → Plugins**. | It is listed as loaded, and what it contributes (a channel, a provider) is in the lists. If it imports something the add-on's Python lacks, the page says which module. |

## 11. Training and active learning (only if you use them)

Training and Label Studio were run for real in the build environment (a model trained through the
API and used to label motion; frames reviewed in a Label Studio server and synced back). The two
vision-language models were not: their weights could not be downloaded there.

| Do | Expect |
|---|---|
| `tailcam addon install training`, then open **AI Studio → Training**. | The engine is shown as installed, with your device (`cuda`, `mps` or `cpu`). On a node upgraded from 1.x with training already installed, this works with no install step. |
| Collect a few dozen samples, label them, start a run. | The run moves through preparing and training, epoch by epoch, to complete, and a model appears under **Models**. |
| Activate the model. | **AI Studio** says event labels come from your own model, and new motion events carry its labels. |
| `tailcam addon install florence2`, choose Florence-2 as the labeling model in **Active Learning**, start a session. | The first frame takes a while (the model downloads and loads); after that, boxes for what it sees. If it fails to load, the page says why. |
| The same with `qwen-vl`, if you use it. | As above. Fine-tuning Qwen needs an NVIDIA GPU and Unsloth, as in 1.x. |

## 12. The update a 1.x node will run (before cutover, on one spare node)

This is the path every installed node takes at cutover: its own `tailcam update`. The procedure has
been run for real in the build environment against a node with no registered service; what is left
to see is a node with one. It needs a published 2.x release (a pre-release will do if you name it).

| Do | Expect |
|---|---|
| On a spare 1.x node with its service running, from a checkout of this branch: `TAILCAM_VERSION=<the release> ~/.local/share/tailcam/venv/bin/pip install --no-cache-dir --upgrade ./rust/bridge` | pip downloads the build for the machine, checks it, runs it once and installs it. Nothing else has changed yet: the old service is still running 1.x. |
| `tailcam --version`, then `~/.local/share/tailcam/venv/bin/python -m tailcam --version` | Both give the 2.x version. |
| `tailcam install-service` (what the 1.x updater does next) | The service comes back on the native program, under the same name; the dashboard shows the same cameras, recordings and settings. `systemctl --user cat tailcam` (or the launchd plist) now starts the program directly. |
| On a Raspberry Pi Zero or Pi 1, or a system older than Debian 10 / Ubuntu 20.04, run the same `pip install`. | pip stops with a sentence saying why, and the node is still on 1.x and still running. |

## 13. Smart alerts, your phone, people (new in 2.0)

None of this has met a real phone, a real face on a real camera, or a real vision model: the
build environment has none of them. Do it on the test node from section 1, with a camera that can
see you. The manual page "Smart alerts & people" in the dashboard's Docs explains each setting.

| Do | Expect |
|---|---|
| Settings › Smart alerts: switch it on. Read the line under the title. | It says what will look at the motion (the built-in detector, unless you set up something else) and for what (`person`). |
| Settings › Phone alerts: **Suggest one**, **Save**. Install the ntfy app on your phone and subscribe to the address shown. Press **Send test**. | The test arrives on the phone within a couple of seconds. |
| Switch motion on for the camera and walk into view. Time it. | One alert on the phone, with a picture of you in frame (not an empty doorway), a second or two after you appear. On a Raspberry Pi doing its own detecting it takes longer: note how long. Tapping it opens the Events page. |
| Wave something that is not a person in front of the camera (a towel on a stick does it), out of view yourself. | No alert. Events lists it as **unconfirmed**. |
| Events: click the thumbnail of the confirmed event. | The full-size frame opens. With a storage policy naming another computer, Storage › Content on that computer lists it as analysis evidence. |
| People: **Switch on**. Wait for the banner to say it is ready (it downloads about 37 MB once). Add yourself and two or three photos. | Each photo is accepted, or refused with a sentence saying no face was found. |
| **Try a photo** with a different picture of you, then with one of someone else. | Your name with a percentage; "Unknown person" for the other. |
| Walk into view facing the camera, then again facing away. | Facing: the alert is titled with your name. Away: "Unknown person" or just "Person". Note how far from the camera it stops recognising you: that distance is the useful number. |
| Have someone not enrolled walk in. Then name their face under **Who is this?** and have them walk in again. | First "Unknown person" and one face waiting; after naming, their name. |
| If you run a vision model (AI Studio › setup): Settings › Smart alerts › **Say what they are doing**. Walk in and do something specific (open a drawer, sit down). | A few seconds after the first alert, a second one with a sentence about it; Events shows the sentence. Judge the sentence: if it is vague, try a larger model and press **Describe** on the same event to compare. |
| AI Studio: read the three lines under "Smart alerts". | Each is green, or says exactly what it is waiting for. |
| Switch Smart alerts off again. | Events are labelled and alerted as in 1.10. |

## 14. Home Assistant and Apple Home without settings (1.11's features, only if you use them)

The link to Home Assistant has been walked end to end here against a real Home Assistant
(2026.2.3), but on the same computer as TailCam: approval in a browser, the camera's picture
through Home Assistant, both sensors, motion, a rename, a deleted camera, both sides restarted,
disconnect. What that cannot show is a home network, so that part is yours. Apple Home still
has not met an iPhone.

| Do | Expect |
|---|---|
| Install 2.0 on a node with the installer, on a network with your Home Assistant. Read its last lines. | It says what it opened in the firewall for the local network, or the one command to run if it could not. Nothing is opened to the internet. |
| `tailcam homeassistant` | Your Home Assistant by name and address, found by itself. If not: note whether it is on another network segment or Wi-Fi band. `tailcam homeassistant http://<address>:8123` must work either way. |
| Settings › Integrations › Home Assistant: **Connect**. Log in on Home Assistant's page. | You come back to TailCam, and within a minute it says **Connected** and lists each camera as added. |
| In Home Assistant: open a camera. | A live picture. Under the TailCam device: a motion and an online sensor per camera. |
| The same page in TailCam: read how Home Assistant reaches the pictures. | With Home Assistant on another computer and no Tailscale there: "over your local network". This is the password-protected feed on port 8089, which nothing here could reach from outside. If the picture stays empty, run `tailcam network-setup --check` and note what it says. |
| Walk in front of a camera with motion on. | The motion sensor turns on within a second or two, and back after a while. |
| Rename a camera in TailCam. | Its name and its two sensors' names follow in Home Assistant within a minute. A name you changed in Home Assistant yourself is left alone. |
| Restart the node, then restart Home Assistant. | **Connected** again both times without approving again. While the node is off, its online sensors are off. |
| **Disconnect**, with "remove from Home Assistant" ticked. | The cameras, the device and its sensors are gone from Home Assistant. |
| If your Home Assistant is reached over https (Nabu Casa, a reverse proxy): connect to that address. | The same. This has not been tried anywhere. |
| On a node with Python 3.9 or newer: after the installer, `tailcam homekit`. | A setup code, with no setting touched. Pair as in section 10. On a node with no Python the installer said so in one sentence and went on. |
| A node that was paired with Apple Home under 1.10 or 1.11, after the update. | Still paired, cameras still in their rooms. |

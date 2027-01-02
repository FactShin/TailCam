# Jarvis voice assistant

Jarvis is an optional assistant you talk to from your phone. It hears you, sees through
the phone's camera and answers out loud. It can also look through your TailCam cameras,
tell you what moved, start and stop a recording, keep notes and search the web. Ask it
"Is the garage door shut?" and it goes and looks.

It is a program of its own, next to TailCam. Until you add it, none of it is installed
and none of it runs.

> **It uses OpenAI, and it costs money.** While you talk to it, your voice and the phone's camera picture go to OpenAI, on your own API key, for about 7 US cents a minute. Jarvis stops at 15 minutes a session and 5 dollars a day. You can change both.

It is new and experimental. So far it has been tested against stand-ins for OpenAI and
Anthropic, not with real accounts.

## What you need

- **A computer with TailCam 1.11.0 or newer**, installed the normal way, not in Docker. It needs no screen: everything below works over SSH. It has to be on and awake when you want to talk.
- **An OpenAI API key with credit on the account.** Make one at [platform.openai.com/api-keys](https://platform.openai.com/api-keys) and add credit under Billing there. A ChatGPT plan can't pay for the voice.
- **[Tailscale](tailscale) on that computer and on the phone**, in the same tailnet. If the TailCam dashboard opens on your phone at its `https://...ts.net:8443` address, this part is ready.
- **A phone with a browser.** There is no app to install. A Bluetooth headset is handy, not required.

## What it costs

You pay OpenAI directly. These are list prices from December 2026, and Jarvis uses them
for the total it shows.

| What | About |
| --- | --- |
| Talking, camera on | $0.07 a minute, or $4.20 an hour |
| Talking, camera off | $0.05 a minute. Jarvis counts $0.07, to be on the safe side |
| Asleep in a quiet session | $0.02 a minute |
| A harder question, a web search or a look at your cameras | Roughly $0.11 each with the OpenAI key. Nothing extra with a ChatGPT or Claude plan. With an Anthropic key you pay Anthropic |
| No session running | Nothing |

The total is an estimate. It leaves out the small fee for web searches and anything that
comes out of a ChatGPT or Claude plan. Set a spending limit in your OpenAI account too.

## Where sound and pictures go

| What | Where it goes |
| --- | --- |
| Your voice and the phone's camera picture, during a session | OpenAI, straight from the phone |
| The conversation in words, and what Jarvis looks up for you: a picture from a TailCam camera, its events, your notes | OpenAI, and also Anthropic if [Claude does the thinking](#choose-what-does-the-thinking) |
| Your keys, logins and cost history, and your notes until Jarvis looks one up | They stay on your computer, in a folder only you can read |
| TailCam's recordings | They stay where TailCam saves them |

No sound or pictures are sent when no session is running. While Jarvis is asleep, the
session goes on, and so do the sound and the camera picture: that is how it hears you
wake it. Tap **End** when you are done, or use **Mute** and **Camera off**.

Jarvis is reached over your own tailnet, never from the internet, and a phone needs the
pairing code.

## Set it up

Sign in to the TailCam computer, over SSH if you like, as the user who installed
TailCam. Then run these commands one at a time.

### 1. Update TailCam

```bash
tailcam update
```

`tailcam version` should now say 1.11.0 or newer. On Windows the update goes on in the
background for a few minutes: open a new window, and go on when `tailcam version` says
so. If Linux or macOS can't find `tailcam`, type `~/.local/share/tailcam/venv/bin/tailcam`
in its place.

### 2. Add Jarvis

```bash
tailcam jarvis install
```

This puts Jarvis's packages into TailCam's own Python environment. It can take a few
minutes on a small computer. If it asks you to restart TailCam at the end, run
`tailcam restart`.

### 3. Give it your OpenAI key

```bash
tailcam jarvis setup
```

It asks three things:

1. **The voice.** Paste your OpenAI key and press Enter. Nothing shows while you paste. That is normal.
2. **The brain**, which answers the harder questions. Press Enter to leave it on the same key. You can [change it later](#choose-what-does-the-thinking).
3. **TailCam.** On the same computer it is found by itself, and you only press Enter. If it isn't running yet, press Enter too and start it later.

### 4. Run it in the background

```bash
tailcam jarvis install-service
```

Jarvis now runs in the background, and again after a restart (on macOS and Windows, once
you log in). You can close the SSH window. When Jarvis answers, this command shows a pairing code. If it warns that Jarvis
stops when you log out, run the line it gives you.

### 5. Pair your phone

1. Turn on Tailscale on the phone.
2. Point the phone's camera at the code and open the link.
3. Tap **Start**, and say yes to the microphone and the camera.
4. Ask "What am I looking at?", then "Which cameras do I have at home?"

If the code looks torn or doesn't fit, make the window bigger and run
`tailcam jarvis pair`. The same address is printed under the code, so you can also send
it to your phone and open it there.

> Anyone on your tailnet who has this link can talk to Jarvis at your cost and ask about your cameras. Don't share it. `tailcam jarvis token --new` makes every phone pair again.

To keep Jarvis at hand, add the page to the phone's home screen: **Share → Add to Home
Screen** on an iPhone, or the browser's menu on Android. If it asks to be paired once
more, paste the address that `tailcam jarvis pair` prints.

Something not right? This checks every part and says how to fix it:

```bash
tailcam jarvis doctor
```

## Talking to it

Before you tap **Start**, choose how it behaves:

- **Listen** goes to sleep after a minute of quiet and wakes when you speak. Asleep costs less, but it isn't off. Start with this one.
- **Watch** stays awake and may speak up about something it sees. It costs more.

Keep the page open while you talk. **Mute**, **Camera off** and **End** are at the
bottom. With a headset or glasses connected over Bluetooth, tap **Mic** to choose them.
The camera is always the phone's own.

## Things to ask

| Say | What happens |
| --- | --- |
| "What am I looking at?" | It answers from the phone's camera. |
| "Read me the small print." | It reads what you hold in front of the phone. |
| "Is the garage door shut?" | It takes a fresh picture from that TailCam camera and tells you. |
| "Did anything happen at the front door today?" | It reads TailCam's recent events. |
| "Record the driveway for ten minutes." | It starts a recording that stops by itself, after 30 minutes at most. |
| "Stop recording the driveway." | It stops, and the clip is in TailCam. |
| "What time does the pharmacy on Main Street close?" | It searches the web. |
| "Remember I parked on level three." | It saves a note on your computer. "Forget that" deletes it. |

It can use every camera your dashboard shows, on your other [nodes](fleet) too, and knows
them by their names in TailCam. So give them names you would say. Two cameras with the
same name on one computer get a number: "C920 number 1". See [Cameras](cameras).

## Choose what does the thinking

The voice and the eyes always use your OpenAI API key. The brain behind them answers the
harder questions, searches the web and uses your cameras. You choose what it runs on:

| Name | What pays for it | What you need |
| --- | --- | --- |
| `openai-key` | The same OpenAI key. This is the normal setting | Nothing more |
| `chatgpt` | Your ChatGPT plan | To sign in with ChatGPT once |
| `claude` | Your Claude plan | Claude Code on the TailCam computer |
| `claude-key` | An Anthropic API key | A key from [platform.claude.com](https://platform.claude.com/settings/keys) |

To choose from a list:

```bash
tailcam jarvis login
```

A new choice starts with the next session. There is one difference to know about. With
`openai-key` the brain sees the phone's camera picture too. With the other three it only
gets the words, so the voice first says what it sees. Your TailCam cameras it can look
through in all four cases.

### Your ChatGPT plan

```bash
tailcam jarvis login chatgpt
```

On a computer with a screen, your browser opens and you sign in there. Over SSH it goes
like this:

1. Jarvis prints a long address. Copy it and open it in the browser of the computer you are sitting at.
2. Sign in to ChatGPT there and allow Jarvis to use your plan. Jarvis never sees your password.
3. At the end the browser says it can't open a page at `127.0.0.1`. That is right: the answer is in the address of that page.
4. Copy the whole address, paste it into the SSH window and press Enter.

What the brain uses counts toward your plan's limits. You can see and limit it in
[ChatGPT's settings](https://chatgpt.com/settings/usage).

### Your Claude plan

This works through Claude Code, Anthropic's own program. You sign in there, and Jarvis
never sees or keeps that login. It is for your own personal use, under Anthropic's
terms. Claude Code gets Jarvis's tools and web search, and none of your files.

If Claude Code isn't on the TailCam computer yet, install it on Linux or macOS with the
line below. For Windows, see [claude.com/claude-code](https://claude.com/claude-code).

```bash
curl -fsSL https://claude.ai/install.sh | bash
```

Then:

```bash
tailcam jarvis login claude
```

Claude Code asks you to sign in. Over SSH, open the address it prints on another
computer. If you get a code there, paste it back into the SSH window.

### An Anthropic API key

```bash
tailcam jarvis login claude-key
```

### See or switch

This shows how all four are doing:

```bash
tailcam jarvis brain
```

To switch without signing in again, add a name:

```bash
tailcam jarvis brain openai-key
```

`tailcam jarvis logout chatgpt` forgets a login or key. It takes the same four names.

## Commands

| Command | What it does |
| --- | --- |
| `tailcam jarvis install` | Add Jarvis's packages to TailCam's environment, or repair them. |
| `tailcam jarvis setup` | Ask for the OpenAI key and the brain, and find TailCam. Run it again to change them. |
| `tailcam jarvis setup --non-interactive` | Ask nothing. Take the keys from `OPENAI_API_KEY` and `ANTHROPIC_API_KEY`. |
| `tailcam jarvis install-service` | Run Jarvis in the background, now and after every restart, and show the pairing code. Run it again if you move the settings folder. |
| `tailcam jarvis uninstall-service` | Stop that and remove it. Settings and keys stay. |
| `tailcam jarvis start` | Start the background service. |
| `tailcam jarvis stop` | Stop it, until the next start of the computer or the next update. To keep it off, use `uninstall-service`. |
| `tailcam jarvis restart` | Restart it. |
| `tailcam jarvis run` | Run Jarvis in this window instead. Ctrl+C stops it, and so does closing the window or the SSH connection. |
| `tailcam jarvis run --no-tailscale` | The same, without sharing it on your tailnet. Phones can't reach it then. |
| `tailcam jarvis run --check` | Start it, make sure it answers, and stop. |
| `tailcam jarvis pair` | Show the pairing code again. |
| `tailcam jarvis login` | Choose what does the thinking, from a list. |
| `tailcam jarvis login <name>` | Set one up: `chatgpt`, `claude`, `openai-key` or `claude-key`. |
| `tailcam jarvis logout <name>` | Forget one of them. |
| `tailcam jarvis brain` | Show how all four are doing, and which one is used. |
| `tailcam jarvis brain <name>` | Use that one from the next session on. |
| `tailcam jarvis doctor` | Check everything and say how to fix it. |
| `tailcam jarvis token --new` | Make a new pairing token. Every phone has to pair again. |

If Jarvis's packages are missing, a command that needs them says so and offers to install
them.

## Background service and logs

Jarvis has its own background service. `tailcam stop` doesn't stop Jarvis, and
`tailcam jarvis stop` doesn't stop your cameras.

| System | Name of the service | When it starts |
| --- | --- | --- |
| Linux | `tailcam-jarvis.service`, a systemd service of your user | When the computer starts |
| macOS | `com.tailcam.jarvis`, a launchd agent | When you log in |
| Windows | `TailCam Jarvis`, in Task Scheduler | When you log in |

The log is `hub.log` in the [settings folder](#settings-and-limits). On Linux:

```bash
tail -n 50 ~/.local/share/jarvis-hub/hub.log
```

On macOS:

```bash
tail -n 50 "$HOME/Library/Application Support/jarvis-hub/hub.log"
```

On Windows, in PowerShell:

```powershell
Get-Content -Tail 50 "$env:LOCALAPPDATA\jarvis-hub\hub.log"
```

What systemd has to say about it, on Linux:

```bash
journalctl --user -u tailcam-jarvis -n 50
```

To try Jarvis in a window instead, run `tailcam jarvis stop` and then
`tailcam jarvis run`.

## Settings and limits

Jarvis keeps its settings in a folder of its own, not in TailCam's `config.toml`:

| System | Folder |
| --- | --- |
| Linux | `~/.local/share/jarvis-hub` |
| macOS | `~/Library/Application Support/jarvis-hub` |
| Windows | `%LOCALAPPDATA%\jarvis-hub` |

If `TAILCAM_DATA_DIR` is set, the folder is `jarvis` inside that one. `JARVIS_HOME`
overrides both. Your keys are in `secrets.json`, a ChatGPT login in `chatgpt.json`, and
your notes and the cost history in `jarvis.db`.

On Windows, keep that folder inside your own user folder. On another drive, other people
who use the computer may be able to read it.

The limits are in `config.json` there. To change them on Linux:

```bash
nano ~/.local/share/jarvis-hub/config.json
```

On macOS:

```bash
nano "$HOME/Library/Application Support/jarvis-hub/config.json"
```

On Windows, in PowerShell:

```powershell
notepad "$env:LOCALAPPDATA\jarvis-hub\config.json"
```

| Key | Normal value | Meaning |
| --- | --- | --- |
| `max_session_minutes` | `15` | A session ends after this long. |
| `daily_usd` | `5.0` | No more sessions today after this many US dollars. The count starts again at midnight. |
| `brain` | `openai-key` | What does the thinking. Easier to change with `tailcam jarvis brain`. |
| `brain_model` | `gpt-6.3-astra` | The model behind `openai-key`. The voice is `gpt-live-1.2`. |
| `claude_model` | `claude-opus-5-6` | The model behind `claude-key`. |
| `chatgpt_model` | `auto` | The model behind `chatgpt`. |
| `tailcam_url` | TailCam on this computer | Where TailCam is. Easier to change with `tailcam jarvis setup`. |
| `port` | `8765` | Jarvis's port on this computer. |
| `https_port` | `8444` | Its port on your tailnet. TailCam's own is 8443. |

Leave the quotes and commas as they are. Changes count from the next session. If the
file or a value in it can't be used, a running Jarvis says so on the phone and goes on with
what it had before. After
changing a port, run `tailcam jarvis restart`, and pair your phones again if it was
`https_port`.

## TailCam in Docker, or on another computer

Jarvis isn't in the Docker image, and it isn't supported inside a container. It needs a
normal TailCam [installation](installation) on a computer, but that TailCam doesn't have
to run. Give the installer `--no-service` (on Windows `-NoService`), so that it doesn't
start a second one. On a computer that runs the container too, this is a must: both would
want the same port. There, also give it `--no-tailscale` if Tailscale is set up already.
On Windows, update such a TailCam with the installer and `-NoService` again, not with
`tailcam update`. Then run `tailcam jarvis start`, because the installer stops Jarvis.

Then run `tailcam jarvis setup`. At the third question, paste the address you open the
dashboard with, such as `https://tailcam.your-tailnet.ts.net:8443`. If setup found the
right TailCam by itself, just press Enter. A plain computer name such as `office-pc` won't
work, because TailCam refuses it. Use the `.ts.net` name or an IP address.

## Updating

```bash
tailcam update
```

This keeps Jarvis's packages and restarts its service, also if you had stopped it. Your
settings stay, and your phones stay paired. If you update with pipx or pip instead, run
this afterwards:

```bash
tailcam jarvis install
```

## Remove it completely

Sign out first, if you signed in with ChatGPT:

```bash
tailcam jarvis logout chatgpt
```

Then remove the service. This also takes Jarvis off your tailnet.

```bash
tailcam jarvis uninstall-service
```

Delete the settings folder, with your keys, notes and cost history in it. On Linux:

```bash
rm -rf ~/.local/share/jarvis-hub
```

On macOS, with the quotes:

```bash
rm -rf "$HOME/Library/Application Support/jarvis-hub"
```

On Windows, in PowerShell:

```powershell
Remove-Item -Recurse -Force "$env:LOCALAPPDATA\jarvis-hub"
```

TailCam's own uninstaller does both of these too, and asks before it deletes the folder.

The packages do no harm if you leave them. To remove them too, on a Linux or macOS
computer set up with TailCam's installer:

```bash
~/.local/share/tailcam/venv/bin/python -m pip uninstall -y anthropic openai qrcode
```

Skip this if a TailCam plugin of yours needs one of them. Your OpenAI key keeps
working elsewhere until you delete it where you made it.

## When something goes wrong

Start with `tailcam jarvis doctor`. It finds most of these by itself.

| You see | Do this |
| --- | --- |
| "No such command 'jarvis'" | TailCam is older than 1.11.0. Run `tailcam update`. On Windows, give an update you have just started a few minutes first. |
| "No module named pip" | TailCam was installed with uv, or with pipx and uv. `tailcam jarvis install` from 1.11.0 on knows what to do. If it can't, it prints the command to use. |
| "Your phone can't reach Jarvis yet" instead of a code | The reason and the fix are printed under it. Then run `tailcam jarvis pair`. |
| The fix is about `tailscale set --operator` | Run `sudo tailscale set --operator=$USER` once, then `tailcam jarvis pair`. |
| The phone says "Can't reach your hub" | Turn on Tailscale on the phone, and check that the TailCam computer is on. |
| The page never opens, though Tailscale is on | Turn on MagicDNS and HTTPS certificates at [login.tailscale.com/admin/dns](https://login.tailscale.com/admin/dns), then wait a minute. |
| TailCam opens on the phone, but Jarvis doesn't | If your tailnet has its own access rules, allow TCP port 8444 as well as 8443. |
| "The hub is not running" | Run `tailcam jarvis start`. |
| The phone asks to be paired, or says the link is no longer valid | Run `tailcam jarvis pair` and scan the new code. |
| "No OpenAI key is saved yet", or OpenAI doesn't accept the key | Run `tailcam jarvis setup` and paste the whole key. |
| "You exceeded your current quota" | The key is fine, but the account has no credit. Add some under Billing at platform.openai.com. |
| It can't hear you | Allow the microphone for the page in the phone's browser, then start again. |
| It talks, but can't look things up or use your cameras | The brain isn't ready. Run `tailcam jarvis brain` to see why. |
| "Jarvis isn't signed in to ChatGPT" | Run `tailcam jarvis login chatgpt`. |
| "Claude Code isn't signed in" | Run `tailcam jarvis login claude`. |
| Your plan's limit is used up | Wait, or switch for now with `tailcam jarvis brain openai-key`. |
| "TailCam isn't answering" | Run `tailcam status`, and `tailcam start` if it is off. If the address in the message is the wrong one, run `tailcam jarvis setup`. |
| "Time is up" | The session reached its 15 minutes. Start again, or raise `max_session_minutes`. |
| "That's today's budget" | It starts again at midnight. Or raise `daily_usd`. |
| "Already in use" | Another phone or tab is talking to Jarvis. Tap **Start here instead** to take over. |
| The session ends when you switch apps or lock the phone | Keep the page open and the screen on while you talk. |
| "Jarvis could not be stopped", or `systemctl` can't connect | If Jarvis runs in a window, press Ctrl+C there. Otherwise, on Linux, this happens after `su` or `sudo`: log in as this user instead, for example with SSH, and try again. |
| Another program, or another user's Jarvis, is using port 8765 | Change `port` in `config.json`, then run `tailcam jarvis restart`. |
| Jarvis is gone after a restart of a Linux computer | Run `sudo loginctl enable-linger $USER` once, so your services start without a login. |

## Known limits

- It hasn't been tried with real OpenAI, ChatGPT, Claude or Anthropic accounts yet.
- One conversation at a time.
- There is no wake word. You start it from the phone, and the page has to stay open.
- It sees through the phone's camera only. Bluetooth glasses can carry the sound, but their camera isn't used, and that hasn't been tried on real glasses.
- It doesn't work offline. The voice always runs at OpenAI.
- It isn't part of the TailCam dashboard. You set it up from the command line.
- It can be wrong, as any AI can. Don't rely on it for safety or as an alarm.

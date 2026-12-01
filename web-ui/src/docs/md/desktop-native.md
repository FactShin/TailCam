# Desktop app

On TailCam 2 the dashboard is the app. `tailcam app` opens it in your default
browser, and `tailcam app install` puts a **TailCam** launcher where your
system keeps its apps, so you can open it like any other program.

```bash
tailcam app install     # add the launcher
tailcam app             # open the dashboard now
tailcam app uninstall   # remove the launcher
```

| System | The launcher |
|---|---|
| Linux | An entry in the applications menu (`~/.local/share/applications/tailcam.desktop`) with TailCam's icon |
| macOS | `~/Applications/TailCam.app`, found by Spotlight and Launchpad |
| Windows | A **TailCam** shortcut in the Start menu |

If the server is not running, `tailcam app` says so and how to start it
instead of opening an error page.

## What is different from TailCam 1.x

TailCam 1.x had a tray (menu-bar) icon and an embedded window, built on
Python GUI libraries. TailCam 2 has neither yet:

- **No tray icon.** The background service starts at login on its own
  (`tailcam install-service`), so nothing has to sit in the tray to keep
  TailCam running. Start, stop and restart it with `tailcam start`,
  `tailcam stop` and `tailcam restart`.
- **The dashboard opens in your browser** rather than in a window of its own.
  Every browser can install it as an app (in Chrome and Edge: the install
  icon in the address bar; in Safari: File → Add to Dock), which gives it its
  own window and icon.
- **Updates** are shown in the dashboard and installed with `tailcam update`.
- **Other nodes** need no menu: every node on your tailnet shows its cameras
  in the same dashboard. See [Fleet](fleet).

## View a remote node

To open another machine's dashboard from a laptop with no server of its own:

```bash
tailcam app --url https://camera-pi.your-tailnet.ts.net:8443/
```

`tailcam app --check` reports what this machine can do.

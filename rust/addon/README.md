# The TailCam Python add-on

TailCam 2 is one native program. A few things it can do still need Python,
because the libraries they are built on are Python: running plugins other
people wrote for 1.x, training and running your own `.pt` models, and the
HomeKit bridge. This folder is that Python. It is embedded in the `tailcam`
binary and written to the data directory the first time it is needed, so it
always matches the binary that starts it.

Nothing here runs unless you use one of those features.

## How it runs

Each service is its own child process, started by the server on first use:

```
python -m tailcam_addon plugins
```

The server and the service talk in JSON-RPC 2.0, one message per line, over
the child's standard input and output. Standard output belongs to that
protocol: anything a library prints is sent to standard error instead, which
the server copies into its own log. When the server goes away the child's
input closes, and the child exits.

## What is here

- `tailcam_addon/` is the add-on: the message loop (`rpc.py`) and one module
  per service.
- `tailcam/` is a small stand-in for the 1.x Python package, holding only the
  modules a plugin imports (`tailcam.plugins.sdk`, `tailcam.paths`,
  `tailcam.ai.analyzer`, ...). Plugins written for 1.x import it unchanged.

The message loop and the plugin service need nothing but Python 3.9 or newer.
A plugin may need more (most use `httpx`); `tailcam addon install plugins`
makes a private environment with the usual ones.

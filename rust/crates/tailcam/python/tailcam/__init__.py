"""TailCam 2 is a native program; this package is only the way in from Python.

TailCam 1.x was a Python package, and things outside it still call it as one:
its background service was registered as ``python -m tailcam run``, and its
updater imports ``tailcam`` to read the version it has just installed. This
package keeps those two working. Everything else is in the ``tailcam`` program
installed beside this Python's other scripts.
"""

__version__ = "2.0.0-alpha.1"

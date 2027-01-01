"""A stand-in for the TailCam 1.x Python package.

TailCam 2 is a native program, but plugins written for 1.x are Python and
import a handful of modules from ``tailcam``. Those modules are here, with
the same names and the same behaviour, and nothing else is. A plugin that
imports any other part of the old package fails to load with a plain
``ModuleNotFoundError``, which the Plugins page shows.
"""

import os

__version__ = os.environ.get("TAILCAM_VERSION", "2")

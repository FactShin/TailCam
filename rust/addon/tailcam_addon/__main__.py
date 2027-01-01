"""``python -m tailcam_addon <service>``: run one service until stdin closes."""

from __future__ import annotations

import logging
import os
import sys

from tailcam_addon.rpc import Server

SERVICES = ("plugins", "homekit", "ml", "vlm", "labelstudio")


def main(argv: list[str]) -> int:
    if len(argv) != 2 or argv[1] not in SERVICES:
        sys.stderr.write(f"usage: python -m tailcam_addon {{{'|'.join(SERVICES)}}}\n")
        return 2
    name = argv[1]
    # The protocol takes over standard output before anything can print to it.
    server = Server(name)
    level = (os.environ.get("TAILCAM_LOG_LEVEL") or "INFO").upper()
    logging.basicConfig(
        level=getattr(logging, level, logging.INFO),
        format="%(levelname)s %(name)s: %(message)s",
        stream=sys.stderr,
    )
    if name == "plugins":
        from tailcam_addon import plugins_service

        plugins_service.register(server)
    elif name == "homekit":
        from tailcam_addon import homekit_service

        homekit_service.register(server)
    elif name == "ml":
        from tailcam_addon import ml_service

        ml_service.register(server)
    elif name == "vlm":
        from tailcam_addon import vlm_service

        vlm_service.register(server)
    elif name == "labelstudio":
        from tailcam_addon import labelstudio_service

        labelstudio_service.register(server)
    server.serve()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))

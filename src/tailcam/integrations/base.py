"""Shared helpers for the home-automation integrations.

Both HomeKit and Home Assistant reuse TailCam's existing, unauthenticated
streaming endpoints (Tailscale is the security boundary):

- live MJPEG : ``GET /stream/<camera_id>.mjpg``
- snapshot   : ``GET /stream/<camera_id>/snapshot.jpg``
"""

from __future__ import annotations

import ipaddress
import os
import platform
import re
import socket
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING
from urllib.parse import quote

if TYPE_CHECKING:
    from tailcam.web.context import AppContext


@dataclass
class CameraRef:
    id: str
    name: str
    slug: str  # safe id for MQTT topics / object ids


def slugify(value: str) -> str:
    """A topic/object-id-safe slug (lowercase, ``a-z0-9_``)."""
    slug = re.sub(r"[^a-zA-Z0-9]+", "_", value).strip("_").lower()
    return slug or "cam"


def local_ip() -> str:
    """Best-guess primary LAN IPv4 of this host (no packets are sent)."""
    try:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            s.connect(("8.8.8.8", 80))
            return s.getsockname()[0]
        finally:
            s.close()
    except OSError:
        return "127.0.0.1"


# Interfaces that never lead to the home network: VPNs, and the private switches
# that containers and virtual machines sit on.
_VPN = re.compile(
    r"tailscale|wireguard|zerotier|openvpn|nordlynx|tap-|^(ts|tun|tap|utun|wg|zt|feth|ppp|ipsec)\d*$",
    re.IGNORECASE,
)
_VIRTUAL = re.compile(
    r"^(docker|br-[0-9a-f]{12}|veth|virbr|lxcbr|lxdbr|podman|cni|flannel|cali|vmnet|vboxnet"
    r"|bridge1\d\d)|virtualbox|vmware|hyper-v|vethernet|wsl",
    re.IGNORECASE,
)


@dataclass(frozen=True)
class LanAddress:
    ip: str
    prefix: int  # 24 for a 255.255.255.0 network
    interface: str


def _is_home_ip(ip: str) -> bool:
    """A private IPv4 address. Tailscale's 100.64.0.0/10 does not count as private."""
    try:
        addr = ipaddress.IPv4Address(ip)
    except ValueError:
        return False
    return addr.is_private and not (addr.is_loopback or addr.is_link_local or addr.is_unspecified)


def lan_addresses() -> list[LanAddress]:
    """This computer's addresses on the home network, best first.

    Leaves out loopback, Tailscale and other VPNs, and Docker or virtual machine
    switches. The interface that leads to the internet comes first.
    """
    default = local_ip()
    try:
        import ifaddr

        adapters = list(ifaddr.get_adapters())
    except Exception:
        return [LanAddress(default, 24, "")] if _is_home_ip(default) else []
    found: list[LanAddress] = []
    for adapter in adapters:
        for entry in adapter.ips:
            if not isinstance(entry.ip, str) or not _is_home_ip(entry.ip):
                continue
            names = [str(adapter.name), str(adapter.nice_name), str(entry.nice_name)]
            if any(_VPN.search(n) for n in names):
                continue
            # A Hyper-V switch can carry the real network, so the name only
            # counts against an interface that is not the way out.
            if entry.ip != default and any(_VIRTUAL.search(n) for n in names):
                continue
            found.append(LanAddress(entry.ip, entry.network_prefix, str(entry.nice_name)))
    order = ("192.168.", "10.")
    found.sort(key=lambda a: (
        a.ip != default, next((i for i, p in enumerate(order) if a.ip.startswith(p)), len(order)),
    ))
    return found


def lan_ip() -> str:
    """The address other devices at home can use for this computer, or ``""``."""
    addresses = lan_addresses()
    return addresses[0].ip if addresses else ""


def isolated_container() -> bool:
    """Whether this is a container on its own private network, where nothing on
    the home network can find or reach it (Docker without host networking)."""
    if not sys.platform.startswith("linux") or not (
        Path("/.dockerenv").exists() or Path("/run/.containerenv").exists()
        or "KUBERNETES_SERVICE_HOST" in os.environ
    ):
        return False
    # Docker Desktop: even "host" networking is the network of a hidden VM.
    if re.search("linuxkit|microsoft", platform.release(), re.IGNORECASE):
        return True
    net = Path("/sys/class/net")
    if (net / "docker0").exists():
        return False  # only visible from the host's own network
    ip = local_ip()
    name = next((a.interface for a in lan_addresses() if a.ip == ip), "")
    if not name:
        return True
    try:
        # A veth pair has its other end outside the container. A macvlan or VLAN
        # also points elsewhere, but is a real place on the home network.
        if re.search(r"DEVTYPE=(macvlan|ipvlan|vlan)", (net / name / "uevent").read_text()):
            return False
        return (net / name / "iflink").read_text() != (net / name / "ifindex").read_text()
    except OSError:
        return False


def selected_cameras(ctx: AppContext, ids: list[str]) -> list[CameraRef]:
    """Resolve the configured camera ids (empty = all) to ``CameraRef``s,
    preserving discovery order and de-duplicating slugs. The test picture that
    stands in while no camera is connected is not a camera, so it is left out."""
    from tailcam.camera.source import use_synthetic

    wanted = set(ids)
    out: list[CameraRef] = []
    used: set[str] = set()
    for cam in ctx.manager.list():
        cid = cam.descriptor.id
        if wanted and cid not in wanted:
            continue
        if cam.descriptor.backend == "synthetic" and not use_synthetic():
            continue
        slug = slugify(cid)
        base = slug
        i = 2
        while slug in used:
            slug = f"{base}_{i}"
            i += 1
        used.add(slug)
        out.append(CameraRef(id=cid, name=cam.name or cid, slug=slug))
    return out


def _stream_path(camera_id: str) -> str:
    return f"/stream/{quote(camera_id, safe='/')}.mjpg"


def _snapshot_path(camera_id: str) -> str:
    return f"/stream/{quote(camera_id, safe='/')}/snapshot.jpg"


def local_base_url(ctx: AppContext) -> str:
    """Loopback base URL for same-host fetches (HomeKit snapshot/ffmpeg source)."""
    return f"http://127.0.0.1:{ctx.config.server.port}"


def public_base_url(ctx: AppContext) -> str:
    """Base URL another machine (e.g. Home Assistant) should use to reach
    TailCam — the Tailscale host, https when Tailscale Serve is active."""
    if getattr(ctx, "served", False):
        # Same URL the dashboard shows under "Access" — one source of truth for
        # the served/HTTPS/port-443 rules.
        return ctx.tailscale.access_url(
            ctx.config.server.port, True, ctx.config.tailscale.serve_port
        ).rstrip("/")
    host = ctx.local_host or local_ip()
    return f"http://{host}:{ctx.config.server.port}"


def mjpeg_url(base: str, camera_id: str) -> str:
    return base + _stream_path(camera_id)


def snapshot_url(base: str, camera_id: str) -> str:
    return base + _snapshot_path(camera_id)

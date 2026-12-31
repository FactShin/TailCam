"""Finding Home Assistant on the network.

Home Assistant announces itself over mDNS. When nothing is heard, a few usual
addresses are tried. Nothing is listed before it answers as Home Assistant.
"""

from __future__ import annotations

import ipaddress
import socket
import threading
import time
from collections.abc import Callable, Iterable
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from functools import lru_cache
from urllib.parse import urlsplit

import httpx

from tailcam.integrations.base import lan_addresses, lan_ip
from tailcam.integrations.ha_client import LinkError, new_client
from tailcam.logging_setup import get_logger

log = get_logger(__name__)

PORT = 8123
SERVICE = "_home-assistant._tcp.local."


@dataclass(frozen=True)
class FoundHome:
    id: str  # Home Assistant's own id when it told us, else its address
    name: str
    url: str  # scheme://host:port, no trailing slash
    version: str = ""


def _origin(url: httpx.URL) -> str:
    host = f"[{url.host}]" if ":" in url.host else url.host
    return f"{url.scheme}://{host}" + (f":{url.port}" if url.port else "")


def identify(url: str, client: httpx.Client) -> str | None:
    """The address Home Assistant really answers on at ``url``, or None."""
    try:
        # A home behind https often redirects there from http.
        resp = client.get(f"{url}/manifest.json", follow_redirects=True)
        body = resp.json()
    except (httpx.HTTPError, httpx.InvalidURL, ValueError):
        return None
    if resp.status_code == 200 and isinstance(body, dict) and body.get("name") == "Home Assistant":
        return _origin(resp.url)
    return None


def first_home(urls: Iterable[str], client: httpx.Client) -> str | None:
    """The first of ``urls`` that is Home Assistant, asking all at once."""
    ordered = list(dict.fromkeys(urls))
    if not ordered:
        return None
    with ThreadPoolExecutor(max_workers=min(16, len(ordered))) as pool:
        return next((u for u in pool.map(lambda u: identify(u, client), ordered) if u), None)


def typed_urls(text: str) -> list[str]:
    """What a person's typed address can mean, likeliest first."""
    text = text.strip()
    has_scheme = "://" in text
    try:
        parts = urlsplit(text if has_scheme else f"//{text}")
        host, port = parts.hostname or "", parts.port
    except ValueError:
        host, port = "", None
    if (
        not host or parts.username or parts.scheme not in ("", "http", "https")
        or any(ch.isspace() or ch in "\\%<>\"'" for ch in host)
    ):
        raise LinkError("That is not an address. Try something like http://192.168.1.20:8123")
    if ":" in host:
        host = f"[{host}]"
    schemes = [parts.scheme] if has_scheme else ["http", "https"]
    if port:
        return [f"{s}://{host}:{port}" for s in schemes]
    return [f"{s}://{host}{p}" for s in schemes for p in (f":{PORT}", "")]


def find_typed(text: str) -> FoundHome:
    """Check an address someone typed. Raises LinkError with the reason."""
    urls = typed_urls(text)
    with new_client(5.0) as client:
        url = first_home(urls, client)
        if url:
            return FoundHome(id=url, name="Home Assistant", url=url)
        for candidate in urls:
            try:
                client.get(candidate)
            except httpx.HTTPError as exc:
                if "CERTIFICATE" in str(exc).upper():
                    raise LinkError(
                        "This computer does not trust that address's certificate. Type the "
                        "address the certificate was made for."
                    ) from None
            else:
                raise LinkError(f"Something answers at {candidate}, but not Home Assistant.")
    raise LinkError(f"Nothing answers at {urls[0]}. Check the address and that it is running.")


# -- mDNS ------------------------------------------------------------------
@dataclass
class _Heard:
    name: str
    uuid: str
    version: str
    urls: list[str]


def _likely(ip: str) -> int:
    # Docker's and Home Assistant OS's inner networks are announced too.
    return 1 if ip.startswith("172.") else 0


def _read_announcement(info: object) -> _Heard:
    props: dict[str, str] = {
        k.decode(errors="ignore"): (v or b"").decode(errors="ignore")
        for k, v in info.properties.items()  # type: ignore[attr-defined]
    }
    urls = []
    ips = [ip for ip in info.parsed_addresses() if ":" not in ip]  # type: ignore[attr-defined]
    port = info.port or PORT  # type: ignore[attr-defined]
    inside, outside = props.get("internal_url", ""), props.get("external_url", "")
    for url in (
        inside,
        *(f"{s}://{ip}:{port}" for s in ("http", "https") for ip in sorted(ips, key=_likely)),
        outside,
    ):
        if url.startswith(("http://", "https://")):
            urls.append(url.rstrip("/"))
    return _Heard(
        name=props.get("location_name", "")[:100] or "Home Assistant",
        uuid=props.get("uuid", "")[:100], version=props.get("version", "")[:40], urls=urls,
    )


@lru_cache(maxsize=1)
def _cannot_listen(reason: str) -> None:
    """Logs it once, not at every search."""
    log.warning("Cannot listen for Home Assistant, zeroconf does not load: %s", reason)


def listen(seconds: float) -> list[_Heard]:
    """Ask over mDNS who is Home Assistant and collect the answers."""
    try:
        from zeroconf import InterfaceChoice, ServiceBrowser, Zeroconf
    except Exception as exc:  # damaged, or Windows blocks its compiled parts
        _cannot_listen(str(exc))
        return []

    heard: dict[str, _Heard] = {}
    lock = threading.Lock()
    got_one = threading.Event()

    class Listener:
        def add_service(self, zc: Zeroconf, kind: str, name: str) -> None:
            info = zc.get_service_info(kind, name, timeout=2000)
            if info is None:
                return
            entry = _read_announcement(info)
            with lock:
                heard[entry.uuid or name] = entry
            got_one.set()

        def update_service(self, zc: Zeroconf, kind: str, name: str) -> None: ...

        def remove_service(self, zc: Zeroconf, kind: str, name: str) -> None: ...

    # Ask twice: from the mDNS port, and from a port of our own. The Windows
    # firewall drops answers to the first, ufw on Linux drops answers to the second.
    browsing: list[Zeroconf] = []
    try:
        for own_port in (False, True):
            for interfaces in (InterfaceChoice.All, InterfaceChoice.Default):
                try:
                    zc = Zeroconf(interfaces=interfaces, unicast=own_port)
                except Exception as exc:  # an odd interface, or the port is taken
                    log.debug("mDNS: %s", exc)
                    continue
                browsing.append(zc)
                ServiceBrowser(zc, SERVICE, Listener())  # type: ignore[arg-type]
                break
        if browsing and got_one.wait(seconds):
            time.sleep(2.0)  # a second home may only answer the repeated question
    finally:
        for zc in browsing:
            zc.close()
    with lock:
        return list(heard.values())


# -- the search ------------------------------------------------------------
def _listening(ip: str) -> str | None:
    try:
        with socket.create_connection((ip, PORT), timeout=0.8):
            return f"http://{ip}:{PORT}"
    except OSError:
        return None


def _local_network() -> list[str]:
    """Every address next to this computer's own, at most 254 per network."""
    out: list[str] = []
    for lan in lan_addresses()[:2]:
        net = ipaddress.ip_network(f"{lan.ip}/{max(24, lan.prefix)}", strict=False)
        out += [str(ip) for ip in net.hosts() if str(ip) != lan.ip]
    return out


def find_homes(
    tailnet: Callable[[], list[str]] = list, *, deep: bool = False, seconds: float = 4.0
) -> list[FoundHome]:
    """Every Home Assistant found. ``tailnet`` lists other computers to try when
    nothing is announced; ``deep`` also tries every address on the local network."""
    found: dict[str, FoundHome] = {}
    with new_client(3.0) as client:
        for heard in listen(seconds):
            url = first_home(heard.urls, client)
            if url:
                found[url] = FoundHome(heard.uuid or url, heard.name, url, heard.version)
        if not found or deep:
            # This computer by its network address if possible: whoever opens the
            # dashboard on a phone has to reach it too.
            here = first_home([f"http://{h}:{PORT}" for h in (lan_ip(), "127.0.0.1") if h], client)
            names = ["homeassistant.local", "homeassistant", *tailnet()]
            urls = [f"http://{name}:{PORT}" for name in names]
            if deep:
                with ThreadPoolExecutor(max_workers=64) as pool:
                    urls += [u for u in pool.map(_listening, _local_network()) if u]
            with ThreadPoolExecutor(max_workers=16) as pool:
                answers = list(pool.map(lambda u: identify(u, client), dict.fromkeys(urls)))
            for url in [here, *answers]:
                if url and not any(same_place(url, known) for known in found):
                    found[url] = FoundHome(id=url, name="Home Assistant", url=url)
    return list(found.values())


def resolve(host: str) -> str:
    """The IPv4 address of ``host``, or ``""``."""
    try:
        return str(socket.getaddrinfo(host, None, socket.AF_INET, socket.SOCK_STREAM)[0][4][0])
    except (OSError, UnicodeError):
        return ""


def same_place(a: str, b: str) -> bool:
    first, second = urlsplit(a), urlsplit(b)
    if first.port != second.port:
        return False
    if first.hostname == second.hostname:
        return True
    ip = resolve(first.hostname or "")
    return bool(ip) and ip == resolve(second.hostname or "")

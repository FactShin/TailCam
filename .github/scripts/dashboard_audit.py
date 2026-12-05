"""Block dashboard advisories that can reach a user; report the rest.

An advisory blocks when its package is a runtime dependency (the verdict of
``npm audit --omit=dev``), when the built dashboard contains code from it
(measured from a sourcemap build, because npm labels the Workbox service-worker
libraries dev-only although they ship), or when it is classed as embedded
malicious code anywhere in the tree. Every other advisory affects build tools
only: it is printed here and filed in one issue by dashboard-audit.yml, and it
never fails a build. Exit 2 means the audit or the bundle measurement could not
be trusted, which fails closed.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Callable, Iterable
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any
from urllib.error import HTTPError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[2]
RUNTIME = "runtime dependency"
BUNDLED = "bundled into the dashboard"
MALICIOUS = "malicious package"
SEVERITIES = ("critical", "high", "moderate", "low", "info")
AUDIT_FIX = "npm audit fix"
# registerSW.js is a 134-byte generated loader without a sourcemap. A larger
# script without one could hide a package from the bundle measurement.
UNMAPPED_SCRIPT_LIMIT = 1024
ADVISORY_URL = re.compile(r"https://github\.com/advisories/GHSA(-[0-9a-z]{4}){3}")
MALICIOUS_TITLE = re.compile(r"(embedded )?(malware|malicious (package|code)) in\b", re.I)
ISSUE_LABEL = "dashboard-audit"
ISSUE_AUTHOR = "github-actions[bot]"
ISSUE_BODY_LIMIT = 60000
FOOTER = (
    "This issue is maintained by the `dashboard-audit` workflow. It is rewritten when the "
    "advisory set changes and closes itself once the audit is clean."
)
FIXING = """### Fixing

```bash
cd web-ui
npm audit fix
npm ci && npm run typecheck && npm run build
```

Where a finding names a version to move to, change that pin in `web-ui/package.json` and run
`npm install` instead. Commit the lockfile, and `src/tailcam/web/spa/` too if the build output
changed."""


class AuditError(RuntimeError):
    """The audit result cannot be trusted; callers must fail closed."""


@dataclass(frozen=True)
class Advisory:
    severity: str
    title: str
    url: str


@dataclass(frozen=True)
class Finding:
    name: str
    severity: str
    reasons: tuple[str, ...]
    advisories: tuple[Advisory, ...]
    via: tuple[str, ...]
    fix: str
    breaking: bool = False

    @property
    def blocking(self) -> bool:
        return bool(self.reasons)


def clean(value: object, limit: int = 300) -> str:
    """One printable line: no control characters, so no workflow commands either."""
    return " ".join(re.sub(r"[\x00-\x1f\x7f]", " ", str(value)).split())[:limit]


def npm(web_ui: Path, *args: str) -> subprocess.CompletedProcess[str]:
    executable = shutil.which("npm")
    if not executable:
        raise AuditError("npm is not installed")
    return subprocess.run(
        [executable, *args], cwd=web_ui, capture_output=True, text=True, encoding="utf-8",
        errors="replace", check=False,
    )


def parse_report(text: str) -> dict:
    try:
        report = json.loads(text)
    except ValueError as exc:
        raise AuditError("npm audit did not return JSON") from exc
    if not (
        isinstance(report, dict)
        and report.get("auditReportVersion") == 2
        and isinstance(report.get("vulnerabilities"), dict)
    ):
        detail = report.get("message") if isinstance(report, dict) else None
        raise AuditError(f"npm audit could not complete: {clean(detail or 'unexpected report')}")
    return report


def run_audit(web_ui: Path, *extra: str) -> dict:
    # npm exits 1 when it finds advisories, so the report decides, not the status.
    return parse_report(npm(web_ui, "audit", "--json", *extra).stdout)


def build_with_sourcemaps(web_ui: Path, out: Path) -> Path:
    result = npm(web_ui, "run", "build", "--", "--outDir", str(out), "--sourcemap", "--emptyOutDir")
    if result.returncode != 0:
        raise AuditError(f"sourcemap build failed:\n{(result.stdout + result.stderr)[-2000:]}")
    return out


def node_path(source: str) -> str | None:
    """Map a sourcemap source to its package-lock.json key, or None for first-party code."""
    parts = source.replace("\\", "/").split("/")
    if "node_modules" not in parts:
        return None
    index, path = parts.index("node_modules"), []
    while index + 1 < len(parts) and parts[index] == "node_modules":
        width = 2 if parts[index + 1].startswith("@") else 1
        path += parts[index : index + 1 + width]
        index += 1 + width
    return "/".join(path)


def bundled_nodes(build_dir: Path) -> set[str]:
    scripts = sorted(p for p in build_dir.rglob("*") if p.suffix in {".js", ".mjs"})
    if not scripts:
        raise AuditError(f"no scripts found in the sourcemap build at {build_dir}")
    nodes: set[str] = set()
    for script in scripts:
        source_map = script.with_name(script.name + ".map")
        if not source_map.is_file():
            if script.stat().st_size > UNMAPPED_SCRIPT_LIMIT:
                raise AuditError(f"{script.name} has no sourcemap; its packages cannot be audited")
            continue
        try:
            sources = json.loads(source_map.read_text(encoding="utf-8"))["sources"]
        except (ValueError, KeyError, TypeError) as exc:
            raise AuditError(f"{source_map.name} is not a readable sourcemap") from exc
        if not isinstance(sources, list) or not sources:
            raise AuditError(f"{source_map.name} lists no sources")
        nodes.update(node for node in map(node_path, map(str, sources)) if node)
    return nodes


def shipped_nodes(build_dir: Path, packages: dict) -> set[str]:
    nodes = bundled_nodes(build_dir)
    unknown = sorted(nodes - packages.keys())
    if unknown:
        raise AuditError(f"bundle contains packages missing from package-lock.json: {unknown}")
    if not any(not packages[node].get("dev") for node in nodes):
        raise AuditError("no runtime dependency found in the bundle; sourcemaps are not being read")
    return nodes


def is_malicious(advisory: dict) -> bool:
    return "CWE-506" in (advisory.get("cwe") or []) or bool(
        MALICIOUS_TITLE.match(str(advisory.get("title", "")))
    )


def classify(full: dict, runtime: dict, bundled: set[str]) -> list[Finding]:
    missing = sorted(runtime["vulnerabilities"].keys() - full["vulnerabilities"].keys())
    if missing:
        raise AuditError(f"runtime audit reports packages the full audit does not: {missing}")
    findings = []
    for name, entry in full["vulnerabilities"].items():
        direct = [item for item in entry.get("via", []) if isinstance(item, dict)]
        reasons = []
        if name in runtime["vulnerabilities"]:
            reasons.append(RUNTIME)
        if bundled & set(entry.get("nodes", [])):
            reasons.append(BUNDLED)
        if any(map(is_malicious, direct)):
            reasons.append(MALICIOUS)
        advisories = {
            advisory.url: advisory
            for advisory in (
                Advisory(*(clean(item.get(key, "")) for key in ("severity", "title", "url")))
                for item in direct
            )
        }
        fix = entry.get("fixAvailable")
        findings.append(Finding(
            name=clean(name),
            severity=clean(entry.get("severity", "")),
            reasons=tuple(reasons),
            advisories=tuple(sorted(advisories.values(), key=lambda a: (rank(a.severity), a.url))),
            via=tuple(sorted(clean(v) for v in entry.get("via", []) if isinstance(v, str))),
            fix=(
                clean(f"{fix.get('name')}@{fix.get('version')}") if isinstance(fix, dict)
                else AUDIT_FIX if fix else ""
            ),
            breaking=isinstance(fix, dict) and bool(fix.get("isSemVerMajor")),
        ))
    return sorted(findings, key=lambda f: (not f.blocking, rank(f.severity), f.name))


def rank(severity: str) -> int:
    return SEVERITIES.index(severity) if severity in SEVERITIES else len(SEVERITIES)


def fix_text(finding: Finding, mark: Callable[[str], str] = str) -> str:
    if not finding.fix:
        return "no fixed version is published yet"
    if finding.fix == AUDIT_FIX:
        return f"fixed by {mark(AUDIT_FIX)}"
    breaking = " (a breaking change)" if finding.breaking else ""
    return f"fixed by moving to {mark(finding.fix)}{breaking}"


def console_report(findings: list[Finding]) -> str:
    blocking = [f for f in findings if f.blocking]
    lines = [
        f"Dashboard dependency audit: {len(findings)} vulnerable package(s), "
        f"{len(blocking)} blocking, {len(findings) - len(blocking)} build-only."
    ]
    for title, group in (
        ("BLOCKING: reaches the browser or is malicious", blocking),
        ("Build-only: reported, not blocking", [f for f in findings if not f.blocking]),
    ):
        if group:
            lines += ["", title]
        for finding in group:
            why = f" [{', '.join(finding.reasons)}]" if finding.reasons else ""
            lines.append(f"  {finding.name}  {finding.severity}{why}  ({fix_text(finding)})")
            lines += [f"    {a.severity:<9}{a.title}  {a.url}" for a in finding.advisories]
            if finding.via and not finding.advisories:
                lines.append(f"    through {', '.join(finding.via)}")
    return "\n".join(lines)


def code(text: str) -> str:
    """A Markdown code span, which also stops @scope names from mentioning accounts."""
    text = clean(text) or "?"
    fence = "`" * (max((len(run) for run in re.findall(r"`+", text)), default=0) + 1)
    pad = " " if text.startswith("`") or text.endswith("`") else ""
    return f"{fence}{pad}{text}{pad}{fence}"


def markdown_report(findings: list[Finding]) -> str:
    if not findings:
        return "No advisories affect the dashboard's dependency tree."
    blocking = [f for f in findings if f.blocking]
    build_only = [f for f in findings if not f.blocking]
    lines = [
        f"`npm audit` reports advisories in {len(findings)} dashboard package(s): "
        f"{len(blocking)} blocking, {len(build_only)} build-only."
    ]
    for heading, note, group in (
        (
            "Blocking: reaches the browser or is malicious",
            "The `dashboard` job fails on pull requests and `main` until these are fixed.",
            blocking,
        ),
        (
            "Build-only: reported, not blocking",
            "These packages run at build time and none of their code is in the built dashboard.",
            build_only,
        ),
    ):
        if not group:
            continue
        lines += ["", f"### {heading}", "", note, ""]
        for finding in group:
            why = f", {', '.join(finding.reasons)}" if finding.reasons else ""
            fix = fix_text(finding, code)
            lines.append(f"- {code(finding.name)}: {finding.severity}{why}; {fix}")
            for advisory in finding.advisories:
                link = (
                    f"[{advisory.url.rsplit('/', 1)[-1]}]({advisory.url}) "
                    if ADVISORY_URL.fullmatch(advisory.url) else ""
                )
                lines.append(f"  - {advisory.severity}: {link}{code(advisory.title)}")
            if finding.via and not finding.advisories:
                lines.append(f"  - through {', '.join(map(code, finding.via))}")
    return "\n".join([*lines, "", FIXING])


def fingerprint(findings: Iterable[Finding]) -> str:
    state = sorted(
        (f.name, f.blocking, sorted(a.url for a in f.advisories), f.via, f.fix) for f in findings
    )
    return hashlib.sha256(json.dumps(state).encode()).hexdigest()[:16]


def annotate(findings: list[Finding]) -> None:
    """Surface the result on the run page: annotations plus the job summary."""
    if os.environ.get("GITHUB_ACTIONS") != "true":
        return
    for finding in findings:
        if finding.blocking:
            print(
                f"::error title=Dashboard advisory blocks::{finding.name} ({finding.severity}): "
                f"{', '.join(finding.reasons)}; {fix_text(finding)}"
            )
    build_only = [f.name for f in findings if not f.blocking]
    if build_only:
        print(
            "::warning title=Dashboard build-tool advisories (not blocking)::"
            f"{', '.join(build_only)}. See the open dashboard-audit issue or run npm audit."
        )
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with Path(summary).open("a", encoding="utf-8") as output:
            output.write(f"## Dashboard dependency audit\n\n{markdown_report(findings)}\n")


def load_findings(path: Path) -> list[Finding]:
    """Rebuild findings from the audit job's artifact, trusting only their shape."""
    try:
        items = json.loads(path.read_text(encoding="utf-8"))["findings"]
        findings = [
            Finding(
                name=clean(item["name"], 214),
                severity=item["severity"] if item["severity"] in SEVERITIES else "unknown",
                reasons=tuple(r for r in (RUNTIME, BUNDLED, MALICIOUS) if r in item["reasons"]),
                advisories=tuple(
                    Advisory(clean(a["severity"], 20), clean(a["title"]), clean(a["url"]))
                    for a in item["advisories"]
                ),
                via=tuple(clean(name, 214) for name in item["via"]),
                fix=clean(item["fix"]),
                breaking=item["breaking"] is True,
            )
            for item in items
        ]
    except (OSError, ValueError, KeyError, TypeError) as exc:
        raise AuditError(f"audit report is unreadable: {exc!r}") from exc
    return findings


def sync_issue(api: Callable[..., Any], findings: list[Finding], run_url: str = "") -> str:
    """Open, rewrite or close the single advisory issue; quiet when nothing changed."""
    marker = f"<!-- dashboard-audit:{fingerprint(findings)} -->"
    listed = api("GET", f"issues?state=open&labels={ISSUE_LABEL}&per_page=100")
    issues = sorted(
        (
            issue for issue in listed
            if "pull_request" not in issue and issue["user"]["login"] == ISSUE_AUTHOR
        ),
        key=lambda issue: issue["number"],
    )
    run = f"\n\n[Audit run]({run_url})" if run_url else ""
    if not findings:
        for issue in issues:
            api("POST", f"issues/{issue['number']}/comments", {
                "body": f"The audit is clean: no advisories remain in the dependency tree.{run}",
            })
            api("PATCH", f"issues/{issue['number']}", {
                "state": "closed", "state_reason": "completed",
            })
        return "closed" if issues else "clean"
    blocking = sum(f.blocking for f in findings)
    title = (
        f"Dashboard dependency advisories: {blocking} blocking, "
        f"{len(findings) - blocking} build-only"
    )
    report = markdown_report(findings)
    if len(report) > ISSUE_BODY_LIMIT:
        report = f"{report[:ISSUE_BODY_LIMIT]}\n\n(truncated; run `npm audit` for the full list)"
    body = f"{marker}\n{report}\n\n{FOOTER}"
    if not issues:
        try:
            api("POST", "labels", {
                "name": ISSUE_LABEL, "color": "b60205",
                "description": "Advisories in the dashboard's npm dependencies",
            })
        except HTTPError as exc:
            if exc.code != 422:  # 422: the label already exists
                raise
        api("POST", "issues", {"title": title, "body": body, "labels": [ISSUE_LABEL]})
        return "opened"
    issue = issues[0]
    if marker in (issue.get("body") or ""):
        return "unchanged"
    api("PATCH", f"issues/{issue['number']}", {"title": title, "body": body})
    api("POST", f"issues/{issue['number']}/comments", {
        "body": f"The advisory set changed. The description above is current.{run}",
    })
    return "updated"


def github_api(repository: str, token: str) -> Callable[..., Any]:
    base = f"{os.environ.get('GITHUB_API_URL', 'https://api.github.com')}/repos/{repository}/"

    def call(method: str, path: str, payload: dict | None = None) -> Any:
        request = Request(
            base + path,
            data=None if payload is None else json.dumps(payload).encode(),
            method=method,
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {token}",
                "Content-Type": "application/json",
                "User-Agent": "TailCam-dashboard-audit",
                "X-GitHub-Api-Version": "2022-11-28",
            },
        )
        with urlopen(request, timeout=30) as response:
            return json.load(response)

    return call


def audit_command(args: argparse.Namespace) -> int:
    web_ui = args.web_ui.resolve()
    try:
        lock = json.loads((web_ui / "package-lock.json").read_text(encoding="utf-8"))
        packages = lock["packages"]
    except (OSError, ValueError, KeyError) as exc:
        raise AuditError(f"package-lock.json is unreadable: {exc!r}") from exc
    with tempfile.TemporaryDirectory() as scratch:
        build = args.build_dir or build_with_sourcemaps(web_ui, Path(scratch) / "build")
        bundled = shipped_nodes(build, packages)
    relabelled = sorted(node.rsplit("node_modules/", 1)[-1] for node in bundled
                        if packages[node].get("dev"))
    print(
        f"Built dashboard contains code from {len(bundled)} package(s); "
        f"{len(relabelled)} that npm labels dev-only are audited as shipped: "
        f"{', '.join(relabelled) or 'none'}."
    )
    findings = classify(run_audit(web_ui), run_audit(web_ui, "--omit=dev"), bundled)
    print(console_report(findings))
    annotate(findings)
    if args.report_dir:
        args.report_dir.mkdir(parents=True, exist_ok=True)
        (args.report_dir / "report.json").write_text(
            json.dumps({"findings": [asdict(finding) for finding in findings]}, indent=1),
            encoding="utf-8",
        )
    return 1 if any(f.blocking for f in findings) and not args.report_only else 0


def sync_command(args: argparse.Namespace) -> int:
    findings = load_findings(args.report_dir / "report.json")
    server = os.environ.get("GITHUB_SERVER_URL", "https://github.com")
    repository, run_id = os.environ["GITHUB_REPOSITORY"], os.environ.get("GITHUB_RUN_ID")
    run_url = f"{server}/{repository}/actions/runs/{run_id}" if run_id else ""
    outcome = sync_issue(github_api(repository, os.environ["GH_TOKEN"]), findings, run_url)
    print(f"Advisory issue: {outcome} ({len(findings)} vulnerable package(s))")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    audit = commands.add_parser("audit", help="classify advisories; exit 1 if any block")
    audit.add_argument("--web-ui", type=Path, default=ROOT / "web-ui")
    audit.add_argument("--build-dir", type=Path, help="reuse an existing sourcemap build")
    audit.add_argument("--report-dir", type=Path, help="write report.json for sync-issue")
    audit.add_argument("--report-only", action="store_true", help="exit 0 despite blocking ones")
    audit.set_defaults(run=audit_command)
    sync = commands.add_parser("sync-issue", help="open, update or close the advisory issue")
    sync.add_argument("--report-dir", type=Path, required=True)
    sync.set_defaults(run=sync_command)
    args = parser.parse_args(argv)
    try:
        return args.run(args)
    except AuditError as exc:
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print(f"::error title=Dashboard audit could not run::{clean(exc, 500)}")
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())

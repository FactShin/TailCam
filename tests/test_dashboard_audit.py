"""Dashboard advisory gate: what blocks, what is only reported, and failing closed."""

import importlib.util
import json
import re
import sys
from pathlib import Path
from urllib.error import HTTPError

import pytest

path = Path(__file__).parents[1] / ".github/scripts/dashboard_audit.py"
spec = importlib.util.spec_from_file_location("dashboard_audit", path)
audit = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = audit  # dataclasses resolve annotations through sys.modules
spec.loader.exec_module(audit)

GHSA = "https://github.com/advisories/GHSA-6jpm-p5cq-9q44"
BUNDLED = {"node_modules/react", "node_modules/react-router", "node_modules/workbox-core"}


def advisory(title, severity="moderate", cwe=("CWE-400",), url=GHSA):
    return {"title": title, "severity": severity, "cwe": list(cwe), "url": url}


def vulnerable(name, *via, severity="moderate", fix=True, node=None):
    return {
        "name": name, "severity": severity, "via": list(via),
        "nodes": [node or f"node_modules/{name}"], "fixAvailable": fix,
    }


def report(*entries):
    return {"auditReportVersion": 2, "vulnerabilities": {e["name"]: e for e in entries}}


def classify(*entries, runtime=()):
    full = report(*entries)
    in_runtime = report(*(e for e in entries if e["name"] in runtime))
    return {f.name: f for f in audit.classify(full, in_runtime, BUNDLED)}


def test_build_tool_advisory_is_reported_without_blocking():
    # The three incidents that turned main red: none of this code reaches a browser.
    found = classify(
        vulnerable("terser", advisory("Terser: Input sourcemap sourcesContent leaks")),
        vulnerable("cross-spawn", advisory("Command injection", "critical", ["CWE-78"]),
                   severity="critical"),
        vulnerable("vite-plugin-pwa", "workbox-build"),
    )
    assert [f.blocking for f in found.values()] == [False, False, False]
    assert found["vite-plugin-pwa"].via == ("workbox-build",)


def test_runtime_dependency_advisory_blocks():
    found = classify(
        vulnerable("react-router", advisory("React Router: Prototype Pollution", "high"),
                   severity="high", fix={"name": "react-router-dom", "version": "7.18.5",
                                         "isSemVerMajor": False}),
        vulnerable("react-router-dom", "react-router"),
        vulnerable("cookie", advisory("cookie accepts out of bounds characters")),
        runtime={"react-router", "react-router-dom", "cookie"},
    )
    assert found["react-router"].reasons == (audit.RUNTIME, audit.BUNDLED)
    assert found["react-router"].fix == "react-router-dom@7.18.5"
    # Still blocking when only reached through a runtime dependency or tree-shaken out.
    assert found["react-router-dom"].reasons == (audit.RUNTIME,)
    assert found["cookie"].reasons == (audit.RUNTIME,)


def test_dev_labelled_package_in_the_bundle_blocks():
    # npm calls the service-worker runtime dev-only, but users run it.
    found = classify(
        vulnerable("workbox-core", advisory("workbox-core: cache poisoning")),
        vulnerable("workbox-build", advisory("workbox-build: path traversal")),
        # A second copy that is not the bundled one stays build-only.
        vulnerable("react", advisory("react: old"), node="node_modules/tool/node_modules/react"),
    )
    assert found["workbox-core"].reasons == (audit.BUNDLED,)
    assert not found["workbox-build"].blocking
    assert not found["react"].blocking


@pytest.mark.parametrize(
    "malicious",
    [
        advisory("Malware in chalk", "critical", ["CWE-506"]),
        advisory("debug@4.4.2 contains malware after npm account takeover", "high", ["CWE-506"]),
        advisory("Embedded malware in ua-parser-js", "high", ["CWE-506", "CWE-912"]),
        advisory("Malicious Package in flatmap-stream", "critical", []),
    ],
)
def test_malicious_build_tool_blocks(malicious):
    # A hijacked build tool runs in CI and writes the committed bundle.
    found = classify(vulnerable("rollup-helper", malicious), vulnerable("vite", "rollup-helper"))
    assert found["rollup-helper"].reasons == (audit.MALICIOUS,)
    assert not found["vite"].blocking


def test_blocking_findings_sort_first_then_by_severity():
    findings = audit.classify(
        report(
            vulnerable("terser", advisory("t"), severity="critical"),
            vulnerable("react", advisory("r"), severity="low"),
            vulnerable("esbuild", advisory("e"), severity="high"),
        ),
        report(vulnerable("react", advisory("r"))),
        BUNDLED,
    )
    assert [f.name for f in findings] == ["react", "terser", "esbuild"]


@pytest.mark.parametrize(
    "output",
    [
        "",
        "npm error network timeout",
        '{"message": "503 Service Unavailable", "statusCode": 503}',
        '{"auditReportVersion": 1, "advisories": {}}',
        '{"auditReportVersion": 2, "vulnerabilities": []}',
        "[]",
    ],
)
def test_unusable_audit_output_fails_closed(output):
    with pytest.raises(audit.AuditError):
        audit.parse_report(output)


def test_runtime_report_must_be_a_subset_of_the_full_report():
    with pytest.raises(audit.AuditError):
        audit.classify(report(), report(vulnerable("react", advisory("r"))), BUNDLED)


@pytest.mark.parametrize(
    "source,expected",
    [
        ("../../../home/ci/web-ui/node_modules/react/cjs/react.production.min.js",
         "node_modules/react"),
        ("node_modules/workbox-core/_private/logger.js", "node_modules/workbox-core"),
        ("../node_modules/@tanstack/query-core/build/modern/query.js",
         "node_modules/@tanstack/query-core"),
        ("../node_modules/a/node_modules/@scope/b/index.js",
         "node_modules/a/node_modules/@scope/b"),
        ("..\\node_modules\\react-dom\\index.js", "node_modules/react-dom"),
        ("../../web-ui/src/api/client.ts", None),
        ("../../../tmp/05a1ecb78c88/sw.js", None),
    ],
)
def test_sourcemap_source_maps_to_lockfile_key(source, expected):
    assert audit.node_path(source) == expected


def write_build(root, sources, name="index.js", size=5000, with_map=True):
    script = root / name
    script.parent.mkdir(parents=True, exist_ok=True)
    script.write_text("x" * size)
    if with_map:
        source_map = script.with_name(script.name + ".map")
        source_map.write_text(json.dumps({"version": 3, "sources": sources}))


LOCK = {
    "node_modules/react": {"version": "18.3.1"},
    "node_modules/workbox-core": {"version": "7.4.1", "dev": True},
    "node_modules/terser": {"version": "5.51.4", "dev": True},
}


def test_bundle_measurement_reads_every_script(tmp_path):
    write_build(tmp_path, ["../node_modules/react/index.js", "../src/main.tsx"], "assets/app.js")
    write_build(tmp_path, ["node_modules/workbox-core/_version.js"], "workbox-1.js")
    write_build(tmp_path, [], "registerSW.js", size=134, with_map=False)
    assert audit.shipped_nodes(tmp_path, LOCK) == {
        "node_modules/react", "node_modules/workbox-core",
    }


def test_bundle_measurement_fails_closed(tmp_path):
    with pytest.raises(audit.AuditError, match="no scripts"):
        audit.shipped_nodes(tmp_path, LOCK)
    # A sizeable script without a sourcemap could hide a package.
    write_build(tmp_path / "unmapped", [], "vendor.js", with_map=False)
    with pytest.raises(audit.AuditError, match="no sourcemap"):
        audit.shipped_nodes(tmp_path / "unmapped", LOCK)
    write_build(tmp_path / "empty", [])
    with pytest.raises(audit.AuditError, match="lists no sources"):
        audit.shipped_nodes(tmp_path / "empty", LOCK)
    (tmp_path / "broken").mkdir()
    (tmp_path / "broken/index.js").write_text("x")
    (tmp_path / "broken/index.js.map").write_text("not json")
    with pytest.raises(audit.AuditError, match="not a readable sourcemap"):
        audit.shipped_nodes(tmp_path / "broken", LOCK)
    # Code the lockfile does not describe cannot be matched to advisories.
    write_build(tmp_path / "unknown", ["node_modules/react/a.js", "node_modules/left-pad/a.js"])
    with pytest.raises(audit.AuditError, match="left-pad"):
        audit.shipped_nodes(tmp_path / "unknown", LOCK)
    # Seeing no runtime dependency at all means the measurement is not working.
    write_build(tmp_path / "blind", ["node_modules/workbox-core/a.js"])
    with pytest.raises(audit.AuditError, match="no runtime dependency"):
        audit.shipped_nodes(tmp_path / "blind", LOCK)


def run_audit_command(monkeypatch, tmp_path, full, runtime=None, *extra):
    web_ui = tmp_path / "web-ui"
    web_ui.mkdir(exist_ok=True)
    (web_ui / "package-lock.json").write_text(json.dumps({"packages": LOCK}))
    write_build(tmp_path / "build", ["node_modules/react/index.js"])
    monkeypatch.delenv("GITHUB_ACTIONS", raising=False)
    monkeypatch.setattr(
        audit, "run_audit", lambda _dir, *args: (runtime or report()) if args else full,
    )
    return audit.main([
        "audit", "--web-ui", str(web_ui), "--build-dir", str(tmp_path / "build"), *extra,
    ])


def test_exit_status_follows_blocking_findings(monkeypatch, tmp_path, capsys):
    terser = vulnerable("terser", advisory("Terser: sourcemap leak"))
    react = vulnerable("react", advisory("react: xss", "high"), severity="high")
    assert run_audit_command(monkeypatch, tmp_path, report()) == 0
    assert run_audit_command(monkeypatch, tmp_path, report(terser)) == 0
    assert "Build-only: reported, not blocking" in capsys.readouterr().out
    assert run_audit_command(monkeypatch, tmp_path, report(terser, react), report(react)) == 1
    assert "BLOCKING" in capsys.readouterr().out
    # The scheduled workflow reports blocking findings instead of failing on them.
    report_dir = tmp_path / "report"
    assert run_audit_command(
        monkeypatch, tmp_path, report(terser, react), report(react),
        "--report-only", "--report-dir", str(report_dir),
    ) == 0
    restored = audit.load_findings(report_dir / "report.json")
    assert [(f.name, f.blocking) for f in restored] == [("react", True), ("terser", False)]


def test_untrusted_audit_exits_two(monkeypatch, tmp_path, capsys):
    def offline(_dir, *args):
        raise audit.AuditError("npm audit could not complete: 503")

    web_ui = tmp_path / "web-ui"
    web_ui.mkdir()
    (web_ui / "package-lock.json").write_text(json.dumps({"packages": LOCK}))
    write_build(tmp_path / "build", ["node_modules/react/index.js"])
    monkeypatch.setattr(audit, "run_audit", offline)
    args = ["audit", "--web-ui", str(web_ui), "--build-dir", str(tmp_path / "build")]
    assert audit.main(args) == 2
    assert audit.main([*args, "--report-only"]) == 2
    assert "503" in capsys.readouterr().err


def test_github_annotations_and_summary(monkeypatch, tmp_path, capsys):
    summary = tmp_path / "summary.md"
    monkeypatch.setenv("GITHUB_ACTIONS", "true")
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    findings = audit.classify(
        report(
            vulnerable("terser", advisory("Terser: leak\n::error::injected")),
            vulnerable("react", advisory("react: xss")),
        ),
        report(vulnerable("react", advisory("react: xss"))),
        BUNDLED,
    )
    audit.annotate(findings)
    out = capsys.readouterr().out.splitlines()
    assert out[0].startswith("::error title=Dashboard advisory blocks::react ")
    assert out[1].startswith("::warning title=Dashboard build-tool advisories (not blocking)::")
    # Advisory text never starts an output line, so it cannot issue workflow commands.
    assert len(out) == 2 and "\n::error::injected" not in audit.console_report(findings)
    assert "### Blocking" in summary.read_text() and "### Build-only" in summary.read_text()


def outside_code(markdown):
    """Drop code spans: a run of N backticks closes at the next run of exactly N."""
    return re.sub(r"(?<!`)(`+)(?!`).+?(?<!`)\1(?!`)", "", markdown)


def test_markdown_cannot_mention_or_link_arbitrarily():
    findings = audit.classify(
        report(
            vulnerable("@ctrl/tinycolor", advisory(
                "Malware in @ctrl/tinycolor: see `x` [here](https://evil.example) @someone",
                "critical", ["CWE-506"], url="https://evil.example/GHSA-aaaa-bbbb-cccc",
            ), severity="critical", fix=False),
            vulnerable("terser", advisory("Terser: leak")),
            vulnerable("vite", "@scope/helper", fix={
                "name": "@scope/helper", "version": "2.0.0", "isSemVerMajor": True,
            }),
        ),
        report(),
        BUNDLED,
    )
    text = audit.markdown_report(findings)
    assert "fixed by moving to `@scope/helper@2.0.0` (a breaking change)" in text
    assert "@" not in outside_code(text) and "evil.example" not in outside_code(text)
    assert f"[GHSA-6jpm-p5cq-9q44]({GHSA})" in text
    assert "``Malware in @ctrl/tinycolor: see `x` [here]" in text
    assert "no fixed version is published yet" in text


class FakeApi:
    def __init__(self, issues=(), label_exists=False):
        self.issues, self.label_exists, self.calls = list(issues), label_exists, []

    def __call__(self, method, path, payload=None):
        self.calls.append((method, path, payload))
        if method == "GET":
            return self.issues
        if path == "labels" and self.label_exists:
            raise HTTPError("https://api.github.com", 422, "exists", None, None)
        return {}

    def writes(self):
        return [(method, path) for method, path, _ in self.calls if method != "GET"]


def findings_for(*entries, runtime=()):
    return list(classify(*entries, runtime=runtime).values())


def issue(number, body="", login="github-actions[bot]", **extra):
    return {"number": number, "body": body, "user": {"login": login}, **extra}


TERSER = vulnerable("terser", advisory("Terser: sourcemap leak"))
REACT = vulnerable("react", advisory("react: xss", url="https://github.com/advisories/GHSA-aaaa-bbbb-cccc"))


@pytest.mark.parametrize("label_exists", [False, True])
def test_issue_opens_once_for_new_advisories(label_exists):
    api = FakeApi(label_exists=label_exists)
    findings = findings_for(TERSER, REACT, runtime={"react"})
    assert audit.sync_issue(api, findings) == "opened"
    assert api.writes() == [("POST", "labels"), ("POST", "issues")]
    created = api.calls[-1][2]
    assert created["title"] == "Dashboard dependency advisories: 1 blocking, 1 build-only"
    assert created["labels"] == ["dashboard-audit"]
    assert f"<!-- dashboard-audit:{audit.fingerprint(findings)} -->" in created["body"]
    assert "`terser`" in created["body"] and "closes itself" in created["body"]


def test_issue_stays_quiet_until_the_advisory_set_changes():
    before = findings_for(TERSER)
    api = FakeApi()
    audit.sync_issue(api, before)
    existing = issue(7, api.calls[-1][2]["body"])

    quiet = FakeApi([existing])
    assert audit.sync_issue(quiet, before) == "unchanged"
    assert quiet.writes() == []

    changed = FakeApi([existing])
    after = findings_for(TERSER, REACT, runtime={"react"})
    assert audit.sync_issue(changed, after, "https://github.com/o/r/actions/runs/1") == "updated"
    assert changed.writes() == [("PATCH", "issues/7"), ("POST", "issues/7/comments")]
    assert changed.calls[1][2]["title"].endswith("1 blocking, 1 build-only")
    assert "actions/runs/1" in changed.calls[2][2]["body"]
    # A fix becoming available is a change worth a notification too.
    unfixed = findings_for(vulnerable("terser", advisory("Terser: sourcemap leak"), fix=False))
    assert audit.fingerprint(unfixed) != audit.fingerprint(before)


def test_issue_closes_when_the_audit_is_clean():
    api = FakeApi([issue(7, "old")])
    assert audit.sync_issue(api, []) == "closed"
    assert api.writes() == [("POST", "issues/7/comments"), ("PATCH", "issues/7")]
    assert api.calls[-1][2] == {"state": "closed", "state_reason": "completed"}
    assert audit.sync_issue(FakeApi(), []) == "clean"


def test_only_the_workflows_own_issue_is_touched():
    # Same label, but opened by a person or actually a pull request: leave both alone.
    api = FakeApi([issue(3, login="someone"), issue(4, pull_request={})])
    assert audit.sync_issue(api, []) == "clean"
    assert api.writes() == []
    assert audit.sync_issue(api, findings_for(TERSER)) == "opened"


def test_report_artifact_is_data_not_markup(tmp_path):
    target = tmp_path / "report.json"
    target.write_text(json.dumps({"findings": [{
        "name": "evil\n::error::x", "severity": "catastrophic", "reasons": ["made up", "x"],
        "advisories": [{"severity": "high", "title": "t\r\n@everyone", "url": "javascript:x"}],
        "via": ["@org/pkg"], "fix": "npm audit fix", "breaking": "yes",
    }]}))
    (finding,) = audit.load_findings(target)
    assert finding.name == "evil ::error::x" and finding.severity == "unknown"
    assert finding.reasons == () and finding.breaking is False
    text = audit.markdown_report([finding])
    assert "javascript:" not in outside_code(text) and "@" not in outside_code(text)
    for broken in ("{}", "[]", '{"findings": [{"name": "x"}]}', "not json"):
        target.write_text(broken)
        with pytest.raises(audit.AuditError):
            audit.load_findings(target)
    with pytest.raises(audit.AuditError):
        audit.load_findings(tmp_path / "missing.json")


def load_workflow(name):
    import yaml

    return yaml.load(
        (path.parents[1] / "workflows" / name).read_text(), Loader=yaml.BaseLoader,
    )


def test_pull_request_gate_runs_the_ship_based_audit():
    steps = load_workflow("tests.yml")["jobs"]["dashboard"]["steps"]
    commands = [step.get("run", "") for step in steps]
    gate = commands.index("python3 .github/scripts/dashboard_audit.py audit")
    assert commands.index("npm ci") < gate < commands.index("npm run typecheck && npm run build")
    # The full-tree audit must not come back as a blocking step, nor be made optional.
    assert not any(command.strip().startswith("npm audit") for command in commands)
    assert "continue-on-error" not in steps[gate] and "if" not in steps[gate]


def test_scheduled_audit_keeps_the_issue_token_away_from_npm():
    workflow = load_workflow("dashboard-audit.yml")
    assert {"schedule", "workflow_dispatch", "push"} <= workflow["on"].keys()
    assert workflow["on"]["push"]["branches"] == ["main"]
    assert workflow["permissions"] == {"contents": "read"}
    jobs = workflow["jobs"]
    assert "permissions" not in jobs["audit"]
    assert all(
        step["with"]["persist-credentials"] == "false"
        for job in jobs.values() for step in job["steps"]
        if step.get("uses", "").startswith("actions/checkout@")
    )
    assert any("audit --report-only" in step.get("run", "") for step in jobs["audit"]["steps"])
    report_job = jobs["report"]
    assert report_job["needs"] == "audit"
    assert report_job["permissions"] == {"contents": "read", "issues": "write"}
    text = json.dumps(report_job["steps"])
    assert "npm" not in text and "setup-node" not in text
    assert sum("GH_TOKEN" in step.get("env", {}) for job in jobs.values()
               for step in job["steps"]) == 1

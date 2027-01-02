"""The in-app docs wiki is a client-side SPA route; the backend just needs to
serve the SPA shell at /docs (and not collide with FastAPI's own API docs)."""

from __future__ import annotations

import re
from pathlib import Path

import pytest
import typer.main
from fastapi.testclient import TestClient

from tailcam.jarvis_cli import jarvis_app

ROOT = Path(__file__).resolve().parents[1]
MANUAL = ROOT / "web-ui" / "src" / "docs"
PAGES = {
    page.stem: page.read_text(encoding="utf-8") for page in sorted((MANUAL / "md").glob("*.md"))
}


@pytest.fixture
def spa_client(tmp_path, monkeypatch, context):
    from tailcam.web import app as web_app

    spa = tmp_path / "spa"
    spa.mkdir()
    (spa / "assets").mkdir()
    (spa / "index.html").write_text('<div id="root"></div>')
    (spa / "manifest.webmanifest").write_text('{"name":"TailCam"}')
    (tmp_path / "outside.txt").write_text("outside dashboard directory")
    monkeypatch.setattr(web_app, "_SPA_DIR", spa)
    with TestClient(web_app.create_app(context=context), base_url="http://localhost") as client:
        yield client


def test_spa_rejects_encoded_parent_traversal(spa_client):
    response = spa_client.get("/%2e%2e/outside.txt")
    assert response.status_code == 404
    assert "outside dashboard directory" not in response.text


def test_spa_rejects_symlink_escape(spa_client, tmp_path):
    try:
        (tmp_path / "spa" / "outside.txt").symlink_to(tmp_path / "outside.txt")
    except OSError:
        pytest.skip("Creating symlinks requires privileges on this platform")
    response = spa_client.get("/outside.txt")
    assert response.status_code == 404
    assert "outside dashboard directory" not in response.text


def test_spa_still_serves_public_files_and_client_routes(spa_client):
    assert spa_client.get("/manifest.webmanifest").json() == {"name": "TailCam"}
    assert 'id="root"' in spa_client.get("/docs/installation").text


def test_docs_route_serves_spa(client):
    resp = client.get("/docs")
    assert resp.status_code == 200
    assert "text/html" in resp.headers["content-type"]
    assert 'id="root"' in resp.text  # the SPA shell, not Swagger UI


def test_docs_slug_route_serves_spa(client):
    resp = client.get("/docs/cameras")
    assert resp.status_code == 200
    assert 'id="root"' in resp.text


def test_api_docs_relocated_off_docs(client):
    # Swagger UI moved to /api-docs so /docs can host the wiki.
    swagger = client.get("/api-docs")
    assert swagger.status_code == 200
    assert "swagger" in swagger.text.lower()
    assert client.get("/openapi.json").status_code == 200


# --- the manual itself (web-ui/src/docs) -------------------------------------


def _without_fences(page: str) -> str:
    return re.sub(r"^[ \t]*```.*?^[ \t]*```[^\n]*$", "", page, flags=re.M | re.S)


def _anchors(page: str) -> set[str]:
    """The ids that web-ui/src/components/Markdown.tsx gives the headings (its slugify)."""
    headings = re.findall(r"^#{1,6}\s+(.*)$", _without_fences(page), flags=re.M)
    return {
        re.sub(r"\s+", "-", re.sub(r"[^\w\s-]", "", heading.lower(), flags=re.A).strip())
        for heading in headings
    }


def test_every_manual_page_is_registered():
    index = (MANUAL / "index.ts").read_text(encoding="utf-8")
    imported = dict(
        re.findall(r'^import (\w+) from "\./md/([\w-]+)\.md\?raw";$', index, flags=re.M)
    )
    entries = re.findall(r'\{ slug: "([\w-]+)", .*?body: (\w+),', index)
    assert sorted(imported.values()) == sorted(PAGES)
    # The address of a page is the name of its file, and no page is there twice.
    assert sorted(entries) == sorted((slug, name) for name, slug in imported.items())


def test_the_manual_keeps_each_group_together():
    # Docs.tsx starts a new group whenever the name changes, so a stray page would repeat a heading.
    groups = re.findall(r'group: "([^"]+)"', (MANUAL / "index.ts").read_text(encoding="utf-8"))
    runs = [group for i, group in enumerate(groups) if i == 0 or groups[i - 1] != group]
    assert len(runs) == len(set(runs))


def test_links_between_manual_pages_resolve():
    broken = []
    for slug, page in PAGES.items():
        text = re.sub(r"`[^`\n]+`", "", _without_fences(page))
        for target in re.findall(r"(?<!!)\[[^\]]+\]\(([^)\s]+)\)", text):
            if re.match(r"https?://", target):
                continue
            to, _, anchor = target.partition("#")
            to = to or slug
            if to not in PAGES or (anchor and anchor not in _anchors(PAGES[to])):
                broken.append(f"{slug}.md: {target}")
    assert broken == []


def test_the_manual_names_only_real_jarvis_commands():
    group = typer.main.get_command(jarvis_app)
    real = {
        name: {option for param in command.params for option in param.opts}
        for name, command in group.commands.items()
        if not command.hidden
    }
    texts = {f"{slug}.md": page for slug, page in PAGES.items()}
    for path in (ROOT / "README.md", ROOT / "TESTING.md", *(ROOT / "docs").rglob("*.md")):
        texts[str(path.relative_to(ROOT))] = path.read_text(encoding="utf-8")
    wrong, named = [], {}
    for page, text in texts.items():
        for name, options in re.findall(r"tailcam jarvis ([a-z][\w-]*)((?: --[\w-]+)*)", text):
            named.setdefault(page, set()).add(name)
            if name not in real or not set(options.split()) <= real[name]:
                wrong.append(f"{page}: tailcam jarvis {name}{options}")
    assert wrong == []
    for page in ("jarvis.md", "cli.md"):  # the two that promise the whole list
        assert named[page] == set(real)


def test_the_jarvis_page_suits_the_manuals_renderer():
    # Markdown.tsx ends a list at a wrapped line, and cuts a table row at every "|".
    lines = _without_fences(PAGES["jarvis"]).split("\n")
    for before, line in zip(lines, lines[1:], strict=False):
        if re.match(r"\s*([-*+]|\d+\.)\s", before):
            assert not line.strip() or re.match(r"\s*([-*+]|\d+\.)\s", line), line
        if before.startswith("|") and line.startswith("|"):
            assert before.count("|") == line.count("|"), line


def test_nothing_shipped_names_the_private_repository():
    # Jarvis's source is also kept in a repository that nobody outside can open.
    name = "-".join(("project", "jarvis"))
    places = [path for path in ROOT.iterdir() if path.is_file()]
    for folder in ("src", "docs", "web-ui/src", "tests", "examples", "marketplace", ".github"):
        places += [path for path in (ROOT / folder).rglob("*") if path.is_file()]
    found = [
        str(path.relative_to(ROOT))
        for path in places
        if "__pycache__" not in path.parts and name.encode() in path.read_bytes().lower()
    ]
    assert found == []

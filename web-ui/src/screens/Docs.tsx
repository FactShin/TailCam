import { useEffect, useMemo, useState } from "react";
import { useNavigate, useParams } from "react-router-dom";

import { Markdown, extractHeadings } from "../components/Markdown";
import { useNativeServer } from "../api/hooks";
import {
  DEFAULT_DOC,
  DOC_GROUPS,
  DOC_ORDER,
  docBody,
  getDoc,
  searchDocs,
} from "../docs";
import { IconBook, IconChevL, IconChevR, IconSearch } from "../icons";

export function Docs() {
  const { slug } = useParams();
  const navigate = useNavigate();
  const doc = getDoc(slug);
  const [query, setQuery] = useState("");
  // The manual covers both generations of TailCam; show the one in use.
  const native = useNativeServer();
  const body = doc ? docBody(doc, native) : "";
  const shown = (slug: string) => native || !getDoc(slug)?.nativeOnly;

  const results = useMemo(
    () => searchDocs(query).filter((hit) => native || !hit.doc.nativeOnly),
    [query, native],
  );
  const headings = useMemo(() => extractHeadings(body), [body]);

  // Scroll back to the top whenever the active doc changes.
  useEffect(() => {
    document.querySelector(".content")?.scrollTo({ top: 0 });
    window.scrollTo({ top: 0 });
  }, [slug]);

  if (!doc) {
    return (
      <div className="screen">
        <div className="empty">
          <div className="empty-ic"><IconBook size={32} /></div>
          <div className="empty-title">Doc not found</div>
          <p className="empty-sub">That documentation page doesn't exist.</p>
          <button className="btn btn-primary btn-md" onClick={() => navigate(`/docs/${DEFAULT_DOC}`)}>
            Go to the docs home
          </button>
        </div>
      </div>
    );
  }

  const order = DOC_ORDER.filter(shown);
  const idx = order.indexOf(doc.slug);
  const prev = idx > 0 ? getDoc(order[idx - 1]) : undefined;
  const next = idx >= 0 && idx < order.length - 1 ? getDoc(order[idx + 1]) : undefined;

  const go = (s: string) => navigate(`/docs/${s}`);

  return (
    <div className="screen docs-screen">
      <div className="docs-layout">
        {/* Left rail: search + grouped navigation */}
        <aside className="docs-side">
          <div className="docs-search">
            <IconSearch size={14} />
            <input
              type="text"
              placeholder="Search the docs…"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              aria-label="Search documentation"
            />
            {query && (
              <button className="docs-search-clear" onClick={() => setQuery("")} aria-label="Clear search">
                ✕
              </button>
            )}
          </div>

          <nav className="docs-nav">
            {query ? (
              results.length ? (
                <div className="docs-results">
                  {results.map((hit) => (
                    <button
                      key={hit.doc.slug}
                      className={`docs-result ${hit.doc.slug === doc.slug ? "is-on" : ""}`}
                      onClick={() => go(hit.doc.slug)}
                    >
                      <span className="docs-result-title">{hit.doc.title}</span>
                      <span className="docs-result-snip">{hit.snippet}</span>
                    </button>
                  ))}
                </div>
              ) : (
                <p className="docs-noresults">No matches for “{query}”.</p>
              )
            ) : (
              DOC_GROUPS.map((grp) => (
                <div key={grp.group} className="docs-group">
                  <div className="docs-group-label">{grp.group}</div>
                  {grp.docs.filter((d) => shown(d.slug)).map((d) => (
                    <button
                      key={d.slug}
                      className={`docs-link ${d.slug === doc.slug ? "is-on" : ""}`}
                      onClick={() => go(d.slug)}
                      aria-current={d.slug === doc.slug ? "page" : undefined}
                    >
                      {d.title}
                    </button>
                  ))}
                </div>
              ))
            )}
          </nav>
        </aside>

        {/* Center: the rendered document */}
        <article className="docs-main panel">
          <div className="docs-head">
            <div className="kicker">
              <span className="kicker-rule" />
              <span className="microlabel lit">Documentation</span>
            </div>
            <h1 className="screen-title">{doc.title}</h1>
            <p className="screen-sub">{doc.summary}</p>
          </div>

          {native && doc.nativeNote && (
            <div className="docs-note">
              This node runs TailCam 2, a native program. Where this page says{" "}
              <code>pip install &apos;tailcam[something]&apos;</code>, run{" "}
              <code>tailcam addon install something</code> instead, and where it mentions a
              Python environment, see{" "}
              <a href="/docs/python-addon" onClick={(e) => { e.preventDefault(); go("python-addon"); }}>
                The Python add-on
              </a>
              .
            </div>
          )}
          <Markdown key={`${doc.slug}-${native}`} source={body} />

          <nav className="docs-pager">
            {prev ? (
              <button className="docs-pager-btn" onClick={() => go(prev.slug)}>
                <IconChevL size={15} />
                <span><span className="docs-pager-dir">Previous</span><span className="docs-pager-title">{prev.title}</span></span>
              </button>
            ) : <span />}
            {next ? (
              <button className="docs-pager-btn docs-pager-next" onClick={() => go(next.slug)}>
                <span><span className="docs-pager-dir">Next</span><span className="docs-pager-title">{next.title}</span></span>
                <IconChevR size={15} />
              </button>
            ) : <span />}
          </nav>
        </article>

        {/* Right rail: on-page table of contents */}
        <aside className="docs-toc">
          {headings.length > 0 && (
            <>
              <div className="docs-toc-label">On this page</div>
              <ul>
                {headings.map((h) => (
                  <li key={h.id} className={h.depth >= 3 ? "is-sub" : ""}>
                    <a
                      href={`#${h.id}`}
                      onClick={(e) => {
                        e.preventDefault();
                        document.getElementById(h.id)?.scrollIntoView({ behavior: "smooth" });
                      }}
                    >
                      {h.text}
                    </a>
                  </li>
                ))}
              </ul>
            </>
          )}
        </aside>
      </div>
    </div>
  );
}

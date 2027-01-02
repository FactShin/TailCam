// Talks to the hub, on this page's own address only. Every failure becomes a HubError whose
// message can be shown to a person as it is.

const KEY = 'jarvis.token';
let memory = null; // used when the browser refuses storage, as some private windows do

export const token = {
  get() { try { return localStorage.getItem(KEY) || memory; } catch { return memory; } },
  set(value) { memory = value; try { localStorage.setItem(KEY, value); } catch { /* kept in memory */ } },
  clear() { memory = null; try { localStorage.removeItem(KEY); } catch { /* nothing was stored */ } },
};

export class HubError extends Error {
  constructor(code, message, status = 0) {
    super(message);
    this.code = code;
    this.status = status;
  }
}

export async function call(path, { method = 'GET', body, timeout = 10000, keepalive = false } = {}) {
  const stop = new AbortController();
  const timer = setTimeout(() => stop.abort(), timeout);
  let res, data = null;
  try {
    res = await fetch(path, {
      method,
      keepalive,
      signal: stop.signal,
      cache: 'no-store',
      headers: { Authorization: `Bearer ${token.get()}`, ...(body && { 'Content-Type': 'application/json' }) },
      body: body && JSON.stringify(body),
    });
    const text = await res.text();
    try { data = JSON.parse(text); } catch { /* not from the hub: handled below */ }
  } catch {
    throw new HubError('unreachable', "Can't reach your hub. Is your computer awake and on Tailscale?");
  } finally {
    clearTimeout(timer);
  }
  if (res.ok && data) return data;
  if (data?.error?.code) throw new HubError(data.error.code, data.error.message, res.status);
  // Tailscale answers by itself when the computer is up but the hub program is not.
  throw new HubError('hub_stopped', 'Your computer answered, but the Jarvis hub is not running on it. Start the hub, then try again.', res.status);
}

/** Pulls the token out of a pairing link, or returns why it can't. */
export function readLink(text) {
  const raw = text.trim();
  if (!raw) return { why: 'Paste the link from your computer first.' };
  let url;
  try { url = new URL(raw); } catch { return { why: "That isn't a pairing link. It starts with https:// and ends with a long code." }; }
  let found, host = url.host;
  if (url.protocol === 'jarvis:') {
    found = url.searchParams.get('token');
    try { host = new URL(url.searchParams.get('hub')).host; } catch { host = location.host; }
  } else {
    found = new URLSearchParams(url.hash.slice(1)).get('token');
  }
  if (!found) return { why: "That link has no pairing code in it. Copy the whole link, right to the end." };
  // The hub's own computer may show a local address; the code in it is the same.
  const local = /^(localhost|127\.0\.0\.1|\[::1\])(:|$)/;
  if (host !== location.host && !local.test(host) && !local.test(location.host)) {
    return { why: `That link is for ${host}. Open the link itself to pair with that computer.` };
  }
  return { token: found };
}

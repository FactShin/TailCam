// A stand-in for the hub that follows docs/jarvis-contract.md, and a stand-in for OpenAI that is a second
// browser page with a real WebRTC connection, a real voice track and a real 'oai-events' channel.
import http from 'node:http';
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const WEB = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../src/tailcam/jarvis/web');
const TYPES = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.svg': 'image/svg+xml', '.png': 'image/png', '.woff2': 'font/woff2', '.webmanifest': 'application/manifest+json', '.txt': 'text/plain' };
// Same policy as the hub: anything inline or from elsewhere fails here too.
const CSP = "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data: blob:; media-src 'self' blob: mediastream:; connect-src 'self'; worker-src 'self'; manifest-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

export const TOKEN = 'test-token-not-a-secret-000000000000000000';

export class StubHub {
  constructor() { this.reset(); }

  reset() {
    this.token = TOKEN;
    this.down = false;         // computer asleep: connections are cut
    this.noHub = false;        // Tailscale answers, the hub does not
    this.refuse = null;        // [status, code, message] for the next POST
    this.deny = false;
    this.session = null;
    this.posts = [];
    this.deletes = [];
    this.starting = Promise.resolve();
    this.polls = 0;
    this.status = {
      version: '0.1.0', ready: true, problems: [], voice_model: 'gpt-live-1.2', brain_model: 'gpt-6.3-astra',
      tailcam: { connected: true, cameras: 3, message: '3 cameras' },
      limits: { max_session_seconds: 900, daily_usd: 5 }, spend: { today_usd: 0.42, estimate: true }, active_session: null, phone_app: true,
    };
  }

  async listen() {
    this.server = http.createServer((q, r) => this.serve(q, r));
    await new Promise((done) => this.server.listen(0, '127.0.0.1', done));
    this.url = `http://127.0.0.1:${this.server.address().port}/`;
  }

  async serve(q, r) {
    if (this.down) return q.socket.destroy();
    const { pathname } = new URL(q.url, this.url);
    r.setHeader('Content-Security-Policy', CSP);
    r.setHeader('Cache-Control', 'no-store');
    const send = (code, body) => { r.writeHead(code, { 'content-type': 'application/json' }); r.end(JSON.stringify(body)); };
    const fail = (code, name, message) => send(code, { error: { code: name, message } });
    if (!pathname.startsWith('/api/')) {
      const file = path.join(WEB, pathname === '/' ? 'index.html' : pathname);
      try {
        const data = await readFile(file);
        r.writeHead(200, { 'content-type': TYPES[path.extname(file)] ?? 'application/octet-stream' });
        return r.end(data);
      } catch { return fail(404, 'not_found', 'There is nothing at that address.'); }
    }
    if (this.noHub) { r.writeHead(502, { 'content-type': 'text/plain' }); return r.end('bad gateway'); }
    if (q.headers.authorization !== `Bearer ${this.token}`) return fail(401, 'unauthorized', "This device isn't paired with the hub. Scan the pairing code again.");
    if (pathname === '/api/status') return send(200, this.status);
    if (pathname === '/api/sessions' && q.method === 'POST') {
      let text = '';
      for await (const part of q) text += part;
      const body = JSON.parse(text);
      this.posts.push(body);
      if (this.refuse) return fail(...this.refuse);
      // One at a time, as the hub does it: the next request waits until this one has its answer.
      const before = this.starting;
      let done;
      this.starting = new Promise((r) => { done = r; });
      r.on('close', done);
      await before;
      if (this.session && this.session.state !== 'ended' && !body.replace) return fail(409, 'session_active', 'Jarvis is already running on another device.');
      const sdp = await this.peer.evaluate((offer) => window.answer(offer), body.sdp);
      this.session = { id: `live_${this.posts.length}`, mode: body.mode, state: 'active', born: Date.now(), cost: 0, activity: [], reason: null, ahead: 0 };
      return send(201, { session_id: this.session.id, sdp, mode: body.mode, max_seconds: 900 });
    }
    const id = pathname.split('/').pop();
    if (!this.session || this.session.id !== id) return fail(404, 'not_found', 'That session is not known. It may be from before the hub restarted.');
    if (q.method === 'DELETE') { this.deletes.push(id); this.end('closed'); } else this.polls++;
    const s = this.session, elapsed = s.final ?? Math.round((Date.now() - s.born) / 1000) + s.ahead;
    if (s.state === 'ended') s.final = elapsed;
    send(200, { session_id: id, state: s.state, mode: s.mode, elapsed_seconds: elapsed, remaining_seconds: 900 - elapsed, cost_usd: s.cost, activity: s.activity, ended_reason: s.reason });
  }

  did(kind, text) { this.session.activity.push({ id: this.session.activity.length + 1, at: new Date().toISOString(), kind, text }); }
  end(reason) { if (this.session.state !== 'ended') Object.assign(this.session, { state: 'ended', reason }); }

  /** Turns an empty page into the far end of the call. */
  async usePeer(page) {
    this.peer = page;
    await page.goto('about:blank');
    await page.evaluate(() => {
      const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
      window.got = [];
      window.answer = async (sdp) => {
        window.pc?.close();
        const pc = window.pc = new RTCPeerConnection();
        const engine = window.engine ??= new AudioContext();
        await engine.resume();
        const out = engine.createMediaStreamDestination();
        const gain = window.gain = engine.createGain();
        const tone = engine.createOscillator();
        tone.type = 'sawtooth';
        tone.frequency.value = 140;
        gain.gain.value = 0;
        tone.connect(gain).connect(out);
        tone.start();
        pc.ondatachannel = ({ channel }) => {
          window.channel = channel;
          channel.onmessage = (e) => window.got.push(JSON.parse(e.data));
          channel.onopen = () => window.hold || send({ type: 'session.started', session: {} });
          if (channel.readyState === 'open') channel.onopen();
        };
        // Sound is only decoded, and so only measured, when something plays it.
        pc.ontrack = (e) => { if (e.track.kind === 'audio') { const a = window.ear = new Audio(); a.srcObject = new MediaStream([e.track]); a.play(); } };
        await pc.setRemoteDescription({ type: 'offer', sdp });
        pc.addTrack(out.stream.getAudioTracks()[0], out.stream);
        await pc.setLocalDescription(await pc.createAnswer());
        for (let i = 0; pc.iceGatheringState !== 'complete' && i < 50; i++) await sleep(20);
        return pc.localDescription.sdp;
      };
      window.send = (e) => window.channel.send(JSON.stringify({ event_id: 'evt', ...e }));
      window.at = 0;
      window.say = async (side, text, ms = 0) => {
        const words = text.match(/\S+\s*/g);
        for (const [i, delta] of words.entries()) {
          if (ms && side === 'output') window.gain.gain.value = 0.12 + 0.3 * Math.random();
          send({ type: `session.${side}_transcript.delta`, delta: i ? delta : ' ' + delta, start_ms: window.at, end_ms: window.at += 200 });
          if (ms) await sleep(ms / words.length);
        }
        window.gain.gain.value = 0;
        window.at += 300;
      };
      window.inbound = async () => {
        const all = [...(await window.pc.getStats()).values()];
        const of = (kind) => all.find((s) => s.type === 'inbound-rtp' && s.kind === kind);
        const codec = all.find((s) => s.id === of('video')?.codecId)?.mimeType;
        return { frames: of('video')?.framesDecoded ?? 0, width: of('video')?.frameWidth, codec, audio: of('audio')?.packetsReceived ?? 0, energy: of('audio')?.totalAudioEnergy ?? 0 };
      };
    });
  }
}

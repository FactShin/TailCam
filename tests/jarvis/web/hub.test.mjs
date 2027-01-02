// The web app against the real hub, with tests/fake_openai.py in OpenAI's place.
//   JARVIS_PYTHON=/path/to/venv/bin/python node --test tests/jarvis/web/hub.test.mjs
// The Python needs the hub's own requirements and its "test" extra. TAILCAM_URL points the hub at a
// running TailCam; without one the test still passes, and expects the hub to say it can't see it.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { after, before, test } from 'node:test';
import { fileURLToPath } from 'node:url';

const { chromium } = createRequire(import.meta.url)('playwright');
const HUB = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..');
const PYTHON = process.env.JARVIS_PYTHON ?? 'python3';
const TAILCAM = process.env.TAILCAM_URL ?? 'http://127.0.0.1:8088';
const running = [];
let home, base, fake, token, browser;

const freePort = () => new Promise((done) => { const s = createServer().listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => done(port)); }); });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(check, what, tries = 150) {
  for (let i = 0; i < tries; i++) { const v = await check().catch(() => null); if (v) return v; await sleep(200); }
  assert.fail(what);
}
function python(args, env) {
  const p = spawn(PYTHON, args, { cwd: HUB, env: { ...process.env, ...env }, stdio: ['ignore', 'pipe', 'pipe'] });
  p.log = '';
  p.stdout.on('data', (d) => { p.log += d; });
  p.stderr.on('data', (d) => { p.log += d; });
  p.done = new Promise((r) => p.on('exit', r));
  running.push(p);
  return p;
}

before(async () => {
  home = await mkdtemp(path.join(tmpdir(), 'jarvis-web-test-'));
  const [hubPort, fakePort] = [await freePort(), await freePort()];
  fake = `http://127.0.0.1:${fakePort}`;
  base = `http://127.0.0.1:${hubPort}/`;
  const env = { JARVIS_HOME: home, JARVIS_OPENAI_BASE_URL: `${fake}/v1`, OPENAI_API_KEY: 'sk-test-0000000000000000' };
  python(['-m', 'tests.jarvis.fake_openai', '--port', String(fakePort)], {});
  const setup = python(['-m', 'tailcam.jarvis', 'setup', '--non-interactive'], env);
  assert.equal(await setup.done, 0, setup.log);
  const config = JSON.parse(await readFile(path.join(home, 'config.json')));
  await writeFile(path.join(home, 'config.json'), JSON.stringify({ ...config, port: hubPort, tailcam_url: TAILCAM }));
  token = JSON.parse(await readFile(path.join(home, 'secrets.json'))).token;
  const hub = python(['-m', 'tailcam.jarvis', 'run', '--no-tailscale'], env);
  await until(async () => (await fetch(`${base}api/health`)).ok, `the hub starts: ${hub.log}`);
  await until(async () => (await fetch(`${fake}/fake/sessions`)).ok, 'the stand-in starts');
  browser = await chromium.launch({ args: ['--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream', '--disable-features=WebRtcHideLocalIpsWithMdns', '--enable-unsafe-swiftshader', '--autoplay-policy=no-user-gesture-required'] });
});
after(async () => {
  await browser?.close();
  for (const p of running) p.kill('SIGTERM');
  await Promise.all(running.map((p) => p.done));
  await rm(home, { recursive: true, force: true });
});

test('pair, talk, use a tool, sleep, mute, end', async () => {
  const trouble = [];
  const page = await (await browser.newContext({ viewport: { width: 390, height: 844 }, permissions: ['microphone', 'camera'] })).newPage();
  page.on('pageerror', (e) => trouble.push(e.message));
  page.on('console', (m) => { if (m.type() === 'error') trouble.push(m.text()); });
  await page.addInitScript(() => {
    window.tracks = [];
    const md = navigator.mediaDevices, ask = md.getUserMedia.bind(md);
    md.getUserMedia = async (r) => { const s = await ask(r); window.tracks.push(...s.getTracks()); return s; };
  });
  const seen = new Set();
  await page.exposeFunction('state', (w) => seen.add(w));
  const saw = (w) => until(async () => seen.has(w), `the page says "${w}", so far: ${[...seen]}`, 200);
  const session = async () => (await (await fetch(`${fake}/fake/sessions`)).json()).at(-1);

  await page.goto(`${base}#token=${token}`);
  await page.evaluate(() => new MutationObserver(() => window.state(document.querySelector('#word').textContent)).observe(document.querySelector('#word'), { childList: true, characterData: true, subtree: true }));
  await page.waitForFunction(() => document.querySelector('#word').textContent === 'Ready');
  assert.match(page.url(), /\/$/);
  await page.click('#start');
  await saw('Connecting');
  await saw('Thinking');
  await saw('Speaking');
  await until(async () => /Your own camera has sent [1-9]/.test(await page.textContent('#talk')), 'both sides of the talk arrive');
  const talk = await page.evaluate(() => [...document.querySelectorAll('#talk li')].map((li) => `${li.className}: ${li.lastElementChild.textContent.trim()}`));
  console.log(talk.join('\n'));
  assert.ok(talk.includes('you: What is on my cameras right now?'));
  assert.ok(talk.some((l) => l.startsWith('did: ')), 'tool activity shows');
  await saw('Asleep');

  await page.click('#mute');
  await until(async () => (await session()).from_phone.some((e) => e.type === 'session.input_audio.mute'), 'OpenAI hears the mute');
  await saw('Muted');
  const mid = await session();
  assert.deepEqual(mid.violations, []);
  assert.ok(mid.video_frames > 20 && mid.loud_audio_frames > 0, JSON.stringify(mid));
  assert.match(await page.textContent('#cost'), /^\$0\.\d\d$/);

  await page.click('#end');
  await saw('Session ended');
  assert.ok(await page.evaluate(() => window.tracks.length === 2 && window.tracks.every((t) => t.readyState === 'ended')), 'microphone and camera are off');
  await until(async () => (await session()).closed_reason, 'the session is closed at OpenAI');
  await until(async () => /^\$0\.\d\d$/.test(await page.textContent('#end-cost')), 'the cost is shown');
  console.log('ended:', await page.textContent('#end-time'), await page.textContent('#end-cost'), 'video', mid.video_size, mid.video_frames);
  await page.click('#back');
  await page.waitForFunction(() => document.querySelector('#word').textContent === 'Ready');
  assert.deepEqual(trouble, []);
});

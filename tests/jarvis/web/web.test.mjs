// The web app in a real browser, with a real WebRTC call to a stand-in for OpenAI.
//   node --test tests/jarvis/web/web.test.mjs     (needs Playwright with Chromium)
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { after, before, beforeEach, afterEach, test } from 'node:test';
import { StubHub, TOKEN } from './stub.mjs';

const { chromium } = createRequire(import.meta.url)('playwright');
const hub = new StubHub();
let browser, ctx, page, trouble;

before(async () => {
  browser = await chromium.launch({
    args: ['--use-fake-device-for-media-stream=device-count=2', '--use-fake-ui-for-media-stream', '--disable-features=WebRtcHideLocalIpsWithMdns', '--enable-unsafe-swiftshader', '--autoplay-policy=no-user-gesture-required'],
  });
  await hub.listen();
  await hub.usePeer(await (await browser.newContext()).newPage());
});
after(async () => { await browser.close(); hub.server.close(); hub.server.closeAllConnections(); });
beforeEach(() => { hub.reset(); trouble = []; });
afterEach(async () => {
  assert.deepEqual(trouble, [], 'errors, blocked content or requests to other places');
  await ctx?.close();
});

/** A phone-sized page that remembers every microphone and camera track it was ever given. */
async function open({ hash = `#token=${TOKEN}`, setup, options = {} } = {}) {
  ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true, permissions: ['microphone', 'camera'], ...options });
  await ctx.addInitScript(() => {
    window.tracks = [];
    window.refused = [];
    const names = { 'Fake Audio Input 1': 'Speakerphone', 'Fake Audio Input 2': 'Ray-Ban Meta' };
    const label = Object.getOwnPropertyDescriptor(MediaStreamTrack.prototype, 'label').get;
    Object.defineProperty(MediaStreamTrack.prototype, 'label', { get() { const l = label.call(this); return names[l] ?? l; } });
    const md = navigator.mediaDevices, list = md.enumerateDevices.bind(md), ask = md.getUserMedia.bind(md);
    md.enumerateDevices = async () => (await list()).map(({ kind, deviceId, label: l }) => ({ kind, deviceId, label: names[l] ?? l }));
    md.getUserMedia = async (rules) => {
      const no = window.refused.find((kind) => rules[kind]);
      if (no) throw new DOMException('no', 'NotAllowedError');
      const s = await ask(rules);
      window.tracks.push(...s.getTracks());
      return s;
    };
  });
  if (setup) await ctx.addInitScript(setup);
  page = await ctx.newPage();
  page.on('pageerror', (e) => trouble.push(e.message));
  page.on('console', (m) => { if (/Content Security Policy|shader/i.test(m.text())) trouble.push(m.text()); });
  page.on('request', (r) => { if (!r.url().startsWith(hub.url)) trouble.push(r.url()); });
  await page.goto(hub.url + hash);
}
const word = (text, timeout = 15000) => page.waitForFunction((t) => document.querySelector('#word').textContent === t, text, { timeout })
  .catch(async () => assert.fail(`expected "${text}", still showing "${await page.textContent('#word')}"`));
const text = (id) => page.textContent(id);
const has = (id, what) => page.waitForFunction(([i, w]) => document.querySelector(i).textContent.includes(w), [id, what], { timeout: 10000 });
const letGo = () => page.evaluate(() => window.tracks.length > 0 && window.tracks.every((t) => t.readyState === 'ended'));
const begin = async () => { await word('Ready'); await page.click('#start'); await word('Listening'); };
const far = (fn, arg) => hub.peer.evaluate(fn, arg);
const until = async (check, what) => { for (let i = 0; i < 80; i++) { if (await check()) return; await new Promise((r) => setTimeout(r, 100)); } assert.fail(what); };

test('pairs from the link and hides the code', async () => {
  await open();
  await word('Ready');
  assert.equal(page.url(), hub.url);
  assert.equal(await page.evaluate(() => localStorage.getItem('jarvis.token')), TOKEN);
  await page.reload();
  await word('Ready');
});

test('explains a wrong link, a dead link, and takes a good one', async () => {
  await open({ hash: '' });
  await word('Pair this device');
  await page.click('#pair .go');
  await has('#link-error', 'Paste the link');
  await page.fill('#link', 'https://laptop.tail1.ts.net:8444/');
  await page.click('#pair .go');
  await has('#link-error', 'no pairing code');
  await page.fill('#link', `${hub.url}#token=old`);
  await page.click('#pair .go');
  await has('#link-error', 'no longer valid');
  await page.fill('#link', `jarvis://pair?hub=${encodeURIComponent(hub.url)}&token=${TOKEN}`);
  await page.click('#pair .go');
  await word('Ready');
});

test('knows which computer a link is for', async () => {
  globalThis.location = { host: 'laptop.tail1.ts.net:8444' };
  const { readLink } = await import('../../../src/tailcam/jarvis/web/api.js');
  assert.deepEqual(readLink(' https://laptop.tail1.ts.net:8444/#token=abc\n'), { token: 'abc' });
  assert.deepEqual(readLink('http://127.0.0.1:8765/#token=abc'), { token: 'abc' });
  assert.match(readLink('https://desktop.tail1.ts.net:8444/#token=abc').why, /desktop\.tail1\.ts\.net/);
  assert.ok(readLink('hello').why);
});

test('a whole conversation', async () => {
  await open();
  await begin();
  const { sdp, mode, client } = hub.posts[0];
  assert.equal(mode, 'listen');
  assert.deepEqual(client, { platform: 'web', version: '0.1.0', video: 'phone' });
  const video = sdp.split('m=').find((m) => m.startsWith('video'));
  const first = video.split(/\s/)[3];
  assert.match(video, new RegExp(`a=rtpmap:${first} H264/90000`));
  assert.match(video, /a=sendonly/);
  assert.match(sdp.split('m=').find((m) => m.startsWith('audio')), /a=sendrecv/);
  assert.match(sdp, /m=application/);
  assert.match(sdp, /a=candidate/);

  await until(async () => { const i = await far(() => window.inbound()); return i.frames > 5 && i.energy > 0; }, 'picture and sound reach the far end');
  assert.equal((await far(() => window.inbound())).codec, 'video/H264');
  assert.match(await text('#live-mic'), /Mic: Ray-Ban Meta/);

  await far(() => window.say('input', 'Is anyone at the front door?'));
  hub.did('tool', 'Looking at Front Door');
  hub.session.cost = 0.12;
  await word('Thinking');
  await has('#talk', 'Looking at Front Door');
  const answer = far(() => window.say('output', 'No one is there now.', 1500));
  await word('Speaking');
  await answer;
  await word('Listening');
  const said = await page.evaluate(() => [...document.querySelectorAll('#talk li')].map((li) => [li.className, li.lastElementChild.textContent.trim()]));
  assert.deepEqual(said, [['you', 'Is anyone at the front door?'], ['did', 'Looking at Front Door'], ['jarvis', 'No one is there now.']]);
  assert.equal(await text('#cost'), '$0.12');

  await page.click('#mute');
  await word('Muted');
  await page.click('#mute');
  await word('Listening');
  assert.deepEqual(await far(() => window.got.map((e) => e.type)), ['session.input_audio.mute', 'session.input_audio.unmute']);

  await far(() => window.send({ type: 'session.paused' }));
  await word('Asleep');
  await far(() => window.send({ type: 'session.resumed' }));
  await word('Listening');

  await page.click('#camera');
  await page.waitForSelector('#eye', { state: 'hidden' });
  assert.equal(await page.evaluate(() => window.tracks.filter((t) => t.kind === 'video' && t.readyState === 'live').length), 0);
  await page.click('#camera');
  await page.waitForSelector('#flip');
  await page.click('#flip');
  await page.waitForSelector('#eye.front');
  assert.equal(await page.evaluate(() => window.tracks.filter((t) => t.readyState === 'live').length), 2);

  await page.click('#end');
  await word('Session ended');
  assert.ok(await letGo(), 'microphone and camera are off');
  await until(() => hub.deletes.length === 1, 'the hub is told');
  assert.equal(await text('#end-cost'), '$0.12');
  assert.equal(await page.evaluate(() => document.querySelector('#voice').srcObject), null);
});

test('goes on without a camera, stops without a microphone', async () => {
  await open();
  await word('Ready');
  await page.evaluate(() => { window.refused = ['video']; });
  await page.click('#start');
  await word('Listening');
  await has('#notice-text', 'camera is blocked');
  assert.equal(hub.posts[0].client.video, 'none');
  assert.match(hub.posts[0].sdp, /m=video [1-9]/);
  await page.click('#end');
  await word('Session ended');
  await page.evaluate(() => { window.refused = ['video', 'audio']; });
  await page.click('#again');
  await word('Jarvis needs your help');
  await has('#hint', 'allow the microphone');
  assert.ok(await letGo());
  assert.equal(hub.posts.length, 1);
});

test('the microphone can be changed, and comes back when it is taken away', async () => {
  await open();
  await begin();
  await page.click('#live-mic button');
  await page.click('#mic-list label:has-text("Speakerphone")');
  await has('#live-mic', 'Speakerphone');
  assert.equal(await page.evaluate(() => window.tracks.filter((t) => t.kind === 'audio' && t.readyState === 'live').length), 1);
  await page.evaluate(() => { const t = window.tracks.findLast((x) => x.kind === 'audio'); t.stop(); t.dispatchEvent(new Event('ended')); });
  await has('#notice-text', 'The microphone changed to');
  const before = (await far(() => window.inbound())).energy;
  await until(async () => (await far(() => window.inbound())).energy > before + 0.0001, 'sound still arrives');
});

for (const [why, title] of [['time_limit', 'Time is up'], ['daily_limit', "That's today's budget"], ['content', 'OpenAI ended the session']]) {
  test(`the hub ends it: ${why}`, async () => {
    await open();
    await begin();
    hub.end(why);
    await word(title);
    assert.ok(await letGo());
  });
}

test('OpenAI ends it, and the hub says why', async () => {
  await open();
  await begin();
  hub.end('time_limit');
  await far(() => window.send({ type: 'session.closed', reason: 'close_requested' }));
  await word('Time is up');
  assert.ok(await letGo());
});

test('the line drops', async () => {
  await open();
  await begin();
  await far(() => window.pc.close());
  await word('The line dropped', 40000);
  assert.ok(await letGo());
  await until(() => hub.deletes.length === 1, 'the hub is told');
});

test('the hub goes away for a moment', async () => {
  await open();
  await begin();
  hub.down = true;
  await has('#notice-text', "Can't reach your hub");
  hub.down = false;
  await page.waitForSelector('#notice', { state: 'hidden' });
  assert.equal(await text('#word'), 'Listening');
});

test('says what is wrong with the hub, and recovers', async () => {
  await open();
  await word('Ready');
  hub.noHub = true;
  await page.reload();
  await word('The hub is not running');
  hub.down = true;
  await page.click('#again');
  await word("Can't reach your hub");
  hub.down = hub.noHub = false;
  hub.status.ready = false;
  hub.status.problems = ['No OpenAI key is saved yet.'];
  await word('Not ready yet');
  assert.match(await text('#problems'), /No OpenAI key/);
  hub.status.ready = true;
  hub.status.problems = [];
  await page.click('#start');
  await word('Ready');
  hub.refuse = [502, 'openai_rejected', 'OpenAI said: your account has no credit.'];
  await page.click('#start');
  await word("Jarvis couldn't start");
  await has('#hint', 'no credit');
  assert.ok(await letGo());
});

test('asks before taking over from another device', async () => {
  hub.session = { id: 'live_other', state: 'active', activity: [], born: Date.now(), ahead: 0, cost: 0 };
  await open();
  await word('Ready');
  await page.click('#start');
  await word('Already in use');
  assert.ok(await letGo());
  await page.click('#again');
  await word('Listening');
  assert.equal(hub.posts[1].replace, true);
});

test('cancelling while it connects leaves nothing running', async () => {
  await open();
  await word('Ready');
  const answer = hub.peer;
  hub.peer = { evaluate: async (...a) => { await new Promise((r) => setTimeout(r, 1500)); return answer.evaluate(...a); } };
  await page.click('#start');
  await until(() => hub.posts.length === 1, 'the call is on its way');
  await page.click('#end');
  await word('Session ended');
  assert.ok(await letGo());
  await until(() => hub.deletes.length === 1, 'the late session is closed');
  hub.peer = answer;
});

test('starting again right after a cancel does not meet its own cancelled call', async () => {
  await open();
  await word('Ready');
  const answer = hub.peer;
  hub.peer = { evaluate: async (...a) => { await new Promise((r) => setTimeout(r, 1500)); return answer.evaluate(...a); } };
  await page.click('#start');
  await until(() => hub.posts.length === 1, 'the call is on its way');
  await page.click('#end');
  await word('Session ended');
  await page.click('#again');
  await word('Listening');
  assert.deepEqual(hub.deletes, ['live_1']);
  assert.equal(hub.posts.length, 2);
  hub.peer = answer;
});

test('closing or reloading the page ends the session', async () => {
  await open();
  await begin();
  await page.reload();
  await word('Ready');
  await until(() => hub.deletes.length >= 1, 'the hub is told');
  assert.equal(hub.session.state, 'ended');
});

test('works without WebGL, and holds still when asked to', async () => {
  await open({
    options: { reducedMotion: 'reduce' },
    setup: () => { const get = HTMLCanvasElement.prototype.getContext; HTMLCanvasElement.prototype.getContext = function (kind, ...a) { return /webgl/.test(kind) ? null : get.call(this, kind, ...a); }; },
  });
  await begin();
  assert.ok(await page.isVisible('.ring i'));
  assert.equal(await page.evaluate(() => getComputedStyle(document.querySelector('.ring i')).animationName), 'none');
});

test('fits small screens and phones on their side', async () => {
  await open();
  await word('Ready');
  for (const [width, height] of [[320, 568], [390, 664], [844, 390], [1280, 800]]) {
    await page.setViewportSize({ width, height });
    await page.waitForTimeout(100);
    const fit = await page.evaluate(() => ({ wide: document.documentElement.scrollWidth, start: document.querySelector('#start').getBoundingClientRect().bottom }));
    assert.ok(fit.wide <= width, `no sideways scrolling at ${width}`);
    assert.ok(fit.start <= height, `Start is in sight at ${width}x${height}`);
  }
});

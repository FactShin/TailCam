// The screens. Everything on the page is shown or hidden from here; session.js does the talking.

import { call, token, readLink } from './api.js';
import { Light } from './light.js';
import { Session, Sound, sweep } from './session.js';
import { PHONE, listMics, cameraCount, micName, bestMic } from './media.js';

const $ = (id) => document.getElementById(id);
const sound = new Sound();
const light = new Light($('stage'), $('light'));
light.levels = () => session?.levels() ?? { mic: 0, voice: 0 };

let session = null; // the conversation going on now
let latest = null;  // the newest one, kept until its final numbers are in or its end is dismissed
let status = null;  // the hub's last word on itself
let screen = 'loading';
let stuck = false;  // showing a problem that may clear by itself
let retry = 0;

const store = {
  get(key) { try { return localStorage.getItem(`jarvis.${key}`); } catch { return null; } },
  set(key, value) { try { localStorage.setItem(`jarvis.${key}`, value); } catch { /* asked again next time */ } },
};
const money = (n) => `$${(n ?? 0).toFixed(2)}`;
const clock = (s) => `${Math.floor(s / 60)}:${String(Math.floor(s % 60)).padStart(2, '0')}`;
const setText = (el, text) => { if (el.textContent !== text) el.textContent = text; };

// ---- shared pieces ----

function show(name, { word, hint, look }) {
  const moved = name !== screen;
  screen = name;
  stuck = false;
  document.body.dataset.screen = name;
  for (const id of ['pair', 'ready', 'live', 'ended']) $(id).hidden = id !== name;
  $('meter').hidden = name !== 'live';
  $('today').hidden = name !== 'ready' || !status?.spend;
  headline(word, hint, true);
  light.set(look);
  if (name !== 'live') { $('eye').hidden = true; light.aside(0); }
  // Keyboard and screen reader users start at the new screen's heading, not at a button that left.
  if (moved && !document.activeElement?.matches('input')) $('word').focus({ preventScroll: true });
  if (moved) window.scrollTo(0, 0);
}

function headline(word, hint, tell = false) {
  setText($('word'), word);
  setText($('hint'), hint);
  if (tell) setText($('say'), `${word}. ${hint}`);
}

function notice(text, action, run) {
  $('notice').hidden = !text;
  setText($('notice-text'), text);
  $('notice-do').hidden = !action;
  $('notice-do').textContent = action ?? '';
  $('notice-do').onclick = run ?? null;
}

// ---- pairing ----

function askToPair(why = '') {
  show('pair', {
    word: 'Pair this device',
    hint: PHONE ? "Start the Jarvis hub on your computer. It shows a QR code and a link. Point this phone's camera at the code, or copy the link here."
      : 'Start the Jarvis hub on your computer. It shows a link. Copy the link here.',
    look: 'off',
  });
  setText($('link-error'), why);
}

/** Tries a pairing code and keeps it only if the hub takes it. */
async function pair(code) {
  const before = token.get();
  token.set(code);
  try {
    status = await call('api/status');
    $('link').value = '';
    return ready();
  } catch (e) {
    if (e.code !== 'unauthorized') return trouble(e); // the code may be fine: keep it and try again
    if (before && before !== code) token.set(before); else token.clear();
    askToPair('That link is no longer valid. Show a new one on your computer, then try again.');
  }
}

function takeFromAddress() {
  const code = new URLSearchParams(location.hash.slice(1)).get('token');
  // Out of the address bar before anything else, so it isn't shared or bookmarked by accident.
  if (location.hash) history.replaceState(null, '', location.pathname + location.search);
  return code;
}

$('pair-form').addEventListener('submit', (e) => {
  e.preventDefault();
  const { token: code, why } = readLink($('link').value);
  if (why) { setText($('link-error'), why); $('link').focus(); return; }
  setText($('link-error'), '');
  pair(code);
});
$('link').addEventListener('input', () => setText($('link-error'), ''));
if (navigator.clipboard?.readText) {
  $('paste').hidden = false;
  $('paste').addEventListener('click', async () => {
    try { $('link').value = await navigator.clipboard.readText(); } catch { /* refused: the field is still there to use */ }
    $('link').value.trim() ? $('pair-form').requestSubmit() : $('link').focus();
  });
}

// ---- ready ----

async function refresh() {
  clearTimeout(retry);
  if (!token.get()) return askToPair();
  try {
    status = await call('api/status');
    if (session) return;
    ready();
  } catch (e) {
    if (session) return;
    if (e.code === 'unauthorized') { token.clear(); return askToPair('This device is no longer paired. Show a new link on your computer.'); }
    trouble(e);
  }
}

function trouble(e) {
  const away = e.code === 'unreachable';
  show('ended', {
    word: away ? "Can't reach your hub" : e.code === 'hub_stopped' ? 'The hub is not running' : 'Something needs fixing',
    hint: away ? 'Is your computer awake and on Tailscale? Is Tailscale on here too?' : e.message,
    look: 'error',
  });
  $('sums').hidden = true;
  setText($('end-note'), 'Trying again every few seconds.');
  offer('Try again', () => { headline('One moment', 'Looking for your hub'); refresh(); });
  $('back').hidden = true;
  stuck = true;
  clearTimeout(retry);
  retry = setTimeout(() => { if (!document.hidden) refresh(); }, 5000);
}

function ready() {
  clearTimeout(retry);
  const { ready: can, problems = [], tailcam, spend, limits, phone_app: app } = status;
  show('ready', {
    word: can ? 'Ready' : 'Not ready yet',
    hint: can ? (tailcam?.connected ? `Your computer is connected, with ${tailcam.message}.` : 'Your computer is connected.')
      : 'Fix this on your computer, then check again.',
    look: can ? 'off' : 'error',
  });
  if (spend) $('today').textContent = `${money(spend.today_usd)} of ${money(limits?.daily_usd)} today`;
  $('problems').replaceChildren(...problems.map((text) => Object.assign(document.createElement('li'), { textContent: text })));
  $('problems').hidden = !problems.length;
  document.body.classList.toggle('blocked', !can);
  $('start').textContent = can ? 'Start' : 'Check again';
  $('start').onclick = can ? () => begin() : () => { headline('One moment', 'Checking your computer'); refresh(); };
  if (PHONE && app) {
    $('app-link').hidden = false;
    $('open-app').href = `jarvis://pair?hub=${encodeURIComponent(location.origin)}&token=${encodeURIComponent(token.get())}`;
  }
  drawReadyMic();
}

async function drawReadyMic() {
  const mics = await listMics();
  const pick = mics.find((m) => m.label === store.get('mic')) ?? bestMic(mics) ?? mics[0];
  drawMic($('ready-mic'), pick?.label, mics.length > 1);
  if (!pick) $('ready-mic').textContent = "Talk through your glasses: connect them in Bluetooth settings first.";
}

function drawMic(el, label, several) {
  const text = `Mic: ${micName(label)}`;
  if (el.dataset.text === text + several) return;
  el.dataset.text = text + several;
  const part = (className, textContent) => Object.assign(document.createElement('span'), { className, textContent });
  const line = document.createElement(several ? 'button' : 'span');
  line.append(part('which', text));
  if (several) { line.type = 'button'; line.onclick = pickMic; line.append(' ', part('change', 'Change')); }
  el.replaceChildren(line);
}

async function pickMic() {
  const mics = await listMics();
  const now = session ? session.mic?.label : (mics.find((m) => m.label === store.get('mic')) ?? bestMic(mics) ?? mics[0])?.label;
  $('mic-list').replaceChildren(...mics.map((m) => {
    const label = document.createElement('label');
    const input = Object.assign(document.createElement('input'), { type: 'radio', name: 'mic', value: m.deviceId, checked: m.label === now });
    input.addEventListener('change', () => {
      store.set('mic', m.label);
      if (session) { session.wanted = m.label; session.useMic(m.deviceId); } else drawReadyMic();
      $('mics').close();
    });
    label.append(input, micName(m.label));
    return label;
  }));
  $('mics').showModal();
}

$('open-app').addEventListener('click', () => {
  // A phone says nothing when no app answers the link, so say it here.
  setTimeout(() => { if (!document.hidden) setText($('app-missing'), "If nothing opened, the Jarvis app isn't on this phone. This page works without it."); }, 1500);
});

// ---- live ----

const WORDS = {
  connecting: ['Connecting', 'Say yes if your phone asks for the microphone and camera.', 'connecting'],
  weak: ['Weak signal', 'Holding on while the connection comes back.', 'connecting'],
  listening: ['Listening', '', 'listening'],
  speaking: ['Speaking', '', 'speaking'],
  thinking: ['Thinking', '', 'thinking'],
  muted: ['Muted', "Jarvis can't hear you.", 'standby'],
  standby: ['Asleep', 'Say anything to wake Jarvis.', 'standby'],
};
let told = '';

function begin({ replace = false } = {}) {
  if (session) return;
  clearTimeout(retry);
  sound.resume(); // must happen inside the tap
  const mode = document.querySelector('[name=mode]:checked').value;
  store.set('mode', mode);
  talk.reset();
  notice('');
  told = '';
  const mine = session = latest = new Session({
    mode, wanted: store.get('mic'), voice: $('voice'), view: $('view'), sound,
    onState: (s) => { if (session === mine) drawLive(s); },
    onTalk: (who, e) => { if (session === mine) talk.add(who, e); },
    onNotice: (...n) => { if (session === mine) notice(...n); },
    onEnd: (end) => { if (latest === mine) { session = null; drawEnd(end); } },
  });
  drawLive({ state: 'connecting', elapsed: 0, cost: 0 });
  mine.start(replace).catch((error) => mine.finish('failed', { error }));
}

function drawLive(s) {
  let [word, hint, look] = WORDS[s.state];
  if (s.state === 'connecting' && s.mic) hint = 'Calling Jarvis.'; // both questions have been answered
  if (screen !== 'live') show('live', { word, hint, look });
  headline(word, hint);
  light.set(look);
  // Told aloud only when it matters: reading out every turn would talk over Jarvis.
  const news = s.state === 'speaking' ? told : s.state;
  if (news !== told) { told = news; setText($('say'), `${word}. ${hint}`); }

  setText($('clock'), clock(s.elapsed));
  setText($('limit'), s.limit ? ` / ${clock(s.limit)}` : '');
  setText($('cost'), money(s.cost));
  if (s.mic !== undefined) drawMic($('live-mic'), s.mic, micCount > 1);
  $('eye').hidden = !s.camera;
  $('eye').classList.toggle('front', !!s.front);
  light.aside(s.camera ? 1 : 0);
  // Until the call is up there is nothing to mute or point, only something to call off.
  const calling = s.state === 'connecting';
  $('mute').hidden = $('camera').hidden = calling;
  setText($('end').lastElementChild, calling ? 'Cancel' : 'End');
  toggle($('mute'), s.muted, 'Mute', 'Unmute');
  toggle($('camera'), !s.camera, 'Camera off', 'Camera on');
}

function toggle(button, off, name, nameWhenOff) {
  button.classList.toggle('off', !!off);
  setText(button.lastElementChild, off ? nameWhenOff : name);
}

let micCount = 0;
async function countDevices() {
  micCount = (await listMics()).length;
  $('flip').hidden = (await cameraCount()) < 2;
}
navigator.mediaDevices?.addEventListener?.('devicechange', () => { countDevices(); if (screen === 'ready') drawReadyMic(); });
$('view').addEventListener('loadedmetadata', countDevices);
const shapeEye = () => {
  const { videoWidth: w, videoHeight: h } = $('view');
  $('eye').style.setProperty('--shape', `${w || 9} / ${h || 16}`);
  $('eye').classList.toggle('wide', w > h);
};
$('view').addEventListener('loadedmetadata', shapeEye);
$('view').addEventListener('resize', shapeEye); // the phone was turned

$('mute').addEventListener('click', () => session?.toggleMute());
$('camera').addEventListener('click', () => session?.toggleCamera());
$('flip').addEventListener('click', () => session?.flip());
$('end').addEventListener('click', () => session?.finish('closed'));

/** The conversation as it happens. OpenAI sends fragments with no marks for whose turn it is. */
const talk = {
  open: {},
  reset() {
    this.open = {};
    this.pinned = true;
    this.empty = true;
    $('talk').replaceChildren(this.line('first', status?.tailcam?.connected
      ? 'Ask what you are looking at, or who is at the door.' : 'Ask what you are looking at.'));
  },
  line(who, text) {
    const li = document.createElement('li');
    li.className = who;
    if (who === 'you' || who === 'jarvis') li.append(Object.assign(document.createElement('b'), { textContent: who === 'you' ? 'You' : 'Jarvis' }));
    li.append(Object.assign(document.createElement('span'), { textContent: text }));
    return li;
  },
  /** Follows the newest words unless the reader has scrolled up. */
  follow() { if (this.pinned) $('talk').scrollTop = $('talk').scrollHeight; },
  add(who, e) {
    const box = $('talk');
    if (this.empty) { box.replaceChildren(); this.empty = false; }
    if (who === 'did' || who === 'error') {
      // News from the hub runs a second or so behind: if Jarvis is already answering, it goes above.
      const now = this.open.jarvis;
      const late = now && now.li === box.lastElementChild && performance.now() - now.seen < 1200;
      box.insertBefore(this.line(who, e.text), late ? now.li : null);
    } else {
      // Both sides can talk at once, so a fragment joins its own side's line unless there was a pause.
      const was = this.open[who];
      if (was && (box.lastElementChild === was.li || e.start_ms - was.end < 1200) && e.start_ms - was.end < 4000) {
        was.li.lastElementChild.textContent += e.delta;
        was.end = e.end_ms;
        was.seen = performance.now();
      } else {
        const li = this.line(who, e.delta.trimStart());
        box.append(li);
        this.open[who] = { li, end: e.end_ms, seen: performance.now() };
      }
    }
    while (box.childElementCount > 200) box.firstElementChild.remove();
    this.follow();
  },
};
$('talk').addEventListener('scroll', (e) => { talk.pinned = e.target.scrollHeight - e.target.scrollTop - e.target.clientHeight < 60; }, { passive: true });
new ResizeObserver(() => talk.follow()).observe($('talk'));

// ---- ended ----

const ENDS = {
  closed: ['Session ended', 'The microphone and camera are off.'],
  time_limit: ['Time is up', 'This session reached the limit set on your computer.'],
  daily_limit: ["That's today's budget", 'Jarvis stopped at the daily spending limit set on your computer.'],
  client_gone: ['Session ended', 'Your hub lost touch with this page, so it ended the session to save money. Keep the page open while you talk.'],
  connection_lost: ['The line dropped', 'The connection to OpenAI was lost.'],
  content: ['OpenAI ended the session', 'Its content rules were triggered.'],
  expired: ['Time is up', "This session reached OpenAI's own time limit."],
  error: ['Jarvis stopped', 'Something went wrong on the way to OpenAI.'],
  network: ['The line dropped', 'This happens when the phone changes network. Start again when you have signal.'],
  no_start: ['No answer from OpenAI', 'The call went through but Jarvis never came on. Try again.'],
  hub_lost: ['Lost touch with your hub', 'Is your computer awake and on Tailscale?'],
  gone: ['The hub restarted', 'It no longer knows about this session.'],
  unpaired: ['No longer paired', 'The pairing was replaced on your computer.'],
  closed_elsewhere: ['Session ended', 'The microphone and camera are off.'],
};
const FINE = new Set(['closed', 'closed_elsewhere', 'time_limit', 'daily_limit', 'expired', 'client_gone']);

function drawEnd({ reason, error, elapsed, cost, had, settled, untold }) {
  let [word, hint] = ENDS[reason] ?? ENDS.error;
  let again = ['Start again', () => begin()];
  if (error) {
    [word, hint] = [error.code ? "Jarvis couldn't start" : 'Jarvis needs your help', error.message];
    if (!error.code && error.name !== 'Error') {
      console.error(error);
      hint = `Your browser stopped the call. (${error.message})`;
    }
    if (error.code === 'session_active') {
      [word, hint] = ['Already in use', 'Jarvis is running somewhere else. Start here and that session ends.'];
      again = ['Start here instead', () => begin({ replace: true })];
    }
    if (error.code === 'unauthorized') { latest = null; return refresh(); }
    if (error.code === 'daily_limit_reached') [word, hint] = [ENDS.daily_limit[0], error.message];
  }
  if (reason === 'unpaired') { token.clear(); return askToPair('The pairing was replaced on your computer. Show a new link there.'); }
  show('ended', { word, hint, look: FINE.has(reason) || error?.code === 'session_active' ? 'off' : 'error' });
  $('sums').hidden = !had;
  setText($('end-time'), clock(elapsed));
  setText($('end-cost'), money(cost));
  setText($('end-note'), untold ? "This page has hung up but couldn't tell your hub. The hub closes the session by itself within a minute." : '');
  $('sums').classList.toggle('counting', had && !settled);
  $('back').hidden = false;
  offer(...again);
}

function offer(label, run) {
  $('again').textContent = label;
  $('again').onclick = run;
}
$('back').addEventListener('click', () => { latest = null; headline('One moment', 'Checking your computer'); refresh(); });

// ---- first light ----

if (store.get('mode') === 'watch') document.querySelector('[value=watch]').checked = true;
document.addEventListener('visibilitychange', () => { if (!document.hidden && !session && (screen === 'ready' || stuck)) refresh(); });
window.addEventListener('hashchange', () => { const code = takeFromAddress(); if (code && !session) pair(code); });
sweep();
const code = takeFromAddress();
if (code) pair(code); else refresh();

// One conversation: the media, the connection to OpenAI, and the hub's view of it.
// It reports through three callbacks: onState (words and numbers), onTalk (what was said or done),
// onEnd (once, after every microphone and camera has been let go).

import { call } from './api.js';
import { openBoth, openMic, openCamera, listMics, bestMic, worn, micName, MediaError } from './media.js';

const POLL_MS = 3000;
const POLL_BUSY_MS = 1000;  // while Jarvis works, so "Looking at Front Door" shows before the answer does
const LOST_HUB_MS = 60000;  // the hub gives up on us after the same time
const WEAK_MS = 15000;      // how long a dropped connection may take to heal
const START_MS = 20000;
const LEFTOVER = 'jarvis.session';

const remember = (id) => { try { id ? sessionStorage.setItem(LEFTOVER, id) : sessionStorage.removeItem(LEFTOVER); } catch { /* only a tidy-up aid */ } };
// Resolves when the hub has let go of this page's last call. A new one asked for sooner would find
// the line taken, by the owner's own cancelled call.
let letGo = Promise.resolve();
const path = (id) => `api/sessions/${encodeURIComponent(id)}`;

/** Ends a session this page lost by being reloaded, so it doesn't run on unheard. */
export function sweep() {
  let id = null;
  try { id = sessionStorage.getItem(LEFTOVER); } catch { /* no storage, nothing left over */ }
  if (id) letGo = call(path(id), { method: 'DELETE' }).then(() => remember(null)).catch(() => {});
}

export class Session {
  constructor({ mode, wanted, voice, view, sound, onState, onTalk, onEnd, onNotice }) {
    Object.assign(this, { mode, wanted, voice, view, sound, onState, onTalk, onEnd, onNotice });
    this.facing = 'environment';
    this.over = false;
    this.started = false;  // OpenAI said session.started: commands may be sent
    this.asleep = false;
    this.muted = false;
    this.weakSince = 0;
    this.workAt = 0;       // last sign of Jarvis working something out, 0 when done
    this.talkFrom = 0;     // when the current stretch of speech began
    this.heardAt = 0;      // when Jarvis was last audible
    this.lastActivity = 0;
    this.info = { elapsed: 0, cost: 0, limit: 0, remaining: Infinity };
    this.timers = new Set();
    this.unhook = [];
  }

  // ---- starting ----

  async start(replace = false) {
    this.hook(document, 'visibilitychange', () => this.seen());
    this.hook(window, 'pagehide', () => this.finish('closed', { keepalive: true }));
    this.hook(navigator.mediaDevices, 'devicechange', () => this.devices());
    this.lock();
    const { mic, camera, noCamera } = await openBoth(this.choose(await listMics())?.deviceId, this.facing);
    if (this.over) return this.drop(mic, camera);
    this.setMic(mic);
    this.setCamera(camera);
    if (noCamera) this.onNotice(noCamera);
    await this.settleMic(); // names, and so headsets, may only be known after the first yes
    if (this.over) return;
    if (!this.mic) throw new MediaError('The microphone stopped. Check your glasses are connected, then try again.');
    this.report();

    const pc = this.pc = new RTCPeerConnection();
    pc.addEventListener('connectionstatechange', () => this.connection());
    pc.addEventListener('iceconnectionstatechange', () => this.connection());
    pc.addEventListener('track', (e) => this.hear(e));
    this.micSender = pc.addTransceiver(this.mic, { direction: 'sendrecv', streams: [new MediaStream([this.mic])] }).sender;
    // The video line is always offered, even with no camera yet: it can't be added later.
    const eyes = pc.addTransceiver(this.camera ?? 'video', { direction: 'sendonly' });
    this.eyeSender = eyes.sender;
    preferH264(eyes);
    this.events = pc.createDataChannel('oai-events');
    this.events.addEventListener('message', (e) => this.event(e.data));

    await pc.setLocalDescription(await pc.createOffer());
    await gathered(pc);
    await letGo;
    if (this.over) return;

    // A cancel while this is in flight can't stop the hub from opening the session, so the answer
    // is always waited for and the session closed if nobody wants it any more.
    letGo = new Promise((done) => { this.gone = done; });
    const made = await call('api/sessions', {
      method: 'POST',
      timeout: 45000,
      body: {
        sdp: pc.localDescription.sdp, mode: this.mode, replace,
        client: { platform: 'web', version: '0.1.0', video: this.camera ? 'phone' : 'none' },
      },
    }).catch((e) => { this.gone(); throw e; });
    this.id = made.session_id;
    remember(this.id);
    if (this.over) return this.close();
    this.info.limit = made.max_seconds;
    this.born = performance.now();
    this.poll();
    this.every(100, () => this.report());
    await pc.setRemoteDescription({ type: 'answer', sdp: made.sdp });
    this.tune();
    this.after(START_MS, () => { if (!this.started) this.finish('no_start'); });
  }

  /** Keeps the picture small: the model samples it, and the glasses share the phone's battery. */
  async tune() {
    try {
      const p = this.eyeSender.getParameters();
      if (!p.encodings?.length) return;
      Object.assign(p.encodings[0], { maxBitrate: 700000, maxFramerate: 15 });
      await this.eyeSender.setParameters(p);
    } catch (e) {
      console.warn('Video limits were not accepted:', e.message);
    }
  }

  hear(e) {
    if (e.track.kind !== 'audio') return;
    this.receiver = e.receiver;
    const stream = e.streams[0] ?? new MediaStream([e.track]);
    this.voice.srcObject = stream;
    this.voiceMeter = this.sound.meter(stream);
    this.unblock();
  }

  /** Browsers may hold sound back until a tap. */
  unblock() {
    this.voice.play().then(() => { if (this.blocked) { this.blocked = false; this.onNotice(''); } }).catch(() => {
      if (this.over) return;
      this.blocked = true;
      this.onNotice('Your browser is holding back the sound.', 'Turn sound on', () => { this.sound.resume(); this.unblock(); });
    });
  }

  // ---- what OpenAI says ----

  event(text) {
    let e;
    try { e = JSON.parse(text); } catch { return; }
    if (this.over) return;
    switch (e.type) {
      case 'session.started':
        this.started = true;
        if (this.muted) this.tellMute();
        break;
      case 'session.paused': this.toldSleep = this.asleep = true; this.workAt = 0; break;
      case 'session.resumed': this.toldSleep = true; this.asleep = false; break;
      case 'session.input_transcript.delta': this.asleep = false; this.onTalk('you', e); break;
      case 'session.output_transcript.delta': this.asleep = false; this.onTalk('jarvis', e); break;
      case 'session.delegation.created': this.work(false); break;
      case 'session.closed': return void this.finish(CLOSED[e.reason] ?? 'closed_elsewhere');
      case 'error': this.onTalk('error', { text: `OpenAI reported a problem: ${e.error?.message ?? 'no details given'}` }); break;
      default: return;
    }
    this.report();
  }

  // ---- what the hub says ----

  async poll() {
    if (this.over || this.polling || !this.id) return;
    this.polling = true;
    clearTimeout(this.pollTimer);
    try {
      const s = await call(path(this.id), { timeout: 8000 });
      if (this.over) return;
      if (this.lostHub) this.onNotice('');
      this.lostHub = 0;
      this.apply(s);
    } catch (e) {
      if (this.over) return;
      if (e.status === 404 || e.status === 401) return void this.finish(e.status === 401 ? 'unpaired' : 'gone');
      const now = performance.now();
      this.lostHub ||= now;
      if (now - this.lostHub > LOST_HUB_MS) return void this.finish('hub_lost');
      // With no network at all the big word already says so.
      if (now - this.lostHub > POLL_MS && !this.weakSince && navigator.onLine) this.onNotice("Can't reach your hub. Jarvis can still talk, but not look at your home cameras. The session ends in a minute if the hub doesn't come back.");
    } finally {
      this.polling = false;
      if (!this.over) this.pollTimer = setTimeout(() => this.poll(), this.workAt ? POLL_BUSY_MS : POLL_MS);
    }
  }

  apply(s) {
    this.info = { elapsed: s.elapsed_seconds, cost: s.cost_usd, remaining: s.remaining_seconds, limit: this.info.limit };
    this.born = performance.now() - s.elapsed_seconds * 1000;
    for (const a of s.activity ?? []) {
      if (a.id <= this.lastActivity) continue;
      this.lastActivity = a.id;
      // This news is up to three seconds old: if Jarvis has spoken since, the work is done.
      if (a.kind !== 'error' && !this.talkFrom && this.heardAt < (this.polledAt ?? 0)) this.work(a.kind === 'tool');
      if (a.kind !== 'thinking') this.onTalk(a.kind === 'error' ? 'error' : 'did', a); // the big word already says Thinking
    }
    if (s.state === 'ended') return void this.finish(s.ended_reason ?? 'error', { result: s });
    if (!this.toldSleep) this.asleep = s.state === 'standby'; // OpenAI's own word is fresher
    this.polledAt = performance.now();
    if (s.remaining_seconds <= 60 && !this.warned) {
      this.warned = true;
      this.onNotice('Less than a minute left in this session.');
    }
    this.report();
  }

  // ---- the connection ----

  connection() {
    if (this.over) return;
    const { connectionState: a, iceConnectionState: b } = this.pc;
    if (a === 'failed' || b === 'failed' || a === 'closed') return void this.finish('network');
    const weak = a === 'disconnected' || b === 'disconnected';
    if (weak && !this.weakSince) {
      this.weakSince = performance.now();
      if (this.lostHub) this.onNotice('');
      this.after(WEAK_MS, () => { if (this.weakSince && performance.now() - this.weakSince >= WEAK_MS - 50) this.finish('network'); });
    } else if (!weak) this.weakSince = 0;
    this.connected ||= a === 'connected';
    this.report();
  }

  seen() {
    if (document.hidden || this.over) return;
    this.lock();
    this.sound.resume();
    if (this.voice.srcObject) this.unblock();
    this.poll(); // the page may have slept past the end of the session
  }

  async lock() {
    if (this.wake && !this.wake.released) return;
    try {
      const wake = await navigator.wakeLock?.request('screen');
      if (this.over) wake?.release();
      else this.wake = wake;
    } catch { /* low battery mode may say no; the session still works while the screen is on */ }
  }

  // ---- microphone and camera ----

  setMic(track) {
    this.mic = track;
    track.enabled = !this.muted;
    this.micMeter?.stop();
    this.micMeter = this.sound.meter(new MediaStream([track]));
    // Folding the glasses or a phone call can take the microphone away mid-sentence.
    track.addEventListener('ended', () => { if (!this.over && this.mic === track) this.useMic(null, true); });
  }

  async useMic(id, lost = false) {
    if (this.over) return;
    const old = this.mic;
    this.mic = null; // the old track's end is on purpose from here
    old?.stop();     // first, because a phone has only one Bluetooth microphone line to give
    try {
      const track = await openMic(id);
      if (this.over) return this.drop(track);
      this.setMic(track);
      await this.micSender?.replaceTrack(track);
      if (lost) this.onNotice(`The microphone changed to ${micName(track.label)}.`);
    } catch (e) {
      if (this.over) return;
      this.onNotice(e.message, 'Try the microphone again', () => { this.onNotice(''); this.useMic(id); });
    }
    this.report();
  }

  /** The microphone the owner picked, if it is here; otherwise one that sounds like a headset. */
  choose(mics) { return mics.find((m) => m.label === this.wanted) ?? bestMic(mics); }

  /** Moves to that microphone if another is in use. Says whether it moved. */
  async settleMic() {
    const want = this.choose(await listMics());
    if (!want || this.over || !this.mic || want.label === this.mic.label) return false;
    if (want.label !== this.wanted && worn(this.mic.label) >= worn(want.label)) return false;
    await this.useMic(want.deviceId);
    return true;
  }

  async devices() {
    if (this.over || !this.mic || this.switching) return;
    this.switching = true;
    try {
      if (await this.settleMic()) this.onNotice(`The microphone changed to ${micName(this.mic?.label)}.`);
    } finally { this.switching = false; }
    this.report();
  }

  setCamera(track) {
    this.camera = track;
    this.view.srcObject = track ? new MediaStream([track]) : null;
    if (track) {
      this.view.play().catch(() => {});
      track.addEventListener('ended', () => {
        if (this.over || this.camera !== track) return;
        this.onNotice('The camera stopped. Jarvis can still hear you.');
        this.swapCamera(null);
      });
    }
  }

  async swapCamera(track) {
    if (this.over) return this.drop(track);
    this.setCamera(track);
    await this.eyeSender?.replaceTrack(track);
    this.report();
  }

  /** Turns the camera on or off. Off lets go of it, so the phone's own camera light goes out too. */
  async toggleCamera() {
    if (this.busy) return;
    this.busy = true;
    try {
      const old = this.camera;
      if (old) { this.camera = null; old.stop(); await this.swapCamera(null); }
      else await this.swapCamera(await openCamera(this.facing));
      this.onNotice('');
    } catch (e) { if (!this.over) this.onNotice(e.message); }
    finally { this.busy = false; this.report(); }
  }

  async flip() {
    if (this.busy || !this.camera) return;
    this.busy = true;
    const old = this.camera;
    this.camera = null;
    old.stop(); // phones open one camera at a time
    this.facing = this.facing === 'environment' ? 'user' : 'environment';
    try { await this.swapCamera(await openCamera(this.facing)); }
    catch (e) { if (!this.over) { await this.swapCamera(null); this.onNotice(e.message); } }
    finally { this.busy = false; this.report(); }
  }

  toggleMute() {
    this.muted = !this.muted;
    if (this.mic) this.mic.enabled = !this.muted;
    this.tellMute();
    this.report();
  }

  tellMute() {
    if (this.started && this.events?.readyState === 'open') {
      this.events.send(JSON.stringify({ type: this.muted ? 'session.input_audio.mute' : 'session.input_audio.unmute' }));
    }
  }

  // ---- state ----

  levels() {
    const mic = this.muted ? 0 : this.micMeter?.read() ?? 0;
    // Some phones feed silence to the meter for a remote voice; the receiver knows better.
    const heard = this.receiver?.getSynchronizationSources?.()[0]?.audioLevel ?? 0;
    return { mic, voice: Math.max(this.voiceMeter?.read() ?? 0, loudness(heard)) };
  }

  /** Jarvis is working something out, by itself or with a tool. */
  work(usedTool) {
    this.workAt = performance.now();
    this.usedTool = usedTool;
    clearTimeout(this.pollTimer);
    if (!this.polling && !this.over) this.pollTimer = setTimeout(() => this.poll(), POLL_BUSY_MS);
  }

  report() {
    if (this.over) return;
    const now = performance.now();
    if (this.levels().voice > 0.12) {
      this.talkFrom ||= now;
      this.heardAt = now;
    } else if (this.talkFrom && now - this.heardAt > 600) {
      // Nothing says when the work is done, so go by the speech: a few words straight after being
      // asked are only "let me look"; words after a tool, late words or many words are the answer.
      const answer = this.usedTool || this.heardAt - this.talkFrom > 3000 || this.talkFrom - this.workAt > 2500;
      if (this.workAt < this.talkFrom && answer) this.workAt = 0;
      this.talkFrom = 0;
    }
    if (this.workAt && now - this.workAt > 30000) this.workAt = 0;
    const live = this.started || this.connected;
    const state = this.weakSince ? 'weak'
      : !live ? 'connecting'
      : this.talkFrom ? 'speaking'
      : this.workAt ? 'thinking'
      : this.muted ? 'muted'
      : this.asleep ? 'standby' : 'listening';
    this.onState({
      state, muted: this.muted, camera: !!this.camera, front: this.facing === 'user',
      mic: this.mic?.label ?? '', micId: this.mic?.getSettings().deviceId,
      elapsed: this.born ? (now - this.born) / 1000 : 0,
      limit: this.info.limit, cost: this.info.cost,
    });
  }

  // ---- ending ----

  /** Ends the session. Safe to call twice; the first reason wins. */
  finish(reason, { keepalive = false, result = null, error = null } = {}) {
    if (this.over) return;
    this.over = true;
    const elapsed = this.born ? (performance.now() - this.born) / 1000 : 0;
    clearTimeout(this.pollTimer);
    this.timers.forEach((stop) => stop());
    this.unhook.forEach((stop) => stop());
    this.drop(this.mic, this.camera);
    this.mic = this.camera = null;
    this.micMeter?.stop();
    this.voiceMeter?.stop();
    this.view.srcObject = this.voice.srcObject = null;
    this.pc?.close();
    this.wake?.release().catch(() => {});
    const sums = { elapsed, cost: this.info.cost, limit: this.info.limit, had: !!this.id };
    this.onEnd({ reason, error, ...sums, settled: !this.id || !!result });
    if (!this.id) return;
    if (result) { this.gone(); return remember(null); }
    this.close(keepalive).then((s) => this.onEnd({
      reason: reason === 'closed_elsewhere' ? s.ended_reason ?? 'closed' : reason, error,
      elapsed: s.elapsed_seconds, cost: s.cost_usd, limit: this.info.limit, had: true, settled: true,
    })).catch((e) => this.onEnd({ reason, error, ...sums, settled: e.status === 404, untold: e.status !== 404 }));
  }

  async close(keepalive = false) {
    for (let tries = 0; ; tries++) {
      try {
        const s = await call(path(this.id), { method: 'DELETE', keepalive });
        remember(null);
        this.gone();
        return s;
      } catch (e) {
        this.gone(); // gone already, or out of reach: nothing to wait for either way
        if (keepalive || tries >= 3 || e.status) throw e;
        await new Promise((r) => setTimeout(r, 2000));
      }
    }
  }

  drop(...tracks) { for (const t of tracks) t?.stop(); }

  after(ms, fn) { const id = setTimeout(fn, ms); this.timers.add(() => clearTimeout(id)); }
  every(ms, fn) { const id = setInterval(fn, ms); this.timers.add(() => clearInterval(id)); }
  hook(target, name, fn) {
    target?.addEventListener?.(name, fn);
    this.unhook.push(() => target?.removeEventListener?.(name, fn));
  }
}

// OpenAI's reasons for closing, in the hub's words. The hub knows best when it was the one to close.
const CLOSED = { expired: 'expired', content: 'content', connection_lost: 'connection_lost' };

function preferH264(transceiver) {
  const all = RTCRtpReceiver.getCapabilities?.('video')?.codecs;
  if (!all || !transceiver.setCodecPreferences) return; // Safari of old: H.264 is first there anyway
  const first = all.filter((c) => /h264/i.test(c.mimeType));
  try {
    transceiver.setCodecPreferences([...first, ...all.filter((c) => !first.includes(c))]);
  } catch (e) {
    console.warn('Could not put H.264 first:', e.message);
  }
}

/** Resolves when every network route is in the offer, or after two seconds with those found so far. */
function gathered(pc) {
  return new Promise((done) => {
    if (pc.iceGatheringState === 'complete') return done();
    setTimeout(done, 2000);
    pc.addEventListener('icegatheringstatechange', () => { if (pc.iceGatheringState === 'complete') done(); });
  });
}

/** 0..1 for quiet..loud speech, from a 0..1 signal size. */
const loudness = (size) => (size > 0 ? Math.min(1, Math.max(0, (20 * Math.log10(size) + 48) / 36)) : 0);

/** The browser's audio engine, made on a tap because phones insist on one. Only ever measures. */
export class Sound {
  resume() {
    const Engine = window.AudioContext ?? window.webkitAudioContext;
    if (!Engine) return;
    this.engine ??= new Engine();
    if (this.engine.state !== 'running') this.engine.resume().catch(() => {});
  }

  meter(stream) {
    if (!this.engine) return null;
    let from;
    // The light can do without a level; the call must not fail for one.
    try { from = this.engine.createMediaStreamSource(stream); } catch (e) { console.warn('No level for the light:', e.message); return null; }
    const tap = this.engine.createAnalyser();
    tap.fftSize = 512;
    from.connect(tap);
    const wave = new Uint8Array(tap.fftSize);
    return {
      read() {
        tap.getByteTimeDomainData(wave);
        let sum = 0;
        for (const v of wave) sum += (v - 128) ** 2;
        return loudness(Math.sqrt(sum / wave.length) / 128);
      },
      stop() { from.disconnect(); },
    };
  }
}

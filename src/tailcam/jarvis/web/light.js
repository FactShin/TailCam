// The light: a wound filament in the shape of the Jarvis mark, drawn in real perspective.
// Two passes: a full-canvas glow worked out per pixel, then the wire itself as thin ribbons.
// Where WebGL is missing the element falls back to a CSS ring (see .light-css in styles.css).

const INK = [7, 9, 12];
const LINE = [35, 41, 50];
const FILAMENT = [255, 180, 84];
const CORE = [255, 227, 176];
const ALARM = [255, 107, 94];
const ALARM_HOT = [255, 190, 180];

const STRANDS = 3;
const TURNS = 34; // times each strand winds round the ring
const STEPS = TURNS * 26;

// heat: the wire. glow: the air round it. core: the point in the middle. cold: unlit metal.
const LOOK = {
  off:        { heat: 0.00, glow: 0.00, core: 0.00, cold: 1.0 },
  connecting: { heat: 0.90, glow: 0.62, core: 0.18, cold: 0.6 },
  listening:  { heat: 0.78, glow: 0.60, core: 0.42, cold: 0.0 },
  speaking:   { heat: 0.72, glow: 0.62, core: 0.72, cold: 0.0 },
  thinking:   { heat: 0.86, glow: 0.60, core: 0.34, cold: 0.0 },
  standby:    { heat: 0.25, glow: 0.15, core: 0.16, cold: 0.5 },
  error:      { heat: 0.62, glow: 0.34, core: 0.26, cold: 0.2 },
};
const STILL = new Set(['off', 'standby', 'error']);

const COMMON = `
precision highp float;
uniform vec2 uSize;     // canvas, device px
uniform vec2 uCentre;   // ring centre, device px from the bottom left
uniform float uRadius;  // ring radius, device px
uniform mat3 uTurn;     // ring space to view space
uniform float uTime, uHeat, uGlow, uCore, uCold, uMic, uVoice, uGap, uFrom, uLen;
uniform vec3 uWarm, uHot, uLine;
const float D = 3.4;    // eye to ring, in ring radii: close enough for the near side to loom
const float PI = 3.14159265;
float vignette(vec2 px) {
  vec2 e = min(px, uSize - px) / (0.17 * min(uSize.x, uSize.y));
  vec2 s = smoothstep(0.0, 1.0, clamp(e, 0.0, 1.0));
  return s.x * s.y;
}`;

const GLOW_VS = `
attribute vec2 aPos;
void main() { gl_Position = vec4(aPos, 0.0, 1.0); }`;

const GLOW_FS = `${COMMON}
uniform vec3 uInk;
float hash(vec2 p) { return fract(sin(dot(p, vec2(12.9898, 78.233))) * 43758.5453); }
// Light in the air at this pixel from the wire at angle a.
float air(vec3 o, vec3 d, float a) {
  vec3 c = vec3(cos(a + uGap), sin(a + uGap), 0.0);
  float r = length(o + d * dot(c - o, d) - c);
  float near = 0.62 + 0.55 * smoothstep(-0.6, 0.6, (uTurn * c).z);
  float breath = 1.0 + 0.9 * uMic;
  return near * uGlow * breath * (
      0.34 / (1.0 + pow(r / 0.085, 2.0))
    + 0.20 * exp(-r * 4.2)
    + 0.055 * exp(-r * 1.5) * breath);
}
void main() {
  vec2 q = gl_FragCoord.xy - uCentre;
  // The ray through this pixel, in ring space (v * M is M transposed times v).
  vec3 o = vec3(0.0, 0.0, D) * uTurn;
  vec3 d = normalize(vec3(q, -uRadius * D)) * uTurn;

  // Nearest approach of the ray to the full ring: start where it meets the ring's plane, refine.
  vec3 p = o - d * (o.z / d.z);
  float plane = length(p.xy);
  float a = 0.0;
  for (int i = 0; i < 3; i++) {
    a = atan(p.y, p.x);
    vec3 c = vec3(cos(a), sin(a), 0.0);
    p = o + d * dot(c - o, d);
  }
  a = mod(a - uGap, 2.0 * PI);
  float end = uFrom + uLen;
  float g;
  if (a >= uFrom && a <= end) g = air(o, d, a);
  else {
    // Beside the gap both ends light the air; fade from one to the other so no seam shows.
    float open = 2.0 * PI - uLen;
    float k = clamp(mod(a - end, 2.0 * PI) / open, 0.0, 1.0);
    g = mix(air(o, d, end), air(o, d, uFrom), smoothstep(0.0, 1.0, k));
  }
  float near = 0.62 + 0.55 * smoothstep(-0.6, 0.6, (uTurn * p).z);

  // Rings of light leaving the wire along its own plane while Jarvis talks.
  float wave = 0.0;
  for (int i = 0; i < 3; i++) {
    float k = fract(uTime * 0.42 + float(i) / 3.0);
    float w = 0.06 + 0.13 * k;
    wave += exp(-pow((plane - 1.08 - 1.15 * k) / w, 2.0)) * (1.0 - k) * (1.0 - k) * smoothstep(0.0, 0.12, k);
  }
  g += wave * uVoice * 0.30 * near;

  // The core: a small solid ball a little above centre.
  vec3 cc = vec3(0.0, 0.10, 0.0);
  vec3 cp = o + d * dot(cc - o, d);
  float cr = length(cp - cc);
  float R = 0.092 * (1.0 + 0.16 * uVoice);
  float px = 1.2 / uRadius;
  float ball = 1.0 - smoothstep(R - px, R + px, cr);
  vec3 n = vec3((cp - cc).xy / R, sqrt(max(0.0, 1.0 - cr * cr / (R * R))));
  float hot = uCore * (0.75 + 0.75 * uVoice);
  float cg = hot * (0.50 * exp(-cr * 5.0) + 0.55 / (1.0 + pow(cr / 0.11, 2.0))) * (1.0 - ball);

  vec3 col = mix(uWarm, uHot, clamp(g * 0.9, 0.0, 1.0)) * g
           + mix(uWarm, uHot, clamp(cg * 1.4, 0.0, 1.0)) * cg;
  // Unlit, the ball is dark metal with one soft highlight; lit, it burns from the middle.
  vec3 metal = uLine * (0.55 + 0.9 * max(0.0, dot(n, normalize(vec3(-0.45, 0.6, 0.65)))));
  float fire = n.z * n.z * (0.45 + 1.1 * hot);
  vec3 burn = mix(uWarm, uHot, smoothstep(0.15, 0.8, fire)) * (0.35 + 0.9 * n.z) * min(3.2, 0.5 + 5.0 * hot);
  col += ball * mix(metal, burn, clamp(hot * 5.0, 0.0, 1.0));

  col = 1.0 - exp(-col * 1.25);
  col = uInk + col * vignette(gl_FragCoord.xy);
  col += (hash(gl_FragCoord.xy + fract(uTime)) - 0.5) / 160.0; // hides banding in the dark falloff
  gl_FragColor = vec4(col, 1.0);
}`;

const WIRE_VS = `${COMMON}
attribute vec3 aAt;     // place along the wire 0..1, side -1..1, strand
varying float vSide, vShade, vEnds, vHead;
vec3 wire(float t) {
  float a = uFrom + uLen * t;
  float whole = a / (2.0 * PI);
  float ends = smoothstep(0.0, 0.035, t) * smoothstep(0.0, 0.035, 1.0 - t);
  // The coil swells where the voice passes through it.
  float swell = uMic * (0.55 + 0.45 * sin(a * 3.0 - uTime * 5.0) * sin(a * 5.0 + uTime * 3.1));
  float thick = (0.044 + 0.052 * swell) * mix(0.25, 1.0, ends);
  float w = whole * ${(TURNS).toFixed(1)} * 2.0 * PI + aAt.z * 2.0 * PI / ${STRANDS.toFixed(1)} + uTime * 0.5;
  float r = 1.0 + thick * cos(w);
  return vec3(r * cos(a + uGap), r * sin(a + uGap), thick * sin(w));
}
vec2 flat2(vec3 v) { return v.xy * uRadius * D / (D - v.z); }
void main() {
  float e = 0.0004;
  vec3 v = uTurn * wire(aAt.x);
  vec2 a = flat2(uTurn * wire(aAt.x - e)), b = flat2(uTurn * wire(aAt.x + e));
  vec2 dir = normalize(b - a + vec2(1e-5));
  float loom = D / (D - v.z);
  float px = max(1.1, 0.0125 * uRadius * loom);
  // Where a winding turns end-on its ribbon folds over itself; dim it there or it sparkles.
  float fold = smoothstep(0.12, 1.0, length(b - a) / (2.0 * e * uRadius * 8.0));
  vec2 at = flat2(v) + vec2(-dir.y, dir.x) * aAt.y * px * 1.8;
  // The half of each winding that faces away is dimmer, and so is the far side of the ring.
  vec3 middle = uTurn * vec3(cos(uFrom + uLen * aAt.x + uGap), sin(uFrom + uLen * aAt.x + uGap), 0.0);
  float facing = clamp((v.z - middle.z) / 0.045, -1.0, 1.0);
  vShade = fold * (0.62 + 0.38 * facing) * mix(0.5, 1.12, smoothstep(-0.6, 0.6, middle.z));
  vSide = aAt.y;
  vEnds = smoothstep(0.0, 0.05, aAt.x) * smoothstep(0.0, 0.05, 1.0 - aAt.x);
  vHead = aAt.x;
  gl_Position = vec4((uCentre + at) / uSize * 2.0 - 1.0, 0.0, 1.0);
}`;

const WIRE_FS = `${COMMON}
varying float vSide, vShade, vEnds, vHead;
uniform float uHead;
void main() {
  float line = exp(-vSide * vSide * 3.6);
  float heat = uHeat * vShade * (0.35 + 0.65 * vEnds) * (1.0 + 0.45 * uMic);
  heat *= 1.0 + uHead * (1.6 * pow(vHead, 10.0) - 0.35);
  vec3 hot = mix(uWarm, uHot, smoothstep(0.35, 1.0, heat * line)) * heat * line;
  vec3 metal = uLine * (0.35 + 1.5 * vShade * vShade) * line * uCold;
  vec3 col = (hot + metal * (1.0 - min(1.0, uHeat * 2.0))) * vignette(gl_FragCoord.xy);
  gl_FragColor = vec4(min(col, 1.0), 0.0);
}`;

const rgb = (c) => c.map((v) => v / 255);
const mix = (a, b, k) => a + (b - a) * k;

export class Light {
  /**
   * @param host element that carries the state and holds the fallback ring
   * @param canvas element the ring is drawn on
   */
  constructor(host, canvas) {
    this.host = host;
    this.canvas = canvas;
    this.state = 'off';
    this.levels = () => ({ mic: 0, voice: 0 });
    this.now = { ...LOOK.off, mic: 0, voice: 0, alarm: 0, shift: 0 };
    this.shift = 0;
    this.gap = 0;
    this.drawn = 1;
    this.time = 0;
    this.last = 0;
    this.frame = 0;
    this.calm = matchMedia('(prefers-reduced-motion: reduce)');
    this.calm.addEventListener?.('change', () => this.wake());
    this.start();
    // A phone may take the graphics context away while the page is in the background.
    canvas.addEventListener('webglcontextlost', (e) => { e.preventDefault(); this.gl = null; this.fallback(true); });
    canvas.addEventListener('webglcontextrestored', () => this.start());
    new ResizeObserver(() => { this.settled = false; this.wake(); }).observe(canvas);
    document.addEventListener('visibilitychange', () => this.wake());
  }

  start() {
    try {
      this.gl = this.canvas.getContext('webgl', { alpha: false, antialias: false, depth: false, powerPreference: 'low-power' });
      if (this.gl) this.build();
    } catch (e) {
      console.warn('The light is using its simple form:', e.message);
      this.gl = null;
    }
    this.fallback(!this.gl);
    this.wake();
  }

  fallback(on) { this.host.classList.toggle('light-css', on); }

  build() {
    const gl = this.gl;
    const program = (vs, fs) => {
      const p = gl.createProgram();
      for (const [type, src] of [[gl.VERTEX_SHADER, vs], [gl.FRAGMENT_SHADER, fs]]) {
        const s = gl.createShader(type);
        gl.shaderSource(s, src);
        gl.compileShader(s);
        if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(s) || 'shader');
        gl.attachShader(p, s);
      }
      gl.linkProgram(p);
      if (!gl.getProgramParameter(p, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(p) || 'link');
      const at = {};
      return { p, at: (n) => (n in at ? at[n] : (at[n] = gl.getUniformLocation(p, n))) };
    };
    this.glow = program(GLOW_VS, GLOW_FS);
    this.wire = program(WIRE_VS, WIRE_FS);
    this.quad = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, this.quad);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
    const v = [];
    for (let s = 0; s < STRANDS; s++) for (let i = 0; i <= STEPS; i++) v.push(i / STEPS, -1, s, i / STEPS, 1, s);
    this.coil = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, this.coil);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(v), gl.STATIC_DRAW);
  }

  /** One of the names in LOOK. */
  set(state) {
    if (state === this.state) return;
    this.state = state;
    this.host.dataset.light = state;
    if (state === 'connecting') this.time = 0;
    this.settled = false;
    this.wake();
  }

  /** Moves the ring aside (0..1) to leave room for the camera picture. */
  aside(k) {
    if (k === this.shift) return;
    this.shift = k;
    this.settled = false;
    this.wake();
  }

  wake() {
    if (!this.frame && !document.hidden) {
      this.last = 0;
      this.frame = requestAnimationFrame((t) => this.tick(t));
    }
  }

  tick(ms) {
    this.frame = 0;
    if (document.hidden) return;
    // Fast screens would draw this 120 times a second for no visible gain.
    if (this.last && ms - this.last < 14) { this.frame = requestAnimationFrame((t) => this.tick(t)); return; }
    const dt = this.last ? Math.min(0.05, (ms - this.last) / 1000) : 0.016;
    this.last = ms;
    const calm = this.calm.matches;
    const { mic, voice } = this.levels();
    const look = LOOK[this.state];
    const n = this.now;
    const ease = calm ? 1 : 1 - Math.exp(-dt * 6);
    let moving = 0;
    const to = (key, target, k) => { const was = n[key]; n[key] = mix(was, target, k); moving = Math.max(moving, Math.abs(target - n[key])); };
    for (const key of ['heat', 'glow', 'core', 'cold']) to(key, look[key], ease);
    to('alarm', this.state === 'error' ? 1 : 0, ease);
    to('shift', this.shift, calm ? 1 : 1 - Math.exp(-dt * 5));
    // Levels rise fast and fall slowly, the way a hot wire does.
    const hears = !calm && (this.state === 'listening' || this.state === 'thinking');
    const talks = !calm && this.state === 'speaking';
    to('mic', hears ? mic : 0, 1 - Math.exp(-dt * (mic > n.mic ? 18 : 5)));
    to('voice', talks ? 0.25 + 0.75 * voice : 0, 1 - Math.exp(-dt * (voice > n.voice ? 20 : 5)));
    const alive = !calm && !STILL.has(this.state);
    if (alive) this.time += dt;
    if (alive && this.state === 'thinking') this.gap -= dt * 0.85;
    else if (this.gap) {
      // Come to rest the short way round, back at the lower right.
      const rest = Math.round(this.gap / (2 * Math.PI)) * 2 * Math.PI;
      this.gap = calm || Math.abs(this.gap - rest) < 0.002 ? 0 : mix(this.gap, rest, ease);
      moving = Math.max(moving, Math.abs(this.gap));
    }
    this.drawn = this.state === 'connecting' && !calm ? this.time % 1 : mix(this.drawn, 1, calm ? 1 : ease);
    moving = Math.max(moving, 1 - this.drawn);
    if (this.gl) this.paint();
    else this.host.style.setProperty('--level', (talks ? n.voice : n.mic).toFixed(3));
    // A still light costs no battery: stop drawing once it has settled.
    if (alive || moving > 0.002) this.frame = requestAnimationFrame((t) => this.tick(t));
  }

  paint() {
    const { gl, canvas, now: n } = this;
    const scale = Math.min(devicePixelRatio || 1, 2);
    const w = Math.round(canvas.clientWidth * scale), h = Math.round(canvas.clientHeight * scale);
    if (!w || !h) return;
    if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; }
    gl.viewport(0, 0, w, h);

    const radius = Math.min(w * 0.31, h * 0.335) * mix(1, 0.94, n.shift);
    const cx = w * mix(0.5, 0.43, n.shift), cy = h * mix(0.5, 0.54, n.shift);
    const sway = Math.sin(this.time * 0.45), roll = Math.cos(this.time * 0.33);
    const x = -0.58 + 0.05 * sway, y = 0.17 + 0.07 * roll;
    const [sx, kx, sy, ky] = [Math.sin(x), Math.cos(x), Math.sin(y), Math.cos(y)];
    // Tilt about x, then turn about y. Column order, as WebGL wants it.
    const turn = [ky, 0, -sy, sx * sy, kx, sx * ky, kx * sy, -sx, kx * ky];
    const open = 0.62; // the gap, in radians
    const len = 2 * Math.PI - open;
    const warm = rgb(FILAMENT.map((v, i) => mix(v, ALARM[i], n.alarm)));
    const hot = rgb(CORE.map((v, i) => mix(v, ALARM_HOT[i], n.alarm)));

    const use = (prog) => {
      gl.useProgram(prog.p);
      gl.uniform2f(prog.at('uSize'), w, h);
      gl.uniform2f(prog.at('uCentre'), cx, cy);
      gl.uniform1f(prog.at('uRadius'), radius);
      gl.uniformMatrix3fv(prog.at('uTurn'), false, turn);
      gl.uniform1f(prog.at('uTime'), this.time);
      gl.uniform1f(prog.at('uHeat'), n.heat);
      gl.uniform1f(prog.at('uGlow'), n.glow);
      gl.uniform1f(prog.at('uCore'), n.core);
      gl.uniform1f(prog.at('uCold'), n.cold);
      gl.uniform1f(prog.at('uMic'), n.mic);
      gl.uniform1f(prog.at('uVoice'), n.voice);
      gl.uniform1f(prog.at('uGap'), -Math.PI / 4 + this.gap);
      gl.uniform1f(prog.at('uFrom'), open / 2);
      gl.uniform1f(prog.at('uLen'), Math.max(0.02, len * this.drawn));
      gl.uniform3fv(prog.at('uWarm'), warm);
      gl.uniform3fv(prog.at('uHot'), hot);
      gl.uniform3fv(prog.at('uLine'), rgb(LINE));
    };

    gl.disable(gl.BLEND);
    use(this.glow);
    gl.uniform3fv(this.glow.at('uInk'), rgb(INK));
    gl.bindBuffer(gl.ARRAY_BUFFER, this.quad);
    const pos = gl.getAttribLocation(this.glow.p, 'aPos');
    gl.enableVertexAttribArray(pos);
    gl.vertexAttribPointer(pos, 2, gl.FLOAT, false, 0, 0);
    gl.drawArrays(gl.TRIANGLES, 0, 3);

    gl.enable(gl.BLEND);
    gl.blendFunc(gl.ONE, gl.ONE);
    use(this.wire);
    gl.uniform1f(this.wire.at('uHead'), this.state === 'connecting' ? 1 : 0);
    gl.bindBuffer(gl.ARRAY_BUFFER, this.coil);
    const at = gl.getAttribLocation(this.wire.p, 'aAt');
    gl.enableVertexAttribArray(at);
    gl.vertexAttribPointer(at, 3, gl.FLOAT, false, 0, 0);
    const per = (STEPS + 1) * 2;
    for (let s = 0; s < STRANDS; s++) gl.drawArrays(gl.TRIANGLE_STRIP, s * per, per);
  }
}

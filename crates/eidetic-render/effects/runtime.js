// Eidetic's effect runtime (ADR-0015): eases, progress, interpolation, a
// seeded PRNG and the safe zone, shared by every built-in effect. Effects
// register a mount function; each mounted effect returns { renderAt(t) },
// a pure function of reel time the composition calls on every seek.
(() => {
  const FONT = '800 100px "Eidetic Inter"';
  const mounts = Object.create(null);
  const clamp01 = x => Math.min(1, Math.max(0, x));
  const hex = c => [1, 3, 5].map(i => parseInt(c.slice(i, i + 2), 16));
  const FX = {
    family: '"Eidetic Inter"',
    register(id, mount) {
      mounts[id] = mount;
    },
    mount(use, host) {
      const m = mounts[use.id];
      if (!m) throw new Error('no effect module registered for ' + use.id);
      return m(use, host, FX);
    },
    expoIn: p => (p <= 0 ? 0 : Math.pow(2, 10 * (p - 1))),
    expoOut: p => (p >= 1 ? 1 : 1 - Math.pow(2, -10 * p)),
    expoInOut: p =>
      p <= 0 ? 0 : p >= 1 ? 1 : p < 0.5 ? Math.pow(2, 20 * p - 10) / 2 : (2 - Math.pow(2, 10 - 20 * p)) / 2,
    power2In: p => p * p,
    power3In: p => p * p * p,
    power3Out: p => 1 - Math.pow(1 - p, 3),
    // How far t is through [at, at + dur], clamped to 0..1.
    progress: (t, at, dur) => (dur > 0 ? clamp01((t - at) / dur) : t >= at ? 1 : 0),
    lerp: (a, b, p) => a + (b - a) * p,
    // Two polygons with the same number of [x, y] points.
    lerpPoly: (A, B, p) => A.map((a, i) => [FX.lerp(a[0], B[i][0], p), FX.lerp(a[1], B[i][1], p)]),
    // [x, y] points in percent of the frame as a CSS clip-path polygon.
    polyCss: P => 'polygon(' + P.map(([x, y]) => `${x}% ${y}%`).join(', ') + ')',
    // Two '#rrggbb' colours, channel by channel.
    lerpColour(a, b, p) {
      const [x, y] = [hex(a), hex(b)];
      return '#' + x.map((v, i) => Math.round(FX.lerp(v, y[i], p)).toString(16).padStart(2, '0')).join('');
    },
    // A seeded PRNG: the same seed gives the same numbers on every render.
    mulberry32(seed) {
      let a = seed >>> 0;
      return () => {
        a = (a + 0x6d2b79f5) >>> 0;
        let t = a;
        t = Math.imul(t ^ (t >>> 15), t | 1);
        t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
      };
    },
    // The use's safe zone in frame pixels.
    safe(use) {
      const [x0, y0, x1, y1] = use.safe;
      return { x: x0, y: y0, w: x1 - x0, h: y1 - y0 };
    },
    // Whether the bundled font is ready to draw with.
    fontReady: () => !document.fonts || document.fonts.check(FONT),
  };
  window.EideticFX = FX;
  if (document.fonts) document.fonts.load(FONT);
})();

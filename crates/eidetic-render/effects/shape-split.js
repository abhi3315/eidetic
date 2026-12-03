// The `shape-split` effect, a covering effect: it owns the panels of its
// range. The first slot's panel fills the frame; each later one opens at its
// own reel start (`at`), clipped from a degenerate polygon to its final one
// (expo-out), or as a circle growing from its centre (the iris, expo-in-out),
// stacked over the panels already showing, its footage settling from 1.14x
// to 1x (power3-out, 0.5 s). The strokes along each new split draw on with
// stroke-dashoffset (expo-out, 0.28 s) and fade 0.9 s later (power2-in,
// 0.35 s), or as soon as the next group starts opening (0.1 s), given as
// `stroke_fade` [at, secs]; the iris ring follows the circle and fades from 0.45 s in. The
// composition writes the stroke lines into the range's group; the geometry
// comes worked out in `use.openings`. Every value is a pure function of t.
EideticFX.register('shape-split', (use, host, FX) => {
  const $ = id => document.getElementById(id);
  const base = $(use.base);
  const svg = use.svg ? $(use.svg) : null;
  const ops = use.openings.map(o => ({
    o,
    panel: $(o.panel),
    video: $(o.video),
    ease: o.ease === 'expoInOut' ? FX.expoInOut : FX.expoOut,
    strokes: o.strokes.map(s => ({ el: $(s.id), len: s.len })),
    ring: o.ring ? $(o.ring) : null,
  }));
  host.style.cssText = 'position:absolute;inset:0;visibility:hidden';

  return {
    renderAt(t) {
      base.style.zIndex = '1';
      base.style.clipPath = 'none';
      for (const x of ops) {
        const o = x.o;
        const p = x.ease(FX.progress(t, o.at, o.secs));
        x.panel.style.zIndex = String(o.z);
        x.panel.style.clipPath = o.circle
          ? `circle(${FX.lerp(0, o.circle.r, p)}px at ${o.circle.x}% ${o.circle.y}%)`
          : FX.polyCss(FX.lerpPoly(o.from, o.to, p));
        const zoom = 0.14 * (1 - FX.power3Out(FX.progress(t, o.at, 0.5)));
        x.video.style.transform = `scale(${1 + zoom})`;
        const shown = t >= o.at;
        for (const s of x.strokes) {
          const drawn = FX.expoOut(FX.progress(t, o.at, 0.28));
          s.el.setAttribute('stroke-dashoffset', String(s.len * (1 - drawn)));
          const [fadeAt, fadeSecs] = o.stroke_fade;
          s.el.setAttribute('opacity', String(shown ? 1 - FX.power2In(FX.progress(t, fadeAt, fadeSecs)) : 0));
        }
        if (x.ring) {
          x.ring.setAttribute('r', String(FX.lerp(0, o.circle.r, p)));
          x.ring.setAttribute('opacity', String(shown ? 1 - FX.progress(t, o.at + 0.45, 0.2) : 0));
        }
      }
      if (svg) svg.style.visibility = t >= use.start && t < use.until ? 'visible' : 'hidden';
    },
  };
});

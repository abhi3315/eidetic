// The `punch-in` effect: each covered slot's footage zooms in on the music's
// beats. The hits and the moves come worked out in `use.slots` (pulse: in
// over 0.06 s, expo-out, then back to 1 by 60% of the gap to the next hit or
// the slot's end, power3-out; punch: each snap in or out over 0.08 s,
// expo-out, holding in between); this only plays them. Each slot's video
// scales about its origin (its face, or the frame's centre); a scale of 1 or
// more about a point inside the frame always covers the panel. While zoomed
// the panel clips its footage to itself, so a slide or whip that moves the
// panel never shows the enlarged picture past it. At exactly 1 nothing is
// set, so those frames are the footage as it plays without the effect.
EideticFX.register('punch-in', (use, host, FX) => {
  const $ = id => document.getElementById(id);
  const ease = { expoOut: FX.expoOut, power3Out: FX.power3Out };
  const slots = use.slots.map(s => ({ s, panel: $(s.panel), video: $(s.video) }));
  for (const x of slots) x.video.style.transformOrigin = `${x.s.origin[0]}% ${x.s.origin[1]}%`;
  host.style.cssText = 'position:absolute;inset:0;visibility:hidden';
  // 1 outside the slot's window and before its first move; otherwise where
  // the last move begun by t has got to.
  const scaleAt = (s, t) => {
    if (t < s.start || t >= s.until) return 1;
    let k = 1;
    for (const m of s.moves) {
      if (m.at > t) break;
      const p = FX.progress(t, m.at, m.secs);
      k = p >= 1 ? m.to : FX.lerp(m.from, m.to, ease[m.ease](p));
    }
    return k;
  };

  return {
    renderAt(t) {
      for (const x of slots) {
        const k = scaleAt(x.s, t);
        x.video.style.transform = k === 1 ? 'none' : `scale(${k})`;
        x.panel.style.overflow = k === 1 ? '' : 'hidden';
      }
    },
  };
});

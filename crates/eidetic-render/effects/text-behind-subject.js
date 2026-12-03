// The `text-behind-subject` effect: one line of heavy capitals behind the
// person in one shot. The host sits inside the slot's own panel, between
// the footage and the cutout of the person, so joints move all three
// together and the head covers the letters' lower part. Everything about
// the layout and the timing was worked out in Rust (use.motion, the letter
// positions in the markup); this only plays it back: each letter rises
// from use.rise px below with its opacity, expo-out, left to right; the
// kicker fades in a little later; everything sinks away (power3-in) just
// before the slot ends. Letters reach the page through textContent only.
EideticFX.register('text-behind-subject', (use, host, FX) => {
  const m = use.motion;
  const byId = id => document.getElementById(id);
  const letters = use.letters.map((id, i) => {
    const e = byId(id);
    e.textContent = use.chars[i];
    return e;
  });
  const kicker = use.kletters.map((id, i) => {
    const e = byId(id);
    e.textContent = use.kchars[i];
    return e;
  });
  const scrim = byId(use.scrim);
  const s = Math.min(use.width / 1080, use.height / 1920);
  const set = (e, dy, o) => {
    e.setAttribute('transform', `translate(0 ${dy})`);
    e.setAttribute('opacity', String(o));
  };

  return {
    renderAt(t) {
      const on = t >= use.start && t < use.end;
      host.style.visibility = on ? 'visible' : 'hidden';
      if (!on) return;
      // A missing font is drawn as a magenta frame rather than in a
      // fallback face, so a render that lost it cannot pass for a good one.
      host.style.background = FX.fontReady() ? 'transparent' : '#ff00ff';
      const local = t - use.start;
      const gone = FX.power3In(FX.progress(local, m.exit_at, m.exit_secs));
      const sink = 0.5 * use.rise * gone;
      letters.forEach((e, i) => {
        const p = FX.expoOut(FX.progress(local, m.start + m.stagger * i, m.rise));
        set(e, use.rise * (1 - p) + sink, p * (1 - gone));
      });
      const k = FX.expoOut(FX.progress(local, m.kicker_at, m.kicker_secs));
      kicker.forEach(e => set(e, 14 * s * (1 - k) + sink, k * (1 - gone)));
      const shown = FX.expoOut(FX.progress(local, m.start, m.rise));
      scrim.style.opacity = String(shown * (1 - gone));
    },
  };
});

// The `freeze-title` effect: the reel's last shot holds one frame, and a
// line of heavy capitals rises in behind the person matted from it. Like a
// text-behind-subject, the host sits inside the slot's panel between the
// footage and the cutout; the subtitle's host (use.over) sits above the
// cutout. Everything about the layout and the timing was worked out in Rust
// (use.motion from the freeze, the letter positions in the markup); this
// only plays it back from use.freeze: each letter rises from use.rise px
// below with its opacity, expo-out, left to right; the subtitle fades in a
// little later; nothing leaves, the reel ends on it. Letters reach the page
// through textContent only.
EideticFX.register('freeze-title', (use, host, FX) => {
  const m = use.motion;
  const byId = id => document.getElementById(id);
  const fill = (ids, chars) =>
    ids.map((id, i) => {
      const e = byId(id);
      e.textContent = chars[i];
      return e;
    });
  const letters = fill(use.letters, use.chars);
  const subtitle = fill(use.sletters, use.schars);
  const scrim = byId(use.scrim);
  const over = byId(use.over);
  const shade = use.shade ? byId(use.shade) : null;
  const s = Math.min(use.width / 1080, use.height / 1920);
  const set = (e, dy, o) => {
    e.setAttribute('transform', `translate(0 ${dy})`);
    e.setAttribute('opacity', String(o));
  };

  return {
    renderAt(t) {
      const on = t >= use.freeze && t < use.end;
      host.style.visibility = on ? 'visible' : 'hidden';
      over.style.visibility = on ? 'visible' : 'hidden';
      if (!on) return;
      // A missing font is drawn as a magenta frame rather than in a
      // fallback face, so a render that lost it cannot pass for a good one.
      host.style.background = FX.fontReady() ? 'transparent' : '#ff00ff';
      const local = t - use.freeze;
      letters.forEach((e, i) => {
        const p = FX.expoOut(FX.progress(local, m.start + m.stagger * i, m.rise));
        set(e, use.rise * (1 - p), p);
      });
      const k = FX.expoOut(FX.progress(local, m.kicker_at, m.kicker_secs));
      subtitle.forEach(e => set(e, 14 * s * (1 - k), k));
      if (shade) shade.style.opacity = String(k);
      scrim.style.opacity = String(FX.expoOut(FX.progress(local, m.start, m.rise)));
    },
  };
});

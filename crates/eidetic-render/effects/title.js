// The `title` effect: big type over a run of slots. Each word rises into
// view from its own clipped line (expo-out, 0.45 s, 50 ms apart), the
// subtitle 0.3 s later; everything leaves upward faster (power3-in, 0.25 s)
// and is gone when the range ends. On a range too short for that, the
// delays shrink so the last word has settled before the leave begins. A gradient scrim behind the text keeps
// it legible without shadows. Text reaches the page through textContent
// only.
EideticFX.register('title', (use, host, FX) => {
  const p = use.params;
  const z = FX.safe(use);
  const s = Math.min(use.width / 1080, use.height / 1920);
  const IN = 0.45, STAGGER = 0.05, SUB_DELAY = 0.3, OUT = 0.25;
  const WORD_BREAK = /[ \t\n\r\f]+/;
  const el = (tag, css) => {
    const e = document.createElement(tag);
    e.style.cssText = css;
    return e;
  };

  host.style.cssText = 'position:absolute;inset:0;visibility:hidden';
  const box = el(
    'div',
    `position:absolute;left:${z.x}px;top:${z.y}px;width:${z.w}px;height:${z.h}px;` +
      `display:flex;flex-direction:column;align-items:center;` +
      `justify-content:${p.position === 'top' ? 'flex-start' : 'center'}`
  );
  const block = el('div', 'position:relative;width:100%;text-align:center');
  // Words break at ASCII spaces only: a no-break space keeps its words
  // together, as it would anywhere else.
  const words = p.text.split(WORD_BREAK);
  const longest = Math.max(...words.map(w => w.length));
  let size = Math.min(132 * s, z.w / (0.62 * longest));
  const pad = 0.6 * size;
  const scrim = el(
    'div',
    `position:absolute;left:${-z.x}px;width:${use.width}px;bottom:${-pad}px;opacity:0;` +
      (p.position === 'top'
        ? `top:${-z.y}px;background:linear-gradient(180deg,rgba(0,0,0,0.6) 0%,rgba(0,0,0,0.45) 65%,rgba(0,0,0,0) 100%)`
        : `top:${-pad}px;background:linear-gradient(180deg,rgba(0,0,0,0) 0%,rgba(0,0,0,0.5) 28%,rgba(0,0,0,0.5) 72%,rgba(0,0,0,0) 100%)`)
  );
  block.appendChild(scrim);

  // One flex line of words, each in its own clipping span.
  const line = (text, css) => {
    const row = el(
      'div',
      `position:relative;display:flex;flex-wrap:wrap;justify-content:center;column-gap:0.26em;` +
        `font-family:${FX.family};font-synthesis:none;line-height:1.08;${css}`
    );
    // flex:none: a clipping span would otherwise shrink to the line and
    // cut a too-wide word off instead of letting fit() see its width.
    const inner = text.split(WORD_BREAK).map(w => {
      const clip = el('span', 'display:inline-block;flex:none;overflow:hidden;vertical-align:top;padding-bottom:0.08em');
      const word = el('span', 'display:inline-block;transform:translateY(110%)');
      word.textContent = w;
      clip.appendChild(word);
      row.appendChild(clip);
      return { clip, word };
    });
    block.appendChild(row);
    return { row, inner };
  };
  const title = line(p.text, `font-weight:850;color:#ffffff;letter-spacing:-0.02em;font-size:${size}px`);
  const sub = p.subtitle
    ? line(p.subtitle, `font-weight:700;color:${p.accent};margin-top:${0.3 * size}px;font-size:${0.38 * size}px`)
    : null;
  box.appendChild(block);
  host.appendChild(box);

  // Once the font draws, shrink a line whose longest word is still wider
  // than the safe zone: the title first, then the subtitle at its share of
  // the title's size (layout depends only on the font, so this settles to
  // the same sizes on every render).
  let fitted = false;
  const fit = () => {
    fitted = true;
    const shrink = (l, px) => {
      const widest = Math.max(...l.inner.map(w => w.clip.offsetWidth || 0));
      return widest > z.w ? px * (z.w / widest) * 0.98 : px;
    };
    size = shrink(title, size);
    title.row.style.fontSize = `${size}px`;
    if (sub) {
      sub.row.style.marginTop = `${0.3 * size}px`;
      sub.row.style.fontSize = `${0.38 * size}px`; // measured at this size
      sub.row.style.fontSize = `${shrink(sub, 0.38 * size)}px`;
    }
  };

  // Delays as a fraction of the full ones, so the last word to rise has
  // finished by the time the leave starts.
  const last = Math.max(
    STAGGER * (title.inner.length - 1),
    sub ? SUB_DELAY + STAGGER * (sub.inner.length - 1) : 0
  );
  const room = use.end - OUT - IN - use.start;
  const pace = last > room ? Math.max(room, 0) / last : 1;

  // Rise in from below the clip at `at`, leave upward over the last OUT s.
  const y = (t, at) => {
    const rise = FX.expoOut(FX.progress(t, at, IN));
    const leave = FX.power3In(FX.progress(t, use.end - OUT, OUT));
    return 110 * (1 - rise) - 110 * leave;
  };

  return {
    renderAt(t) {
      const on = t >= use.start && t < use.end;
      host.style.visibility = on ? 'visible' : 'hidden';
      if (!on) return;
      const ready = FX.fontReady();
      if (ready && !fitted) fit();
      // A missing font is drawn as a magenta frame rather than in a
      // fallback face, so a render that lost it cannot pass for a good one.
      host.style.background = ready ? 'transparent' : '#ff00ff';
      title.inner.forEach((w, i) => {
        w.word.style.transform = `translateY(${y(t, use.start + pace * STAGGER * i)}%)`;
      });
      if (sub) {
        sub.inner.forEach((w, i) => {
          w.word.style.transform = `translateY(${y(t, use.start + pace * (SUB_DELAY + STAGGER * i))}%)`;
        });
      }
      const shown = FX.expoOut(FX.progress(t, use.start, IN));
      const gone = FX.power3In(FX.progress(t, use.end - OUT, OUT));
      scrim.style.opacity = String(shown * (1 - gone));
    },
  };
});

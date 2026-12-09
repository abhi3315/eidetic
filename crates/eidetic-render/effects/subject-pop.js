// The `subject-pop` effect: the person stays as filmed while the background
// behind them changes. The host sits inside the slot's own panel, between
// the footage and the cutout of the person, and holds a copy of the slot's
// segment that ffmpeg already treated; this only fades that copy in by
// opacity, power3-out, from use.fade_at to use.fade_at + use.fade_secs into
// the slot. It stays in from then on, past the slot's end too, so a joint
// out of the slot moves the treated picture with its panel.
EideticFX.register('subject-pop', (use, host, FX) => ({
  renderAt(t) {
    const p = FX.power3Out(FX.progress(t - use.start, use.fade_at, use.fade_secs));
    host.style.opacity = String(p);
  },
}));

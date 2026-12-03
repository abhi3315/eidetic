# Goals: v1.0 — reels with effects

Status: in progress (2026-12-02)

v0.9 made the planner pick good shots in a good order. The reels still look like auto-montages, because the
renderer can only cut and fade. On 2026-12-02 nine showcase reels were built by hand from the owner's iPhone
footage with HyperFrames and Remotion (`~/Videos/eidetic-showcase/`), and the owner's response set this
goal: Eidetic should make reels like those itself, with an effect library that gives deterministic output
and still leaves room to experiment. The two effects the owner named first:

- text behind the person that rises into the sky ("I'm in Kashmir, so the text goes behind me and over
  the sky saying Kashmir");
- geometric beat edits: the frame starts as a rectangle, cuts into triangles and other shapes, and each beat
  opens a new frame.

The design is ADR-0015. The review behind it: `review-out/v1-effects/` (analysis + plan review, not
committed).

## Rule for the effect library

An effect enters the built-in library only after a real reel has used it and it looked good. The showcase
reels earned these, in build order: `title`, `shape-split`, `text-behind-subject`; later, as reels need
them, kinetic word slams, a counter/altitude meter, a POV hook card, word captions over a voiceover, a
film-roll dump with date stamps, and a map route. Speed ramps are footage preparation, not effects.

## Phase 1 — the HyperFrames engine renders today's reels

1. **Shared segment preparation.** Split the per-slot encode out of `reel::render` into one function with
   the codec as a parameter (H.264 as today; 10-bit ProRes 422 HQ, BT.709 limited, colour properties set
   last). A new `EIDETIC_CACHE_DIR` in `Config` (defaulting to the base directory, `~/.cache/eidetic` on
   Linux, which also holds the live library, so renders use their own `render/` subfolder and clean it on
   success and failure). No change to what the ffmpeg engine outputs. The HDR test asserts that ffmpeg has
   zscale, so it cannot pass on untouched pixels.
2. **Engine module** in a new `eidetic-render` crate: `eidetic engine install|status`, the pinned
   lockfile, and a run wrapper (environment switches, capture mode, process-group deadline: a change to
   `eidetic_ingest::subprocess`). A fixed two-clip composition renders to a silent mp4 of the expected
   frame count with the network off, and no Chrome or ffmpeg process outlives a forced timeout. Tests that
   need the engine print why they did nothing and pass when it is absent; a CI job (manual and nightly)
   installs it (about 400 MB) and sets a variable that turns absence into a failure.
3. **Composition writer + `--engine`.** Base-track segments and joints (cut, crossfade, dip to black;
   slide and whip either matched or refused) written as a HyperFrames composition, rendered silent, then
   the existing mux. Parity is measured on synthetic one-colour-per-slot clips: the colour at every
   expected cut time (± 1 frame) matches between engines, `blackdetect` finds nothing outside dips and the
   tail fade, and the durations match; once at full size and once at the preview's half size.

## Phase 2 — the first effects

4. **Effects track + `title`.** Project format VERSION 3 only for projects with effects; effect uses
   anchored to slot ranges (ADR-0015 §5); edit ops `add_effect`, `remove_effect`, `set_effect_params`; the
   JS runtime; one bundled OFL font; MCP `list_effects` with each effect's params schema.
5. **`shape-split`.** Wedge, slanted slices, X-shatter, iris; one shape per slot start inside the range;
   white edge strokes. Face-aware without reordering (slot order is beat order): for a slot with a face
   box, pick or mirror its shape so the polygon contains the face centre after framing. Acceptance: on a
   fixture range, each panel first appears within ±1 frame of its slot's timeline position; for a fixture
   with a known face box the face centre lies inside its panel's polygon; two renders are frame-identical;
   ranges outside the effect's slot limits are refused.
6. **`text-behind-subject`.** A person matte from `u2net_human_seg` run through the workspace `ort` in
   `eidetic-ml` with a digest-pinned model (not HyperFrames' `remove-background`, which installs its own
   runtime and model on demand), stored beside the segment as an alpha clip; the text sits just below the
   top of the head so the person covers its lower part, and the shot is accepted only if the band above
   the head is plain. Acceptance: the model is digest-pinned and loads on CPU and CUDA; on a fixture clip
   with a person the matte covers the head box from the face detector; the text's lower edge is occluded by
   the person and its upper part is visible; a shot with a busy band above the head is refused with a
   reason; two renders are frame-identical.
7. **Loudness.** Both engines normalise the mix to about −14 LUFS integrated, ≤ −1 dBTP, measured before
   and after on the test corpus (the showcase reels came out at −9.5 LUFS before a manual pass).

## Phase 3 — the planner places effects

Recipe sections gain an `effects` leaning (the drop prefers `shape-split`; the opening prefers
`text-behind-subject` with the place name); the planner places one only where it fits: enough short beat
spans and distinct shots for a shape-split, a person matte with plain space above the head and a known
place for text-behind. A recipe without `effects` plans exactly as today. One starter recipe uses both.

## Footage knowledge the effects depend on (independent tickets)

- Private/avoid flags on assets, honoured by every planner and swap.
- Denser frame embeddings for videos (5 per video today is too sparse to find shots).
- Video altitude from the ISO 6709 location (always NULL for videos today).
- Border-aware place names (Umling La, Ladakh, came out as "Qumudi, Tibet").
- People from video faces (172 faces, 0 persons proposed on the iPhone library).

## Open questions for the owner

- Should agents be able to write their own effects (JS run in headless Chrome on this machine), or only
  pick and tune the built-in ones? v1 is built-in only.
- When the HyperFrames engine has parity, should `auto` prefer it for plain reels too?

## Rejected / deferred

- Remotion as a second engine; a hybrid ffmpeg compositor; GSAP in effects; a plugin system with user and
  project effect folders; a segment cache; a live preview in the web UI (later, as the second caller that
  justifies moving the reel code into a library crate).

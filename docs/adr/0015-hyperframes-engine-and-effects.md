# ADR-0015: HyperFrames renders reels with effects; ffmpeg prepares the footage

Date: 2026-12-02
Status: accepted (owner, 2026-12-02: "draft an analysis first, get it reviewed and get started"). The
effect format below is a first shape and is revisited after the first two effects ship (goals-v1.0.md).

## Context

The owner wants reels like the nine hand-built showcase reels of 2026-12-02 (kinetic type, text that rises
from behind the person into the sky, geometric beat splits, maps, counters), made by Eidetic rather than by
an agent writing HTML by hand. Eidetic's only renderer is an ffmpeg filter graph per slot joined by concat
or xfade (`reel::render`): it can cut, fade and grade, and it cannot draw a polygon that opens on a beat.

A blind bake-off the same day compared (X) footage in ffmpeg with graphics from a browser engine
composited as alpha overlays against (Y) HyperFrames rendering footage and graphics in one scene. The owner
could not tell them apart on a desktop or an iPhone, so the simpler one won: a browser engine renders the
whole frame, and ffmpeg only prepares footage (tone map, rotate, frame, scale).

Measured for this decision (work in `~/.cache/eidetic-bakeoff/spikes/`, HyperFrames 0.10.9):

- Effect code that builds its own DOM at load (text, SVG) renders, and HyperFrames' `check` inspects it.
- A composition with no `<audio>` renders a video-only file.
- Effects need no animation library: a pure `renderAt(t)` driven by HyperFrames' `hf-seek` event renders,
  passes `check` once the root has `data-no-timeline`, and two renders are bit-identical (framemd5). A GSAP
  composition with blurred `text-shadow` text differed between two renders on 66 of 244 frames (PSNR 47.4
  to 53.6 dB; the cause is not isolated).
- HyperFrames is Apache-2.0, needs Node >= 22.19, about 120 MB of npm packages and a 283 MB
  chrome-headless-shell. It sends telemetry by default (opt-out `HYPERFRAMES_NO_TELEMETRY=1` /
  `DO_NOT_TRACK=1`), checks for updates (`HYPERFRAMES_NO_UPDATE_CHECK=1`), installs optional pieces on
  demand, and its code carries a jsdelivr default URL for GSAP (when it is fetched was not confirmed, so a
  render with the network off is part of the engine's acceptance).
- GSAP is not open source: Webflow's "Standard no-charge licence" allows commercial use, forbids use in
  no-code visual animation builders that compete with Webflow, and can be amended by Webflow at any time
  (https://gsap.com/standard-license, read in full).

## Decision

1. **One effect engine: HyperFrames, pinned.** Effects are not implemented twice. Portability lives in the
   layers above the engine: the project file is Eidetic's own JSON, and an effect is a pure function of
   time over plain DOM/CSS/SVG, which any frame-seeking browser renderer could drive (HyperFrames'
   `hf-seek` today; a Remotion or Playwright driver is possible but untested and not planned). Remotion is
   not adopted (React build step; free only for individuals and small companies).
2. **The ffmpeg renderer stays** as the engine that needs nothing but ffmpeg (the single-binary promise of
   ADR-0009 holds for plain cuts). Which engine renders is a property of the render call, not of the
   project: `--engine auto|ffmpeg|hyperframes` on `eidetic reel render` and the MCP `render` tool, where
   `auto` picks HyperFrames when the project has effects and ffmpeg otherwise. A project with effects
   refuses `--engine ffmpeg`, naming the install command.
3. **Both engines use the same prepared segments.** The per-slot encode in `reel::render` (photos and Ken
   Burns, scenic blur fill, `Fit`, rotation and focus, tone map, look, tail fade, overlap media for
   transitions) becomes one "prepare segment" step with the codec as a parameter: H.264 for the ffmpeg
   engine as today, 10-bit ProRes 422 HQ tagged BT.709 limited for HyperFrames. The HyperFrames engine
   composes those segments and does the joints; it never re-frames footage. Parity of framing between
   engines then holds by construction. Segments are written to a per-render work directory under
   Eidetic's cache directory (`EIDETIC_CACHE_DIR`), not `/tmp`: a minute of ProRes HQ at 1080x1920 is over
   a gigabyte, and the bake-off filled tmpfs `/tmp` once. No segment cache until preview iteration proves
   it is needed.
4. **Effects use Eidetic's own small runtime, not GSAP.** Eases, progress, interpolation (numbers,
   polygons, colours), a seeded PRNG, text fitting, the safe zone. Eidetic is MIT/Apache-2.0 and does not
   ship code under a licence its owner can amend; motion as a pure function of time is also HyperFrames'
   own rule and the most deterministic form. Compositions carry `data-no-timeline` and load nothing from the
   network.
5. **Effects are built in, typed, and anchored to slots.** Each effect is one embedded JS module plus a
   Rust params type (`serde(deny_unknown_fields)`, ranges checked in Rust, a JSON Schema via `schemars` for
   the agent), the same shape `reel::Transition` has. No user or project-local effect packages in v1:
   loading JS from beside a project would let anything that can write there run code in headless Chrome
   on the next MCP render. An effect use names a contiguous range of base-track slots: a covering effect
   (shape-split) composes those slots itself, and an overlay (title, text behind the subject) draws over
   them. In a covering range each slot's position on the timeline (the running sum of durations) is when
   its shape opens, so beat-locking comes from the planner that already places slots on beats, and reel
   length, music sync and OTIO are untouched. Rules that follow from it:
   - a panel keeps playing until the range ends, so its segment's extra media is the larger of the
     transition overlap and the hold to the end of the range; footage that runs out holds its last frame
     (it never becomes a cut or a black panel);
   - joints inside a covering range are the shapes: slots 2..n of the range must have `cut` transitions
     (refused otherwise); the transition into the first slot and out of the last behave as today;
   - the HyperFrames engine applies the reel's tail fade in the composition, so a range may end the reel;
   - each effect declares its slot-count and slot-duration limits, checked when it is added;
   - swap, retime and transition edits keep working on the slots; an edit that would split a range is
     refused with the effect's name, and dropping every slot of a range removes the effect with a note.
6. **Audio stays in Eidetic.** Compositions are silent; the existing mux lays the music under the
   rendered video with `-c:v copy`. Loudness normalisation is its own change, for both engines.
7. **Engine install is opt-in, pinned and quiet.** `eidetic engine install` installs an exact
   `hyperframes` version from an embedded lockfile into Eidetic's cache with `npm ci`, plus the browser
   HyperFrames uses; `eidetic engine status` reports Node, npm, engine and browser. Every engine run uses
   the installed binary (never `npx`), sets telemetry and update checks off, turns HyperFrames' automatic
   and optional installs off, points its cache, extract cache and ffmpeg at Eidetic's, forces one browser
   capture mode, runs in its own process group under a deadline (ADR-0011) so a timeout kills Chrome and
   its ffmpeg children too (a change to `eidetic_ingest::subprocess`, which kills only the direct child
   today), and publishes through the same staged rename as the ffmpeg engine. Its output always goes
   through Eidetic's mux or a remux, with or without music, so the mp4 comment tag carries the project id.
8. **Determinism is tested as two renders on the same machine giving identical frames** (framemd5).
   Built-in effects therefore avoid blurred shadows and CSS `filter` until the 09 difference is explained,
   and ship one bundled OFL font loaded with a relative `@font-face`: no system or remote fonts. Stored
   golden frames are not used (fonts, Chrome and GPU capture differ across machines).
9. **New code lives in a new library crate, `eidetic-render`** (thiserror): the engine module and the
   composition writer, fed a minimal `Timeline` (prepared segment paths, reel times, joints, effect uses,
   size, fps). It depends on `eidetic-core` and `eidetic-ingest`, and AGENTS.md's workspace map gains it in
   the PR that creates it. Planning, editing and segment preparation stay where they are in `eidetic-cli`; moving the
   reel code into a library crate is a separate refactor for when the server's live preview becomes its
   second caller.

## Consequences

**Good:** the reels the owner liked become reproducible from a project file; plain cut reels render
exactly as before with nothing new installed; effects are small, reviewable, deterministic files; the
agent gets a typed vocabulary of effects with bounded parameters.

**Bad / accepted:** effects need Node and about 400 MB of engine; browser capture is 8-bit sRGB (VMAF 92-96
against lossless in the bake-off, invisible to the owner); HyperFrames is young (0.10.x) and every upgrade
needs a re-check of the environment switches; OTIO export carries cuts only, as today, so effects are lost
in a hand-off to Resolve; Windows and macOS engine runs are untested.

## Alternatives considered

- **ffmpeg overlays for everything** (drawtext, geq masks): text behind a subject and polygon tweens per
  beat are impractical in filter graphs.
- **Hybrid render** (graphics as alpha overlays composited in ffmpeg): no visible gain in the blind test,
  twice the moving parts.
- **Effects in both HyperFrames and Remotion:** double work and tests for nothing visible.
- **GSAP timelines in effects:** works, but couples Eidetic to an amendable proprietary licence and showed
  frame differences between renders.
- **A plugin system (manifests, user and project effect folders, content hashes):** no second source of
  effects exists yet, and project-local JS is an unreviewed code path into the renderer. Revisit when the
  owner wants agent-written effects (goals-v1.0.md, open question).

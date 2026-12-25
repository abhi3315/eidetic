# The director playbook

Conventions for an AI agent directing reel edits through the `eidetic mcp`
tools (goals-v0.8.md phase 2). Drop this file into the agent's context —
a project `CLAUDE.md`/`AGENTS.md` that says "follow docs/director-playbook.md
when cutting reels" is enough.

An agent with tools still needs taste. These rules are what separates a
correct render from a postable one; they were learned cutting real reels,
not invented.

## The loop

1. **Scout before you cut.** `library_stats` for scale, `search_library`
   with 2–3 phrasings of the user's idea, `list_persons` if people are
   named. With music: `beats` on the track first — BPM, duration, and the
   high-energy sections decide everything else. `create_reel` starts the
   music where its first long drop lands about a third of the way in
   (`audio_start` in the cut list; pass `audio_start: 0` for the top, or
   your own seconds when the user wants a particular part of the song).
   **Two clocks:** `beats` reports *track* time, the cut list and the
   project's grid *reel* time; reel time = track time − `audio_start`, so a
   drop `beats` puts at 26 s sits at 9.3 s in a reel whose music starts at
   16.7 s. Check
   `provenance.downbeats`: `inferred` means the bar lines came from the
   Beat This model and the planner cuts on them; `heuristic-every-4th-beat`
   means they are a guess, so don't tell the user a cut is "on the one".
2. **`create_reel`** plans and saves a project file without rendering.
   For a reel with a shape (open wide, action on the drop, close on
   faces), plan from a recipe instead of one prompt: pick one from
   `recipes/` or write one, check it with `validate_recipe`, and pass it
   as `recipe` (with `params`). Each part of the music then searches its
   own queries; audit and edit the cut exactly as below. A recipe may say
   its `orientation` (portrait or landscape; `validate_recipe` reports
   it): leave `portrait` out and the reel follows it. A `portrait` that
   differs from it wins, and the notes say so.
   Iteration on the cut list is free; renders are not. Don't render yet.
3. **Audit every slot** in the returned cut list:
   - A slot scoring far below its neighbours is filler the planner
     couldn't avoid — `search_library` for alternatives and `swap` it.
     A score of 0 is not filler: it marks a clip placed by hand (an exact
     swap, below). Pin it, don't swap it out as weak.
   - The same asset (or near-identical shots of the same scene) twice in a
     row reads as a stutter — swap one for variety.
   - Check `faces_in` on hero shots when the reel is about a person: the
     right person, not just any face.
4. **`edit_reel`** with a batch of ops. Slot numbers refer to the cut list
   you were just shown; the whole batch resolves against it, so combine
   freely (swap 3 + drop 5 + retime 2 in one call). That includes
   `reorder`: with 4 slots, dropping 2 and reordering is
   `drop 2` + `order [4, 1, 3]`, never the post-drop numbers. Ops apply
   in a fixed order whatever order you list them: pin/unpin → retime →
   transition → swap → rotate → drop → reorder. Effect ops (see "Titles
   and other effects" below) use the same slot numbers, and their ranges
   follow the drops and the reorder. A bad op fails the whole call and
   nothing is saved.
   - **Sideways or upside-down content.** Phones filming with orientation
     lock on record clips whose metadata says upright while the picture
     lies on its side (sky on the left or right edge), and a phone held
     the wrong way up records one upside down (sky at the bottom).
     Metadata cannot show this; a preview sheet or the human can. Fix it
     with `rotate` (`degrees` 90 clockwise, -90 counter-clockwise, 180 for
     upside down) rather than swapping a good shot
     away; rotate after a swap in the same batch turns the new shot, and
     a later swap to other footage resets the turn (a slip keeps it). The
     planner already turns clips whose content clearly looks sideways or
     upside down (`sideways.applied: true` in the cut list, `turn` 180 for
     upside down) and flags the doubtful
     ones (`applied: false`): look at those before turning them, and
     check an auto-turned clip too — detection is a zero-shot guess that
     misses some sideways clips and, rarely, picks the wrong way.
   - **Exact swaps and slips.** When the human names a clip and a moment
     ("IMG_2201 from 12 seconds"), don't search for it: an exact swap,
     `{"op":"swap","slot":4,"asset":"IMG_2201","start":12.5}`, puts that
     clip in the slot from that in-point. `asset` is an asset id, a hash
     prefix of 8+ hex digits, a storage path or an original filename (any
     case, extension optional); each slot's `filename`, `asset` and
     `start` in the cut list are what to give back. `start` is seconds, 0
     when left out, and photos take none. `start` alone,
     `{"op":"swap","slot":4,"start":3.5}`, is a slip: the slot's own clip
     from a new in-point, its turn, framing and score unchanged. Both keep
     the slot's length and are refused, with the numbers, when it does not
     fit (the refusal names the latest in-point). A name several assets
     share takes the one inside the scope; otherwise the refusal lists
     each candidate by id, date, place and length, so ask the human which
     one. The pick is placed as asked: it is not checked for repeats, may
     come from outside the scope and may be a shot the owner's screen
     flagged (the notes say all three), it scores 0,
     and it is stood upright and framed like a planned shot.
   - **Lengths hold.** A query swap only brings in a clip long enough to
     fill the slot, and is refused (naming the slot's length) when every
     match is shorter: retime the slot or try another query. A `retime` of
     a video slot past the end of its clip is refused with the clip's
     length and the longest retime that fits; when less than 0.3 s is
     left past the in-point, slip the slot earlier or swap in a longer
     clip. A plan never places a clip shorter than its slot, and its notes
     count the ones it left out.
   - A transition belongs to its shot and moves with it on reorder. To
     put a joint into a position the reorder *creates*, use two calls:
     `reorder [3, 1, 2]`, then `transition` slot 2 against the cut list
     that call returned.
   - **Look, if you are allowed to.** When the tool list includes
     `preview_sheet`, the operator started the server with
     `eidetic mcp --allow-previews` and agreed to show you real frames.
     Call it after each round of edits: one JPEG with a tile per slot
     (a video slot's midpoint frame, or the photo), framed and rotated
     the way the render will, labelled `#n`, duration and incoming
     transition. Catch what scores can't: three files of the same
     posing scene, a clip whose content is sideways, a "rapids" match
     that is really a stream. Sheets hold 24 slots; page with `first`.
     It reads only — no file is written, the project is untouched.
     Without the opt-in the tool is absent, and calling it anyway is
     refused: never ask for a workaround (a shell, raw ffmpeg), ask the
     human to look instead.
5. **`render` with `preview: true`** and show the human. Pixels are the
   human's call — never claim a reel "looks good" on a sheet's
   evidence alone; it shows single frames, not motion or music.
   The preview's extension is replaced, not appended to: output
   `reel.mp4` previews to `reel.preview.mp4` (the `output` the tool
   returns); it never replaces the full-res reel or changes the project.
   Leave `engine` out (auto): it renders a project with effects on the
   effects engine and everything else with ffmpeg (`rendered_with` in the
   result says which). `engine: "ffmpeg"` is refused for a project with
   effects; if the effects engine is missing, the error names
   `eidetic engine install` — ask the human to run it, don't drop the
   effects to get a render through.
6. Apply follow-ups to the same project; render full-res once, at the end.
7. Offer **`export_otio`** when the user wants polish beyond the tools
   (speed-ramps, grading, captions): the cut opens in Kdenlive 25.04+ /
   Resolve 18.5+ with every clip live. Effects are not drawn in it; the
   timeline's metadata lists them so the editor can rebuild them (a
   shape-split's slots come through as plain cuts).

## Titles and other effects

Effects sit on their own track over a run of slots. `list_effects` names
them (today: `title`, `shape-split`, `text-behind-subject`,
`subject-pop`, `punch-in` and `freeze-title`) with their kind, limits and a
`params_schema`; read it before the first `add_effect`. An **overlay**
(`title`, `text-behind-subject`, `subject-pop`, `punch-in`,
`freeze-title`) draws over
its slots or inside their panels, and they play and join as usual. A
**covering** effect (`shape-split`) composes its slots itself.

- **Add one** with
  `{"op": "add_effect", "effect": "title", "first": 1, "last": 2,
  "params": {"text": "Kashmir", "subtitle": "Winter 2026", "position":
  "top"}}`. `first`/`last` are slot numbers from the same cut list as
  every other op. Re-word it with `set_effect_params` (the whole params
  object; effect numbers are the `n` of the cut list's `effects`), drop it
  with `remove_effect`.
- **At most one effect per slot.** Two titles need two separate runs of
  slots.
- **Title timing.** A title spans 1.5–12 s of slots. Its words rise in
  over about half a second, the subtitle a beat later, and everything
  leaves upward in the last quarter second of the range, so give it at
  least two short beat slots or one long one, and end it where the music
  turns. Opening titles belong on slot 1 (or 1–2). A closing title over the
  last slots does not fade with the picture: it stays at full strength and
  leaves upward on its own in its last quarter second, over the video's
  tail fade when there is music (without music there is no fade).
- **Keep it short.** Up to 40 characters each for text and subtitle; Latin,
  Greek and Cyrillic letters, digits and punctuation (the bundled font has
  no Devanagari, CJK or emoji, and those are refused rather than drawn in
  some other font). It stays inside the safe zone that platform buttons
  and captions leave free, so it is legible on a phone.
- **Edits move it with its slots.** Swap, retime, transition, pin and
  rotate leave it on its slots. A drop shrinks its range; dropping all of
  its slots removes it, and the result's `notes` say so — tell the human.
  A reorder can shuffle slots inside the range or move the whole range,
  but one that would split it, or move another slot into it, is refused
  naming the effect: reorder around it, or remove it first. An edit that
  would leave it under 1.5 s (a retime or a drop) is refused too.
- **Render** with `engine` left out; the effects engine draws effects and
  needs `eidetic engine install` once.

### Shape-split

Each slot of the range after its first opens as a geometric panel over
the ones already showing, at its own reel start, so on the beat the
planner put it on: a wedge fanning from a diagonal, slanted slices, a
shatter of triangles from the centre, an iris. A white stroke draws along
each new split. It is the drop treatment.

- **When.** On a drop, or any run of 3–10 short beat spans (0.25–3 s
  each, at most 10 s in all) holding *distinct* shots: every panel stays
  visible under the later ones, so near-duplicates read as a stutter.
  Check `similar_to` on the range first and swap repeats out.
- **Add it** with `{"op": "add_effect", "effect": "shape-split", "first":
  4, "last": 8, "params": {}}`: slot 4 fills the frame, slots 5–8 open
  over it.
- **Inner transitions must be cuts.** The shapes are the joints. An
  `add_effect` over a range with a crossfade inside, or a later
  `transition` op inside it, is refused naming the slot; the transition
  into the first slot and out of the last are free. A reorder that moves
  a non-cut transition inside the range is refused the same way.
- **Shapes are optional.** Leave `shapes` out and they are picked from the
  seed: a wedge, slices, a shatter, an iris last on 4+ slots. To choose,
  give one per slot after the first (`["wedge", "slice", "slice",
  "iris"]`). Set `stroke: false` for no strokes, `stroke_colour` for
  another colour. A drop inside the range that leaves the list the wrong
  length resets it to the seed's pick, and the edit's `notes` say so.
- **Faces are placed for you.** Slices and shatters turn or mirror so a
  slot's face stays inside its own shape; the iris opens around the face.
  When no arrangement can hold every face (two faces on the same side for
  two slices), the render's `notes` name the slot: swap one of them or
  reorder inside the range. Only video slots with a detected face are
  placed, by where the face sits across the frame (its height is
  assumed); photos and clips turned a quarter keep the default shapes and
  never get a note, so check those on a preview.
- **Slot order is beat order.** Each slot's footage keeps playing until
  later shapes have opened over it in full (the last ones until the range
  ends); footage that runs out holds its last frame.
- **It needs the effects engine** (`eidetic engine install`). Never remove
  it just to make the ffmpeg engine render: ask the human to install the
  engine instead.

### Text behind the subject

One word or a short place name in big heavy capitals, set behind the
person: the letters rise into the band above the head and the head covers
their lower part. It is the hero-shot treatment, for one person against
open sky, water or a plain wall, the moment the reel says where it is.

- **When.** One slot of 1.5–6 s holding one person, head and shoulders,
  with room above the head and a calm background where the letters go.
  Crowds, clubs, foliage and busy streets behind the head are refused as
  busy; a face filling the frame is refused as too close to the top; a
  shot where the head bobs a lot is refused as moving. Prefer a slot the
  music lingers on, not a quick beat cut.
- **Add it** with `{"op": "add_effect", "effect": "text-behind-subject",
  "first": 5, "last": 5, "params": {"text": "Ladakh", "kicker": "July
  2026"}}`. `text` is 1–16 characters (shown upper-cased), `kicker` an
  optional small line above it (up to 30), `colour` a `#rrggbb` (white by
  default). Short words land best: a long one is set smaller to fit.
- **It needs cover framing.** Plan the reel with `frame: "cover"` (auto
  covers only clips with face data, and pads everything on a landscape
  reel); a pad- or blur-framed slot or a scenic photo is refused naming
  the cause.
- **The edit checks the shot.** `add_effect` and `set_effect_params`,
  and a `swap`, `retime` or `rotate` of its slot, matte a few frames of
  the slot (the first time, the person-matte model downloads, ~176 MB)
  and refuse with what was measured and the limit; then swap the slot for
  a cleaner shot of the same person, or pick another slot. The render
  checks every frame, and a frame without room fails the render naming
  the slot.
- **It needs the effects engine** (`eidetic engine install`), like every
  effect.

### Subject pop

The person stays exactly as filmed while the background behind them
blurs, turns grey or dims. The shot opens as filmed and the background
drops away about a fifth of a second in, over 0.4 s, then stays treated to
the slot's end. It is for one person against a busy or distracting
background: a portrait, a hero shot, someone in a crowd or a street you
want the eye to leave.

- **When.** One slot of 1–8 s holding one person who is clearly in the
  frame but does not fill it. A shot where the matte finds almost no one
  (a dark club, a tiny figure) is refused as having no person; a face
  filling the frame is refused because there is no background left to
  treat. Unlike text-behind-subject, a busy background is the point, not a
  refusal.
- **Add it** with `{"op": "add_effect", "effect": "subject-pop", "first":
  5, "last": 5, "params": {"background": "mono", "amount": 0.8}}`.
  `background` is `blur` (default), `mono` or `dim`; `amount` runs 0–1
  (default 0.6). At 0 the treatment is light but visible (a soft 4 px blur
  at 1080 px on the short side, half the colour left, 80% of the light
  kept); at 1 it is strongest (a 36 px blur, fully grey, 30% of the light
  kept).
- **It needs cover framing**, as text-behind-subject does: a pad- or
  blur-framed slot or a scenic photo is refused naming the cause (their
  fill is already a treated background).
- **The edit checks the shot.** `add_effect` and `set_effect_params`, and
  a `swap`, `retime` or `rotate` of its slot, matte a few frames (the same
  ~176 MB model download the first time) and refuse naming the frame's
  time, the person's measured share of the frame and the limit. The render
  mattes every frame and fails naming the slot.
- **Watch the edges.** The background is treated with the person still in
  it, so where the matte is soft (hair, a raised hand in motion) a faint
  halo of the treated person can show around the cutout, most with a
  strong blur. Check a preview; lower `amount` or pick `mono`/`dim` if it
  shows.
- **It needs the effects engine** (`eidetic engine install`), like every
  effect.
- **Recipes can place it**, on its own or as a fallback opener (postcard
  tries a text-behind-subject first and a blur subject-pop when no shot
  takes the text): see [Recipes that place
  effects](#recipes-that-place-effects).

### Punch-in

The footage zooms in on the music's beats between the cuts: the beat
edit that makes a long shot move with the track. The cut is already the
slot's accent, so hits land on the beats after it.

- **When.** Calm or closing sections, and shots that last longer than a
  couple of beats, where nothing else moves with the music. Not on every
  slot, and not on a drop that already cuts on every beat: there it only
  adds noise. Up to 16 slots, 30 s in all.
- **Add it** with `{"op": "add_effect", "effect": "punch-in", "first": 6,
  "last": 9, "params": {"style": "pulse", "scale": 1.12, "every": 2}}`.
  `style` is `pulse` (default: each hit zooms in over 0.06 s and eases back
  out by 60% of the way to the next hit) or `punch` (hits alternate: snap
  in over 0.08 s and hold, snap back out and hold). `scale` runs 1.04 (a
  nudge) to 1.30 (a hard punch that crops the edges), default 1.12.
  `every` is 1, 2 (default) or 4: a hit on every beat, every other beat,
  or once a bar.
- **Hits count from each slot's cut.** Never on the cut itself and never
  in a slot's last 0.15 s, so a planned slot of four beats gets 3, 1 and
  0 hits with `every` 1, 2 and 4: `every: 4` needs slots longer than a
  bar. A slot of the range without a hit just plays as filmed (the
  render's notes say which), but a range with no hit at all is refused
  naming each slot's beats; use `every` 1 or 2, or longer slots.
- **It zooms about the face.** A video slot with face data zooms about
  the face; others (and photos, which keep their own slow push) about the
  frame's centre. The picture always covers the frame: no edge shows.
- **It needs music.** The hits come from the reel's beat grid, so a reel
  planned without music (or on a track with no steady beat) refuses it.
- **Edits move the hits.** Nothing about them is stored: a retime or a
  drop moves the slots after it against the beats, a reorder puts slots on
  other beats, and the next render follows. A swap keeps its slot's length
  and so its hits (it never brings in a clip shorter than the slot). An
  edit that would
  leave the range with no hit is refused.
- **Joints are untouched.** Transitions into, out of and inside the range
  play as without it; a `punch` that ends a slot zoomed in stays zoomed
  through a crossfade out of it.

### Freeze-title

The ending: the last shot freezes on one frame, a white flash marks the
freeze, and the title rises in behind the person matted from that frame,
with an optional subtitle fading in at the bottom. Nothing leaves; the reel
ends on it.

- **Only on the reel's last slot.** Any slot after it would cut away from a
  held ending, so `add_effect` on another slot is refused (`slot 4 is not
  the reel's last (12 slots); a freeze-title ends the reel: put it on slot
  12 or drop the slots after it`), and so is a reorder that moves its slot
  off the end. Dropping slots before or after it is fine: it ends up last
  again.
- **When.** A closing shot of one person, head and shoulders, with room
  above the head and a calm band behind it (sky, water, a wall), at least
  `hold` seconds long after the transition into it. Only the freeze frame
  needs to pass: what happens before it does not matter, so a shot that
  settles at its end works.
- **Add it** with `{"op": "add_effect", "effect": "freeze-title", "first":
  12, "last": 12, "params": {"text": "Goa", "subtitle": "March 2026",
  "hold": 1.5}}` on a 12-slot reel. `text` is 1–24 characters and
  `subtitle` up to 30, both shown upper-case on one line each, sized from
  their length and the frame's width, so a long title is set smaller
  rather than wrapped. `colour` (white) is the title's, `accent` (`#ffd166`)
  the subtitle's. `hold` (1–3 s, default 1.5) is how long the freeze lasts:
  the freeze frame is `hold` before the slot's end.
- **The hold must fit after the joint.** The freeze cannot start inside the
  transition into its slot: a 1.5 s hold in a 2 s slot entered by a 0.8 s
  crossfade is refused (`a hold of 1.50 s does not fit slot 12, which shows
  1.20 s after the 0.80 s transition into it`). Make the joint a cut or a
  flash, shorten `hold`, or lengthen the slot.
- **The edit checks the freeze frame**, as text-behind-subject checks its
  frames, on that one frame: no person, head too close to the top, busy
  band. `add_effect`, `set_effect_params`, and a `swap`, `retime` or
  `rotate` of its slot check it again (a retime moves the freeze frame);
  the render checks it too and fails naming the slot.
- **It needs cover framing and the effects engine**, as text-behind-subject
  does.
- **Recipes can place it** in the closing section: see [Recipes that place
  effects](#recipes-that-place-effects). It lands only when the reel's last
  slot is in that section and passes; there is no fallback slot.

### Flash cuts

A `flash` transition is a hard cut under a white layer that peaks on the
cut and fades out over the incoming shot: the punctuation for a beat drop
or a reveal. `{"op": "transition", "slot": 5, "style": "flash"}` gives the
default (0.6 strength over 0.3 s); `flash:FADE` and `flash:FADE:STRENGTH`
set fade 0.1–0.6 s and strength 0.1–1.0 (`flash:0.25:1` is a full white
pop). It needs no overlap media, so it counts as a cut wherever an effect
asks for one (inside a shape-split, into a freeze-title), and both engines
draw it, so a reel of plain flash cuts still renders with ffmpeg. Use it
sparingly: on every cut it flickers.
- **Recipes can place it**: see [Recipes that place
  effects](#recipes-that-place-effects).

### Recipes that place effects

A recipe section can ask for a shape-split, a text-behind-subject, a
punch-in, a subject-pop or a freeze-title (`"effect"`, format 2:
[docs/recipes](recipes/README.md#format-version-2-effects)), or list up to
three of them as alternatives, tried in order until one places.
`create_reel` then places each where the footage fits it. The starter
`recipes/postcard.json` puts the shot's place name behind a person in the
opening (or, when no opening shot takes the text, blurs the background
behind the first shot whose person passes the check), a shape-split on the
drop, and punch-ins on the calm and closing parts, which zoom on the beats
(the closing on every beat, since its slots are often two beats long). A
punch-in goes on every stretch of its section, so a calm part on each side
of a drop gets one each.

- **When to pick postcard.** A portrait reel of a trip, with a person
  against open sky early on, music that has a drop, and the effects engine
  installed. Without music there is no drop and no beat to zoom on, so only
  the opener can land.
  Postcard is a portrait recipe, so `create_reel` plans it at 1080x1920
  without `portrait`. Portrait recipes are where the person-matte effects
  fit: auto framing gives faces a cover crop there. On a landscape reel
  (`portrait: false`, noted as overriding the recipe) auto pads every slot,
  so neither text nor subject-pop lands without `frame: "cover"`. Under
  portrait auto, a video without face data is blur-framed, so it is not a
  candidate either.
- **Read the notes.** Each project in `create_reel`'s result has `notes`
  with one line per section that asks for effects, saying where its effect
  went (`drop: shape-split placed on slots 9-13 (4.6 s)`) or why not. A
  section with alternatives gives each tried one in turn: `opening:
  text-behind-subject not placed: slot 1 (Goa): the band above the head is
  busy …; subject-pop (blur) placed on slot 1` means the text failed and
  the subject-pop is the opener. When `portrait` overrode the recipe's
  orientation, they open with an `orientation:` line; leave `portrait` out
  to follow the recipe. Tell the human what landed and what did not. What
  to do about each:
  - **No engine** (`… not installed …; run eidetic engine install`): the
    reel was cut without effects. Ask the human to run `eidetic engine
    install` and plan again, or add the effects by hand once it is in.
  - **The ffmpeg engine was asked for**: plan with engine auto (the CLI's
    default) to get effects.
  - **A joint the effects engine cannot draw** (`the 2.00 s joint into
    slot 5 outlasts its 1.50 s …`): no effect was placed anywhere in the
    reel. Shorten that joint (`transition`) or `retime` the slot
    longer, then `add_effect` by hand, or plan again with a shorter recipe
    `transition`.
  - **Too few short slots in a row** or **every run repeats a shot**: the
    drop's beat cuts were too long, or the library repeated itself there.
    `retime` or `swap` slots of the drop, then `add_effect` the
    shape-split by hand.
  - **No shot in this section has a place name**: the opening's shots carry
    no GPS. `add_effect` the text-behind-subject by hand with typed
    `text`.
  - **A checked shot's refusal** (`slot 3 (Sơn Trà): head too close to the
    top at 1.60 s: …`): the plan checks every frame the render will, so the
    note names the frame, with the same measure and limit as `add_effect`'s.
    `swap` that slot for a cleaner shot of the person and `add_effect`
    again, or leave it. A subject-pop's refusals are `no person at 0.40 s`
    (the matte found almost no one) and `the person fills the frame at
    …` (no background left to treat): swap in a shot with one person at
    a middle distance.
  - **Not tried** (too short, not cover-framed, a place name over 16
    characters): `retime` the slot, plan without `portrait: false` or
    with `frame: "cover"`, or type a shorter `text` by hand.
  - **The person-matte model could not be loaded**: the download failed.
    Check the network; the next plan or `add_effect` fetches it again.
  - **ffmpeg was not found**: no shot could be checked. Ask the human to
    install ffmpeg (or set `EIDETIC_FFMPEG_PATH`), then plan again.
  - **A freeze-title whose section does not hold the last slot** (`a
    freeze-title ends the reel, and the last slot (slot 24) is not in this
    section`): ask for it in the closing section. When the closing section
    does hold the last slot, the reasons are a text-behind-subject's, on the
    freeze frame alone (`slot 24 (Goa): no person at 1.50 s`), or the slot
    is too short for `hold` after the crossfade into it: `retime` it
    longer, or `add_effect` by hand with a shorter `hold`.
  - **No music** (a punch-in's `… this reel has no beat grid …`): plan
    again with a track that has a steady beat.
  - **No slot gets a hit** (a punch-in's stretch, with each slot's count
    of beats): its slots are too short for `every`. `retime` them longer,
    or `add_effect` the punch-in by hand with `every: 1`.
- **A placed punch-in is rechecked by every edit.** A recipe can put one
  on a single slot with one hit; a later `retime` or `swap` that leaves
  its range with no hit is refused. Remove the effect first
  (`remove_effect`), or retime the slot longer instead.
- **A placed freeze-title was checked on its freeze frame**, the one frame
  the render freezes on and checks again, so it costs one matte.
- **A placed text or subject-pop was checked on every frame**, framed and
  sized as the full-size render, so that render of the planned project
  accepts it. Each checked shot costs about a third of a second per frame
  on a CPU (a 2 s shot is about 20 s, an 8 s subject-pop shot about 80 s;
  at most 3 shots per alternative, per variation), so a plan with either
  can take minutes. A subject-pop tried after a text on the same shots
  reuses the frames the text's check matted.
- **An edited text can still fail the render.** An edit's check samples 5
  frames, a look or transition change is not re-checked, and a preview
  checks at half size. The project is saved before the render, so on a
  refusal `edit_reel` with `{"op": "remove_effect", "effect": N}` (CLI:
  `eidetic reel edit <project> --remove-effect N`), or `swap` its slot,
  and render again.

## Scope a reel to a trip or a year

When the user asks for "Goa last March" or "our 2025", don't hope the
prompt finds it: scope the plan. `create_reel` takes `after` and `before`
(YYYY-MM-DD) and `place` (part of a place, state or country name); on the
CLI they are `eidetic reel --after … --before … --place …`, the same flags
and meaning as `eidetic search`.

- A year: `after: "2025-01-01"`, `before: "2026-01-01"`. `before` is
  exclusive, so the window is every day up to the 31st.
- A trip: its first day, the day after its last, and its place:
  `after: "2025-03-01"`, `before: "2025-03-15"`, `place: "Goa"`. Scout the
  dates first with `search_library` and the same three parameters.
- `place` limits what the searches find. A recipe's `params.place` (CLI
  `--param place=`), for a recipe that declares one, only fills the
  recipe's text; pass both for such a recipe.

Every search the plan makes uses the scope: the prompt's, each recipe
section's (together with its own `kind` and `person`), the narration's. The
project saves it; the cut list returns it as `scope` (the CLI prints a
`Scope:` line under the cut list's title). A query `swap` searches within
it, so it can't bring in a shot from another year; an exact swap places the
clip it names even outside the scope, and the edit's notes say so. No op
changes it: to widen or move the window, plan a new reel.

A scope nothing in the library falls inside is refused naming it, before
any model loads. A scope with too few shots plans like a small library
does: shots repeat (`similar_to`), the reel can come out shorter, and the
error for a swap or plan that finds nothing names the scope. Those repeats
show in the cut list, not in `notes`, so check `similar_to` and tell the
human the scope is thin rather than the library.

Two things the dates can't do. An undated asset counts by the day it was
imported, so a scope around the import day takes in every undated shot.
Photo times are camera-local and video times UTC
([#99](https://github.com/abhi3315/eidetic/issues/99)), so a day boundary
can be a few hours off: give a trip a day of margin on each side when its
edges matter.

## Editing conventions

- **One look for the whole reel.** Phone clips rarely match; `look` grades
  every shot the same way (`warm` for sunsets and skin, `cool` for water
  and snow, `vivid` for colour, `film` for a softer feel, `mono` for
  black and white). Choose it once, on the preview sheet, which shows it.

- **Hook first.** The opening slot decides whether anyone watches slot
  two. Lead with a strong, legible shot — a face, an action, a vista; not
  a establishing shot that "builds up".
- **Never end weak.** The last slot is the aftertaste. If the planner's
  tail slot has the lowest score in the list, swap or drop it (unless its
  score is 0: the human placed it by hand). Ending on
  the second-best shot of the reel is a classic move.
- **Save the hero for the drop.** The planner already puts the best hit on
  the first beat of each high-energy section (with inferred downbeats, the
  first bar line of it — a pickup before the bar is skipped) — respect
  that when swapping:
  don't move the weakest shot onto a drop, and pin the drop slot once
  you're happy with it.
- **Cut density follows energy.** Verses/calm sections hold shots ~4
  beats, choruses ~2 (the planner does this; with inferred downbeats it is
  one bar and half a bar, whatever the meter). If you retime, keep that
  shape: long holds in loud sections feel dead, fast cuts in quiet ones
  feel nervous.
- **Transitions are punctuation, not decoration.** Hard cuts on beats are
  the default and correct. Crossfade only where the *music* changes
  (section boundaries — the planner marks these). Whip/slide are for
  deliberate energy, at most once or twice per reel. Dip-to-black
  mid-reel reads as "the end"; don't — the render already fades the tail.
- **Shot diversity beats score order.** Ten best-scoring hits of the same
  sunset make a worse reel than six sunsets, two faces and two wides. The
  planner already holds back near-duplicates (other files of a scene it
  has placed) until nothing else is left, and query swaps skip them the
  same way (an exact swap or a slip is placed as asked, and the notes say
  when it repeats a slot). A non-empty `similar_to` means the library ran out of distinct
  shots for that prompt: swap with a more specific query ("kids running on
  the beach", not "beach" again) or drop the repeat.
- **Motion belongs in the loud parts.** High-energy spans prefer videos
  with measured motion over equally relevant stills. `motion` is
  relative: compare slots within one cut list, don't read 0.05 as "slow".
- **Respect the frame.** A landscape shot in a portrait reel that is not
  cover-cropped on a face renders letterboxed, as a strip over a blurred
  copy of itself (or between black bars under `pad`); a portrait shot in a
  landscape reel renders pillarboxed. The planner prefers shots that fill
  the frame: such a shot is taken only once its section's pool (the
  prompt's hits, for a prompt reel) has no other unused shot that fills
  it, apart from shots whose orientation is in doubt, received footage,
  clipped frames and shots the owner's screen flagged as junk or scored
  low, which come after it, as do repeats. Whatever is left is
  marked in the cut list (`[landscape
  shot letterboxed over a blurred fill]`, `fills_frame: false`) and
  counted in one plan note: the queries
  found nothing better, so swap with a query that names a portrait
  subject, or accept the strip. Under `cover` only faceless photos in music
  and recipe reels (`photo_scenic`, always blur-filled) can still
  letterbox. A swap is not checked: if one brings in a wide landscape, the
  mark says so, and the blurred backdrop is correct, not a bug. Voiceover
  plans do not apply the preference either; there the mark only reports
  framing.
- **The owner's own footage first.** Every slot's `origin` says whose
  footage it is: `camera` (a camera make, or a camera filename at 1080p
  or more), `received` (a WhatsApp or Telegram forward, a download, an app
  export) or `unknown`, with `origin_evidence` naming the fact that
  decided it ([footage-source.md](footage-source.md)). The planner takes
  a received shot only after every unused camera or unknown one (within a
  recipe section's own pool first), and a frame mostly near black or blown
  out (`exposure: dark`/`blown`) after every other shot apart from
  screened-down ones; repeats still come last. A plan note counts the slots that got one anyway. If the
  human has a camera alternative, swap the slot with a query for it;
  swaps defer neither (they only mark what they bring in), so a swap can
  also bring a forward in on purpose. A night shot with lights in it (a city, stars)
  is not `dark`.
- **The owner's screen is theirs to override.** When the owner has run
  `eidetic screen` ([screen.md](screen.md)), a slot or search hit the
  local model looked at carries `screen: {score, flags}`. Junk flags
  (`screenshot`, `document`, `receipt`, `app-screen`, `qr-code`) are named;
  every private one shows only as `private`, and the model's reason never
  reaches you. Plans never place a private-flagged shot and place a junk
  one or one scored 3 or less only after every other unused shot, clipped
  and received ones included; a plan note counts the slots that got one.
  Query swaps never bring a private shot in. An exact swap places what it
  names and its note says the slot is flagged: name a private-flagged
  asset only when the human asks for it by name. `preview_sheet` refuses
  a page with a private-flagged slot; page past it with `first`. No tool
  clears a mark: when the human says one is wrong, tell them to run
  `eidetic screen --clear <ref>` on their machine, after which the asset
  reads as never screened.
- **Pin what the human approves.** When the user says "keep that shot",
  `pin` it immediately — later swaps and drops will refuse to touch it.

## What the tools will and won't tell you

- Scores are cosine similarities (~0.05–0.4 range in practice); compare
  *within* a result list, never across queries.
- The sharpness gate already dropped clearly-blurry candidates; a slot
  that made it in is at worst soft. Without `preview_sheet` you cannot see
  pixels — only the human can. Preview early.
- Cut lists carry quality signals per slot, explained in their `signals`
  field. `motion` (videos only) is frame-differencing between the matched
  frame and one 0.2 s later: it sees camera pans as well as subject action,
  and `null` means never measured, not still. `similar_to` flags the same
  footage twice (one photo, or one video moment) and near-duplicate stored
  SigLIP embeddings of the same model, per moment — two different scenes
  of one long video are not repeats. `null` means it could not check.
  `fills_frame: false` means the slot renders letterboxed or pillarboxed
  (see "Respect the frame"; only orientation counts, so a 4:3 shot in a
  16:9 reel is `true`); `null` means its size is unknown. `origin` is
  `camera`, `received` or `unknown` (`null` for a slot planned before the
  check existed), and `exposure` appears only on a slot whose planned or
  query-swapped-in frame was clipped: it is absent on voiceover slots,
  exact swaps and slips, and in plans with `min_sharpness` 0, which do not
  measure it. `screen` appears only on a slot the owner's local screen has
  looked at, unless the owner cleared that verdict (see "The owner's
  screen is theirs to override").
  Voiceover shots get the same treatment per narration span, but only
  among that span's relevant hits (the usual weak-tail floor): a repeat
  of the right scene beats a fresh but unrelated shot; a span no relevant
  hit is long enough for is held by the shot before it, or starts the
  next span's shot early, so later shots stay on their words. `--variations`
  keep their rotated shot order. Query swaps try, in order: a new asset that
  repeats nothing, another scene of a video already in the reel, then a
  new file of a scene already placed, each long enough for the slot. A
  retime moves a video slot's
  midpoint, so `motion` and `similar_to` are re-read for the new moment.
  `width`/`height`/`rotation_cw` are file metadata: `may_render_sideways`
  warns about a rotation the render will skip, but rotation 0 proves
  nothing about the pixels — a phone with orientation lock records
  sideways footage at 0. Only `preview_sheet` (or the human) can see that.
- `transcript` is recall fuel (what was said, when) — quote it when
  choosing voiceover shots, never burn it in as subtitles.
- Renders are deterministic from the project file: same file, same reel.
  The project JSON is the ground truth; read it if in doubt.
- Every render with music is normalised to -14 LUFS integrated with the
  true peak at most -1.5 dBTP (under -1 dBTP after AAC), whatever level
  the track was mastered at, so a reel plays as loud as what sits next to
  it on a phone and loud masters don't clip. There is no gain control: don't promise
  "louder" or "quieter", and don't weigh a track's mastered level when
  choosing it. A near-silent span (below -50 LUFS) is left as it is.

## Cost discipline

Tool results are compact by design; keep the conversation the same way.
Don't re-run `search_library` with the same query to "check"; don't call
`render` full-res to inspect a cut you can preview at half size; don't
regenerate with `create_reel` when `edit_reel` can fix the slot — a
regeneration throws away every pinned decision the human already made.

# Reel recipes

A recipe is one JSON file that says what a reel should feel like, never which
clips it uses. It names the parts of a reel — the opening, the calm stretches,
the music's drops, the closing — and gives each part its own search queries and
preferences. Eidetic plans an ordinary cut list from it against whatever library
and track you give it, so the same recipe works on your trip, your friend's trip
and next year's trip. The cut list is still what renders, and every `reel edit`
op works on it as usual; the project file records the recipe it came from.

```bash
eidetic reel check-recipe recipes/trip-montage.json        # validate, no model, no library
eidetic reel --recipe recipes/trip-montage.json \
    --audio song.mp3 --portrait -o trip.mp4
eidetic reel --recipe my-recipe.json --param place=Rishikesh --audio song.mp3 -o out.mp4
```

Over MCP: `validate_recipe` checks one (inline or by path) without planning, and
`create_reel` takes `recipe` (the object or a path) plus `params` in place of
`prompt`.

The starter pack in [`recipes/`](../../recipes/): trip montage, POV ride, squad,
waterfall day, day to night, city walk, slow nature, family moments, and
postcard, which also places effects (see
[format version 2](#format-version-2-effects)). Copy one and change its queries;
that is the whole customisation story.

## The format (version 1)

```json
{
  "recipe": 1,
  "name": "Trip montage",
  "description": "What it is for and what it looks like.",
  "params": {
    "place": { "description": "where the trip went", "default": "the mountains" }
  },
  "transition": "cut",
  "sections": [
    { "role": "opening", "queries": ["a wide view of {place}"], "faces": "avoid" },
    { "role": "calm",    "queries": ["exploring {place}", "a river"], "transition": "crossfade:0.3" },
    { "role": "drop",    "queries": ["an outdoor adventure"], "kind": "video", "motion": "prefer" },
    { "role": "closing", "queries": ["friends smiling together"], "faces": "prefer" }
  ]
}
```

| Field | Meaning |
|---|---|
| `recipe` | Format version: `1`, or `2` when a section has an `effect` (see [below](#format-version-2-effects)). |
| `name` | Short name; becomes the project's prompt. |
| `description` | Optional prose. |
| `params` | Named values the templates use as `{name}`. Each has a `description` and an optional `default`; one without a default must be given (`--param name=value`, or `params` over MCP). Every declared parameter must be used. `{{` and `}}` are literal braces. |
| `transition` | Joint between shots inside a section unless the section sets its own: `cut` (default), `crossfade`, `dip`, `slide`, `whip`, optionally `:secs`, or `flash`, a hard cut under a white flash that peaks on the cut and fades out, optionally `:FADE` or `:FADE:STRENGTH` (fade 0.1-0.6 s, default 0.3; strength 0.1-1.0, default 0.6; `flash:0.25`, `flash:0.3:1`). A flash takes no overlap and both engines draw it. Joints between sections are always a short crossfade, so a flash only ever lands inside a section. |
| `look` | One colour grade over the whole reel: `natural` (default), `vivid`, `warm`, `cool`, `film`, `mono`. A `--look` (or MCP `look`) given when planning wins. |
| `orientation` | Which way up the reel is: `portrait` (1080x1920) or `landscape` (1920x1080). Optional, in any format version; absent, the reel is 1920x1080 unless the planner is given a size. A size given when planning wins (`--portrait` or `--size`, MCP `portrait`), then the recipe's `orientation`, then 1920x1080. When the size given is not the recipe's orientation (a square one counts), the plan gets one `orientation: …` note saying so. Framing follows the size actually used, so `--frame auto` (the default) on a portrait recipe follows faces with a cover crop, as `--portrait` does. The postcard starter is portrait. |
| `order` | `score` (default): shots stay where the planner put them. `time`: the reel runs in the order the shots were taken, a story from first to last. The opening shot, each drop's hero and the last shot keep their places. Every span keeps its own length, so the beat sync holds; shots trade only between spans whose lengths are within a frame of each other, so each clip's footage stays close to what it was chosen for, and only when the clip is long enough for every span it could move to. Shots of one section can land in another's spans, so pick it for stories, not for a reel whose sections must keep their own kind of shot (day-to-night, whose sections already encode the time of day, leaves it off). Photo times are camera-local, video times UTC ([#99](https://github.com/abhi3315/eidetic/issues/99)), so away from UTC photos and videos interleave a few hours off. The trip-montage and family-moments starters use it. |
| `sections` | One to four, one per role. |
| `sections[].role` | `opening` (about the first 15% of the reel), `closing` (about the last 15%), `drop` (the music's high-energy sections in between; none without music), `calm` (the rest). A role the recipe leaves out is filled by its calm section, or else its first section. |
| `sections[].queries` | One to six search templates. The section's shots are the best hits of all of them together. |
| `sections[].kind` | `any` (default), `photo` or `video`. |
| `sections[].faces` | `any` (default), `prefer` or `avoid` shots with detected faces. |
| `sections[].motion` | `any`, `prefer` or `avoid` moving footage. Drops default to `prefer`. |
| `sections[].person` | Only shots containing this named person (see `eidetic persons`); a template. |
| `sections[].transition` | This section's inside joint. |

The machine-readable schema is [`schema.json`](schema.json), generated from the
code and checked by a test so the two cannot drift.

## How a recipe is planned

1. The reel's spans come from the music (bar-quantized with Beat This, beats
   otherwise) or, without music or a stable tempo, fixed three-second shots.
2. Each span gets a role by position and energy, then the section for that role.
   Validation lists every problem a check finds by its JSON path; malformed
   JSON, an unknown field or a wrong type is reported first, on its own.
3. Each section searches its queries (with its `kind` and `person` filters) into
   its own pool, sharp shots only unless that would leave it nothing. When the
   planner was given a scope, every one of those searches also stays inside it
   (see [below](#scoping-a-recipe-to-a-trip-or-a-year)).
4. Spans are filled best-first: each drop's hero span, then the first span (the
   hook), then the last, then the rest in order. A shot's value is its rank in
   its section's pool plus the section's motion and face leanings. One diversity
   rule covers the whole reel: no moment twice, and near-duplicate scenes only
   when nothing else is left. Clipped frames (mostly near black or blown out)
   and received footage stay in the pools but are taken only after the
   section's other unused shots, before anything is borrowed from another
   pool (see [footage-source.md](../footage-source.md#planning-order)).
   Among shots equally free of every flaw the chooser defers, another moment
   of a clip already in the reel waits behind shots not used yet, and then the
   reel spreads over the days it covers: a day that has given its share (the
   spans over the days, at least two) waits behind days that have not. If one
   clip still lands in two
   slots in a row, the planner swaps one of them with a same-length shot of
   its section (any section with `"order": "time"`) when it can. A
   section whose pool runs dry borrows the best
   unused shot of any pool; the planner reports how many shots were borrowed
   (not with `"order": "time"`, which trades shots across sections on purpose).
   A video fills a span only when it has that much footage from its
   in-point; one too short for every span it was considered for is left out,
   and the plan notes count it. A span no remaining shot is long enough for
   is held by the shot before it when that shot can cover both (a photo
   always can), so cuts stay on the grid; otherwise the reel ends there, the
   shots chosen for later spans with it, and the notes say how far short it
   runs. With `"order": "time"`, the chosen shots are then put in capture order
   before any clip is cut, so each moved clip is cut for its new span.
5. Sideways detection, motion, geometry, repeat, footage-source and exposure
   annotations are added exactly as for a prompt-planned reel.

With `--variations N` (MCP `variations`), variation 1 is the recipe's own cut
and each later one rotates every section's pool so it opens and peaks on
different shots, with the joint style cycled, rendered as half-resolution
previews to pick from, as for prompt reels. Against a track with no stable
tempo (narration, or music the beat tracker cannot follow) a recipe is cut in
fixed three-second shots; voiceover mode is not used for recipes: a recipe
describes shots by role in the music, and narration has no drops or bars.

### Scoping a recipe to a trip or a year

A recipe has no date or place field. The scope comes from the planner call,
so one recipe serves every trip:

```bash
eidetic reel --recipe recipes/trip-montage.json \
    --after 2025-03-01 --before 2025-03-15 --place Goa --audio song.mp3 -o goa.mp4
# a recipe whose queries say {place}, like the one at the top of this page
eidetic reel --recipe my-trip.json --param place=Goa \
    --after 2025-03-01 --before 2025-03-15 --place Goa --audio song.mp3 -o goa.mp4
```

Over MCP, `create_reel` takes the same `after`, `before` and `place` next to
`recipe`. Each section's queries search within the scope, combined with the
section's own `kind` and `person`, so a `"person": "Maa"` closing finds Maa
only in those two weeks. With too few shots in the scope, sections borrow and
the reel shortens as on a small library. `--param place=` is something else:
it fills `{place}` in the recipe's text and filters nothing, which is why the
second example passes both. What the flags mean, what the project saves and
how query swaps keep to the scope (an exact swap may leave it) is in the
`--after`/`--before`/`--place` entry of
[What works today](../../README.md#what-works-today).

## Format version 2: effects

A section may ask for an effect, which the planner places in that section
where the footage fits it, or list up to three alternatives, of which the
first that fits is placed. A recipe with any `effect` says `"recipe": 2`; one
without stays `1` and plans exactly as before.

```json
{ "role": "opening", "queries": ["a person under open sky"], "faces": "prefer",
  "effect": [
    { "use": "text-behind-subject", "text": "{place}", "kicker": "{region}" },
    { "use": "subject-pop", "background": "blur" }
  ] },
{ "role": "drop", "queries": ["an outdoor adventure"], "kind": "video",
  "effect": { "use": "shape-split" } },
{ "role": "closing", "queries": ["friends smiling together"], "faces": "prefer",
  "effect": { "use": "punch-in", "every": 1 } }
```

| Field | Meaning |
|---|---|
| `sections[].effect` | `{"use": "shape-split"}`, optionally with that effect's params (`shapes`, `stroke`, `stroke_colour`); `{"use": "text-behind-subject", "text": …}`, optionally with `kicker` and `colour`; `{"use": "punch-in"}`, optionally with `style`, `scale` and `every`; `{"use": "subject-pop"}`, optionally with `background` (`blur`, the default, `mono` or `dim`) and `amount` (0 to 1, default 0.6); or `{"use": "freeze-title", "text": …}`, optionally with `subtitle`, `colour`, `accent` and `hold` (1 to 3 s, default 1.5), which only ever lands on the reel's last slot, so ask for it in the closing section. The params are the effect's own (MCP `list_effects` lists them; [`schema.json`](schema.json) has them under `SectionEffect`), checked the same way, and an unknown one is refused. |
| `sections[].effect` as an array | One to three of those objects: alternatives tried in the order listed. The first that places wins and the rest are not tried. Two alternatives may use the same effect only with different params (`subject-pop` blur, then `subject-pop` dim); a repeat, defaults counted as written, is refused (`sections[0].effect[2]: the same subject-pop as sections[0].effect[1]; …`). A subject-pop's check does not depend on its background or amount, so a second subject-pop listed after a first never places where the first failed; list another effect after it instead. |

`text`, `kicker` and `subtitle` are templates over the recipe's params plus
`{place}`, the place name of the shot the text lands on (the library's
`assets.place`, filled in on import from GPS). So in a recipe with effects,
`place` is reserved and cannot be declared under `params`. A param used only
in `text`, `kicker` or `subtitle` counts as used.

A reel that cuts on flashes inside its sections and ends on a freeze of its
last shot, the place name rising in behind the person:

```json
{
  "recipe": 2,
  "name": "Postcard ending",
  "transition": "flash:0.25",
  "params": { "region": { "description": "the region", "default": "Goa" } },
  "sections": [
    { "role": "opening", "queries": ["a wide beach"] },
    { "role": "drop", "queries": ["people jumping into the sea"], "kind": "video",
      "transition": "flash:0.3:1" },
    { "role": "closing", "queries": ["friends smiling together"], "faces": "prefer",
      "transition": "flash",
      "effect": { "use": "freeze-title", "text": "{place}", "subtitle": "{region} trip" } }
  ]
}
```

How each one is placed, after the cut list is planned and before anything
renders:

- **shape-split**: the first run of consecutive slots inside the section's
  first stretch (a run never crosses into another section) that meets the
  effect's limits (3 to 10 slots, each 0.25-3 s, at most 10 s in all; exactly
  one more slot than `shapes` when it is given) and in which no slot repeats
  another. The run is as long as those limits allow. The joints inside it
  become cuts, as a covering effect needs; the joint into it stays as planned.
- **punch-in**: every stretch of the section's slots, not only the first (a
  calm section often comes back around a drop), each getting one punch-in over
  its longest prefix within the effect's limits (1 to 16 slots, at most 30 s in
  all); the slots after that prefix are noted as not covered. Hits are
  counted as the render counts them, on the reel's beat
  grid: a stretch whose slots get no hit at all is skipped with the reason,
  and a slot without a hit inside a placed stretch plays as filmed. No joint
  changes. It needs music: a reel planned without a beat grid gets none. With
  `every` 2 (the default) a two-beat slot gets no hit, so a section of short
  slots (often the closing) wants `"every": 1`.
- **text-behind-subject**: the section's slots in order. When the text shows
  `{place}`, only slots whose shot has a place name are candidates. A slot
  whose filled text the effect refuses (a place name over 16 characters, say),
  that runs outside 1.5-6 s, or that is not cover-framed is skipped without a
  check. The others are checked as the render checks them: every visible
  frame (30 a second), framed as the render frames it and matted at the
  render size. The first that passes gets the effect. At most 3 shots are
  checked. Each check costs about a third of a second per frame on a CPU: a
  2 s shot is about 20 s, a 6 s shot about a minute, so one text can add up
  to 3 minutes per variation (much less on CUDA).
- **subject-pop**: the section's slots in order. A slot that runs outside
  1-8 s or that is not cover-framed is skipped without a check. The others
  are checked as the render checks them: every visible frame must hold a
  person covering 2% to 85% of it. The first that passes gets the effect. At
  most 3 shots are checked per alternative; an 8 s shot is 240 frames, about
  80 s on a CPU. A shot a text-behind-subject alternative already checked is
  not matted again where those frames suffice; otherwise only the frames that
  check did not reach are matted.
- **freeze-title**: the reel's last slot only, and only when that slot is in
  this section; otherwise it is not placed, and the note says the last slot
  is not in the section (`closing: freeze-title not placed: a freeze-title
  ends the reel, and the last slot (slot 24) is not in this section`). Any
  slot after it would cut away from a held ending. The slot is skipped
  without a check when its filled text is refused (a place name over 24
  characters), it has no place name for a `{place}` text, it runs outside
  1-12 s, it is not cover-framed, or it is shorter than `hold` after the
  transition into it (the joint into the closing section is a crossfade, so a
  1.5 s hold needs a slot of at least 1.5 s plus that crossfade). Otherwise
  one frame is checked: the freeze frame, `hold` before the slot's end, judged
  as a text-behind-subject's frames are (a person, room above the head for
  the title, a calm band behind it). That is the frame the render freezes on
  and checks again, so the check costs one matte, not one per frame. There
  is no fallback slot, so a freeze-title fails more often than a
  text-behind-subject; list an alternative after it if the reel must end on
  an effect.

A section places at most one of its alternatives, and only on its own slots,
so two effects never meet on a slot. Effects are placed in three passes:
shape-splits, then punch-ins, then the person-matte effects
(text-behind-subjects, subject-pops and freeze-titles), so the frame checks see the final
joints. A section's alternatives are tried in the order it lists them, each
no earlier than its own pass. The postcard's opening checks at most 3 shots
for its text and 3 for its subject-pop, fewer matted frames where they are the
same shots.

Effects are placed only when the effects engine is installed (`eidetic engine
install`) and the render's engine is `auto` or `hyperframes`. Otherwise nothing
is placed and the reel is the one the same recipe plans without effects. The
same holds for a cut list with a joint the effects engine cannot draw (one
longer than the slot it enters). A text-behind-subject, a subject-pop or a
freeze-title needs the person-matte model, fetched on its first check (about 176 MB, pinned and
digest-checked). If it cannot be fetched, that effect is skipped and the reel
is still planned.

Every section that asks for effects gets one plan note, on stderr as `note: …`
(`eidetic reel`, dry runs included) and in each project's `notes` (MCP
`create_reel`). The note says where the effect went (`drop: shape-split placed
on slots 9-13 (4.6 s)`; a punch-in names every range it got, `calm: punch-in
placed on slots 2-5 (7.4 s, 4 hits) and 15-18 (6.0 s, 3 hits)`) or why it did
not: no engine, a joint the effects engine cannot draw, no slot in the section,
too few short slots in a row, every run repeats a shot, no shot with a place
name, each checked shot's refusal (for a subject-pop: no person, or the person
fills the frame, naming the frame), a slot not cover-framed, no matte model, no
ffmpeg to check a shot with, no music (no beat grid for a punch-in), or no slot
of a stretch getting a hit. With alternatives, the note gives each tried one in
turn, why it was not placed and then what was: `opening: text-behind-subject
not placed: slot 1 (Goa): the band above the head is busy at 0.00 s: …;
subject-pop (blur) placed on slot 1`. When every alternative fails, the one note gives each one's reasons.
With effects off, the note names the alternatives once: `opening:
text-behind-subject or subject-pop (blur) not placed: …`. When a size given
when planning overrode the recipe's `orientation`, that note (`orientation: …`)
comes first: it is often why a text-behind-subject or a subject-pop found no
cover-framed shot.

A placed effect is one `add_effect` could have made, and the planned project
passes the same checks. A placed text-behind-subject or subject-pop passed the
render's own check on every frame (a freeze-title on its freeze frame, the one
the render checks), so the full-size render of the project as
planned accepts it; a refusal note names the frame, as the render would
(`slot 3 (Sơn Trà): head too close to the top at 1.60 s: …`). A half-size preview, or an edit made
afterwards (an edit's check samples 5 frames, and a look or transition change is
not re-checked), can still be refused. `eidetic reel` saves every project before
rendering any, so the refused one is on disk: drop the effect with `eidetic reel
edit <project> --remove-effect N` (MCP: `edit_reel` with `remove_effect`), or
swap its slot, and render again.

## Compatibility

Version 1 is the format without effects; version 2 adds `sections[].effect`.
This build reads both. A build that reads only version 1 refuses a version 2
recipe with "format version 2 is not supported" rather than misreading it.
Within a version, new **optional** fields may appear (an older build refuses a
recipe that uses one, naming the field) and documented defaults do not change
meaning. Anything else (a renamed or removed field, a changed default, a new
required field) is a new version, except the new values and shapes an older
build refuses, below.

`orientation` is such an optional field, allowed in versions 1 and 2: it needs
neither a new version nor version 2. Leaving it out means what
it always meant (1920x1080 unless the caller asks), and it changes the
meaning of no other field. `effect` did need version 2 because it changes an
existing name: it reserves `place` and makes `{place}` a placeholder. A build
older than `orientation` refuses a recipe that uses it with ``unknown field
`orientation` ``, so the recipe is never misread as landscape. A project
planned from such a recipe still loads in that build: projects record the
recipe as plain JSON.

A new effect a section may `use` is a new allowed value, not a new field, so it
stays in version 2: `{"use": "punch-in"}` and `{"use": "subject-pop"}` are two.
A version 2 build older than it refuses the recipe naming it (`unknown effect
"punch-in"`), so the recipe is never misread.

The same rule covers a new shape an existing field accepts, when every older
build of the version refuses it rather than misreading it. The array form of
`effect` is one: a version 2 build that reads one effect object per section
refuses an array with `invalid type: sequence, expected struct SectionEffect`,
so the alternatives stay in version 2. A single object means exactly what it
did.

Recipes stay declarative: no expressions,
conditions or code, ever. Logic belongs to the agent driving the edit
([director playbook](../director-playbook.md)), not to the recipe.

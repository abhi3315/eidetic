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
waterfall day, day to night, city walk, slow nature, family moments. Copy one and
change its queries; that is the whole customisation story.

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
| `recipe` | Format version. Must be `1`. |
| `name` | Short name; becomes the project's prompt. |
| `description` | Optional prose. |
| `params` | Named values the templates use as `{name}`. Each has a `description` and an optional `default`; one without a default must be given (`--param name=value`, or `params` over MCP). Every declared parameter must be used. `{{` and `}}` are literal braces. |
| `transition` | Joint between shots inside a section unless the section sets its own: `cut` (default), `crossfade`, `dip`, `slide`, `whip`, optionally `:secs`. Joints between sections are always a short crossfade. |
| `look` | One colour grade over the whole reel: `natural` (default), `vivid`, `warm`, `cool`, `film`, `mono`. A `--look` (or MCP `look`) given when planning wins. |
| `order` | `score` (default): shots stay where the planner put them. `time`: the reel runs in the order the shots were taken, a story from first to last. The opening shot, each drop's hero and the last shot keep their places. Every span keeps its own length, so the beat sync holds; shots trade only between spans whose lengths are within a frame of each other, so each clip's footage stays close to what it was chosen for. Shots of one section can land in another's spans, so pick it for stories, not for a reel whose sections must keep their own kind of shot (day-to-night, whose sections already encode the time of day, leaves it off). Photo times are camera-local, video times UTC ([#99](https://github.com/abhi3315/eidetic/issues/99)), so away from UTC photos and videos interleave a few hours off. The trip-montage and family-moments starters use it. |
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
   its own pool, sharp shots only unless that would leave it nothing.
4. Spans are filled best-first: each drop's hero span, then the first span (the
   hook), then the last, then the rest in order. A shot's value is its rank in
   its section's pool plus the section's motion and face leanings. One diversity
   rule covers the whole reel: no moment twice, and near-duplicate scenes only
   when nothing else is left. A section whose pool runs dry borrows the best
   unused shot of any pool; the planner reports how many shots were borrowed
   (not with `"order": "time"`, which trades shots across sections on purpose).
   With `"order": "time"`, the chosen shots are then put in capture order
   before any clip is cut, so each moved clip is cut for its new span.
5. Sideways detection, motion, geometry and repeat annotations are added exactly
   as for a prompt-planned reel.

With `--variations N` (MCP `variations`), variation 1 is the recipe's own cut
and each later one rotates every section's pool so it opens and peaks on
different shots, with the joint style cycled, rendered as half-resolution
previews to pick from, as for prompt reels. Against a track with no stable
tempo (narration, or music the beat tracker cannot follow) a recipe is cut in
fixed three-second shots; voiceover mode is not used for recipes: a recipe
describes shots by role in the music, and narration has no drops or bars.

## Compatibility

Version 1 is the format above. Within version 1, new **optional** fields may
appear (an older build refuses a recipe that uses one, naming the field) and
documented defaults do not change meaning. Anything else — a renamed or removed
field, a changed default, a new required field — is version 2, and a build that
reads only version 1 refuses a version 2 recipe with "format version 2 is not
supported" rather than misreading it. Recipes stay declarative: no expressions,
conditions or code, ever. Logic belongs to the agent driving the edit
([director playbook](../director-playbook.md)), not to the recipe.

# ADR-0014: Reel recipes are versioned declarative JSON planned by sections

Date: 2026-11-29
Status: accepted

## Context

goals-v0.9.md phase 3 asks for a recipe: a shareable file that makes the taste
behind a good reel reproducible across libraries and tracks. Until now a reel was
the top hits of one prompt: `plan_projects` ran one search and `plan_synced`
filled every beat span from that one pool, with motion weighed in hot spans. The
dogfood reels that worked had structure the prompt could not express: open wide
on the landscape, motion on the drop, close on faces.

## Decision

1. **Format.** One JSON object, `"recipe": 1`, with a name, optional named
   parameters, a default joint and one to four sections, one per role (`opening`,
   `calm`, `drop`, `closing`). A section holds query templates and leanings
   (`kind`, `faces`, `motion`, `person`, `transition`). Serde types in
   `crates/eidetic-cli/src/recipe.rs` with `deny_unknown_fields` are the
   definition; `docs/recipes/schema.json` is generated from them and tested
   against them.
2. **Roles come from position and energy, not from labels in the music.** Opening
   ≈ first 15% of the reel, closing ≈ last 15%, drop = the beat grid's
   high-energy spans in between, calm = the rest. No intro/verse/chorus model
   (rejected in goals-v0.9.md); the energy sections and downbeats already carry
   the editing decisions that matter.
3. **One planner.** `reel::plan_sections` fills spans from per-section pools with
   one diversity rule across the whole reel, a caller-chosen fill priority
   (heroes, hook, closer) and per-section leanings. `plan_synced` is the
   one-pool case of it (calm and hot spans share the pool), so prompt reels and
   recipe reels cannot drift apart.
4. **Strict validation.** Structural errors (malformed JSON, an unknown
   field, a wrong type) are reported first, one at a time, as serde finds
   them; every check after that is reported at once. Unknown version, empty
   or oversize text, duplicate roles, undeclared or unused
   parameters, unbalanced braces, bad transitions, and contradictions (a
   photo-only section preferring motion) are reported with their JSON path.
   `eidetic reel check-recipe` and the MCP `validate_recipe` tool run it without
   a model or the library. Input is bounded at 64 KiB.
5. **Provenance, not a second source of truth.** The project file records the
   recipe and its parameter values; renders read only the slots.

## Consequences

**Good:** a recipe adapts to any library and any track, because the beat grid
supplies the structure, which is the gap in template editors that demand exact
clip counts. A section that finds nothing borrows rather than failing, and the
planner reports how many shots it borrowed. The starter pack doubles as the
format's test of expressiveness.

**Bad / accepted:** roles are positional, so a track whose energy peaks in its
last 15% gives that peak to the closing section. Faces are "detected faces",
not a named person, unless `person` is set. Against narration (no stable
tempo) recipes are cut in fixed-length shots rather than in voiceover mode:
their roles are parts of the music, and narration has none. Section scores
from different queries are compared on SigLIP's raw scale within a pool.
Variations (`--variations N`) rotate each section's pool, as prompt
variations rotate their one pool.

## Alternatives considered

- **Exact slot lists or clip counts per section** (CapCut-style templates):
  rejected; they break on every library and track that is not the template's.
- **Expressions in recipes** (`if motion > 0.3`): rejected on day one; a recipe
  language that grows logic becomes a programming language. Logic stays with the
  agent.
- **A separate recipe planner beside `plan_synced`**: rejected; two planners
  would drift. `plan_synced` became a call into the sectioned planner.

# AGENTS.md

Context for AI coding agents working on Eidetic. Read this before making changes.

This file works for any agent that supports the `AGENTS.md` convention (Claude Code, Cursor, Copilot, Codex, OpenCode, Aider). No tool-specific overrides yet — when there are, they go in a separate `CLAUDE.md` next to this file.

---

## What this project is

Eidetic is a self-hosted personal media intelligence system. It ingests photos and videos, deduplicates them, extracts EXIF/ffprobe metadata + visual embeddings (per-frame for videos), groups faces into people, and cuts prompt-driven reels with ffmpeg. CLI-first; written in Rust; built primarily with AI assistance.

This is one person's photo library on one person's hardware. Not a SaaS, not multi-user. See `goals.md` for product scope and anti-goals.

---

## Stack (current)

- **Language:** Rust 1.94, edition 2024
- **Async runtime:** Tokio
- **Web framework:** Axum (added when `eidetic-server` exists)
- **Database:** embedded SQLite, single file, no server (see ADR-0005; supersedes ADR-0002)
- **ML inference:** ONNX Runtime via the `ort` crate (see ADR-0003; CUDA EP per ADR-0006)
- **Image embedding:** SigLIP 2 so400m, 1152-dim, by default (ADR-0007); `base` (768-dim) via `EIDETIC_MODEL=base` for CPU-only machines
- **Face detection / recognition:** YuNet (MIT) detect + AuraFace (Apache-2.0, 512-dim) embed via `ort`; `sface` and InsightFace `buffalo_l` selectable via `EIDETIC_FACE_MODEL` (see ADR-0010 — SCRFD+ArcFace was dropped as the default because those weights are non-commercial only)
- **Vector storage:** `embeddings` table (f32 blobs) + exact brute-force cosine behind the `VectorIndex` trait (see ADR-0005)
- **CLI:** clap (derive)
- **Errors:** `thiserror` in libraries, `anyhow` in binaries
- **Logging:** `tracing` + `tracing-subscriber`

ADRs in `docs/adr/` are the source of truth for *why* each choice was made.

---

## Workspace map

Crates under `crates/`:

| Crate | Role | Depends on |
|---|---|---|
| `eidetic-core` | Shared types: `AssetId`, `RootId`, `Sha256`, `Config`, `Paths`. Zero deps on tokio/sqlx/ort. `roots` (ADR-0016) holds the root probe (`availability`: a directory with at least one entry is available), `stamp` (a file's size and mtime, what a location is trusted by) and the exclude globs (`Pattern`, `Excludes`). Hosts `dng::extract_largest_jpeg_preview` (DNG decoding needed by both ingest and ml, pure-Rust via kamadak-exif) and `geocoder::Geocoder` (offline nearest-city lookup over a GeoNames cities500 dataset cached at `~/.cache/eidetic/geonames/`). `screen` holds the local screen's verdict (`Flag`, `Screen`, `Verdict`; docs/screen.md) and the one rule for what it means: `Screen::is_private` (a private flag, or a slug this build does not know) and `Screen::is_deferred` (a junk flag or a score of 3 or less); only `Screen` (score and flags, private ones folded by `shared_flags`) may leave the machine, never the reason. | (nothing internal) |
| `eidetic-db` | sqlx pool, migration runner. `AssetsRepo` owns asset CRUD + search (`SearchResult.hash` names an asset's thumbnails whatever its path; `SearchFilters.exclude` keeps ids out of the ranking). Defines `NewAsset` / `InsertOutcome`; `insert_referenced` adds an in-place asset with its location. `RootsRepo` (`AssetsRepo::roots`) owns roots and asset locations (ADR-0016) and the one rule for whether a referenced original can be read: a location is present when it is not missing, its root is available now (`snapshot`/`snapshot_for` probe off the async workers, 5 s each; a root whose probe hung counts as missing, unprobed, until that probe returns) and its asset is in reference mode; `originals` also checks the file (regular, no symbolic link, the hashed size and mtime) and is what every edge that opens an original calls. `offline`/`offline_ids` are the SQL-only views for marking and planning; `offline_ids` is the one offline rule (a referenced asset with no present location, including one with no location at all) that `stats`, `verify`, MCP `library_stats`, the planner and a rescan's count share. `finish_rescan` settles what a rescan pass did not see, `settle_location` is `verify`'s write (`Fate::Changed` forgets the location, `Fate::Missing` marks it missing), and `storage_stats` feeds `stats`. `linked_under` lists the assets with locations under part of a root, and `switch_to_reference` is the one transaction that turns a copy asset into a reference. `ScreensRepo` (`AssetsRepo::screens`) stores the local screen's verdicts (migration 017), one per asset, kept against the model's digest (`backlog`, `count_screened`); `private_ids` is the set every plan, query swap, slot picker page and preview sheet leaves out. Beside each verdict sits the owner's `cleared` (migration 018), written only by `set_cleared` (all or nothing): a cleared verdict reads as none through `fetch` and `private_ids`, the reads every surface goes through, and `backlog` never returns its asset under any digest. `marks` lists the marked and the cleared verdicts, grouped by `Marked::group`, and `count_cleared` counts the cleared ones. `resolve_asset` reports a filename or path that names several assets as `Error::AmbiguousAsset`. | `eidetic-core` |
| `eidetic-ingest` | File watcher, streaming hasher, content-addressable storage, thumbnail generation (JPEG/PNG/WEBP + HEIC via libheif hook + DNG via embedded preview extraction), comprehensive EXIF extraction (typed camera-settings columns + JSONB long tail). Calls `AssetsRepo` directly. `import::import_referenced` imports one file in place (hashed read-only, metadata and thumbnails as a copy import, nothing written beside it); `roots::register_root` refuses roots that overlap the library, cache, models or database or another root, and `roots::rescan_root` walks a root (symbolic links never followed, excluded paths pruned), trusts unchanged size+mtime, and commits each file as it goes. `roots::relink_target`/`relink`/`drop_copies` are `eidetic relink` (ADR-0016 §8): link files to the assets with their bytes using rescan's walk, then per asset re-hash a location, commit `switch_to_reference`, and only then delete its copies. `store::own_copy` is the one test for a library original Eidetic may delete (`rm` and `drop_copies` both use it). Owns `ensure_heic_registered` — any new decode site in this crate must call it. `thumbnail::load_image_with_limits` (with `upright_dimensions`, its size from the header) is the one photo decoder thumbnails and reel renders share. Owns `subprocess::run`/`run_with` — every ffmpeg/ffprobe run, in any crate, goes through them so it has a deadline (ADR-0011); only preview sheets keep their own bounds. `subprocess::run_group` is the variant for programs that start their own children: the child leads its own process group, and on expiry the group (plus, on Linux, descendants that left it, found through `/proc`) is SIGKILLed before the leader is reaped; `kill_running_groups` does the same on demand (Ctrl-C). `origin::classify` is the one footage-source rule (camera, received or unknown, from stored facts; `origin::judge` gathers them for a stored asset), worked out at plan time and never stored; `sharpness` scores a frame's exposure (dark, blown) from the decode its sharpness check makes. Both are documented in `docs/footage-source.md`. `screen` is the local screen's Ollama client (ADR-0017) and holds the one egress rule for media: the endpoint is a literal loopback address (nothing resolved), no redirect is followed, no proxy is used and cloud models are refused; anything new that sends a picture over the network goes through it or keeps the same rule. `glyphs` is the 5x7 label font preview sheets and the screen's numbered frame grid share. | `eidetic-core`, `eidetic-db` |
| `eidetic-ml` | `SiglipEmbedder` (concrete, no trait) loads ONNX models via `ort` and produces L2-normalised image/text embeddings as `Vec<f32>`. Decodes JPEG/PNG/WEBP/HEIC/DNG via the `image` crate (HEIC through the libheif hook; DNG via `eidetic_core::dng::extract_largest_jpeg_preview`). Behind the off-by-default `downbeats` feature, `downbeats::BeatThisTracker` runs Beat This! beat/downbeat inference through the `beat-this` crate over the workspace ort (pinned, digest-verified model cache; see `docs/beat-tracking.md`). `pinned` is the one fetch path for models pinned by URL, byte length and sha256 (atomic, verified publish; `Fetch::CachedOnly` never downloads), shared by `downbeats` and `matte`. `matte::PersonMatte` runs rembg's `u2net_human_seg` (pinned to rembg's `v0.0.0` release) on the accelerator `EIDETIC_ACCELERATOR` selects and returns a frame-sized person matte. `orientation` scores whether a frame's content lies on its side or upside down (zero-shot SigLIP prompts, thresholds measured per model for base and so400m). `ModelInput` is a picture already resized to the model's square input (`active_input_size`), made off the model thread so only that small copy reaches the embedder (`embed_input`, `sideways_scores_input`). | `eidetic-core` |
| `eidetic-render` | Effects engine plumbing (ADR-0015). `engine` embeds the pinned HyperFrames `package.json` + `package-lock.json` (`engine/`), installs them with `npm ci` plus a headless Chrome into `<cache_dir>/engine/hyperframes-<version>/`, reports status, and runs a quiet `hyperframes render` with telemetry/updates/auto-installs off and every process in its own process group under a deadline (`subprocess::run_group`). `compose` turns a `Timeline` of prepared segments into a seek-driven composition (`index.html` + hard-linked `assets/`) whose joints reproduce ffmpeg's xfade (`Joint::xfade_name` is the one transition table both engines use), refuses joints it cannot draw (`check_joint`), and renders it; a failed engine run keeps its `comp-*` dir. `effects` is the built-in effect catalogue: each `EffectKind` has a typed params struct with its JSON Schema, `Limits`, a version and an embedded JS module (`effects/<id>.js`, registered with `effects/runtime.js`); `EffectUse` is the shape a project file stores, and `check` holds the range rules projects and timelines share. Each kind has a `Role`: an overlay leaves its slots' timing and joints alone (it draws over them or inside their panels); a covering effect (`shape-split`, its geometry and face placement in `effects::shape_split`) composes its range itself, so the joints inside it must be cuts, and `effects::holds` gives the seconds each of its slots must be prepared past its end (reel.rs sizes the segments with it, `compose` checks them). Text effects draw in the bundled Inter (`fonts/InterVariable.woff2`), and `inter_coverage` is its glyph table, which limits what text they accept; `inter_metrics` holds its advances (heavy and regular instances, generated from the font by `inter_metrics.mjs`, which a test re-runs) so `effects::text_behind` can lay letters out in Rust. `effects::text_behind` is pure: the text band's measures per frame (head top, background busyness on a 960-row grid), the shot check with its refusals (no person, too close, busy, moving), the layout and the motion. `effects::subject_pop` is pure too: the ffmpeg filter that blurs, greys or dims the background, the person-share check per frame (no person, fills the frame) and the fade timing. `effects::punch_in` is pure as well: its params, the hits (every Nth beat after a slot's cut, from reel-time beats) and the zoom's moves, which `compose` writes as data from `Timeline::beats` (the project's grid, already on the reel's timeline) so the module only interpolates; `effects::check_beats` refuses a punch-in without a beat grid or without a hit in its range. `effects::freeze_title` is pure too: its params (title, optional subtitle, `hold`), `check_slot` (the reel's last slot only, the freeze after the joint into it), `freeze_frame` and `subtitle_line`; its title is checked and laid out as a text-behind-subject's text, and `Effect::behind_text` gives that line for both text effects. `EffectKind::places_faces` marks the effects that need each slot's `Segment::focus` (shape-split, punch-in). `EffectKind::cutout` marks the effects that draw their slot's person cutout (text-behind-subject, subject-pop, freeze-title; each covers one slot, listed by `effects::cutout_uses`). Such an effect is drawn inside its slot's panel, above the footage and under the segment's `Segment::foreground` cutout on its own track, so joints move them together; `compose::Foreground { path, under }` says what sits between: `Under::Text { head_top }` (a text effect's letters, for either text effect; a freeze-title's cutout is empty before its freeze and holds that frame's matte after, and its subtitle is drawn above the cutout) or `Under::Treated(path)` (subject-pop's treated copy, faded in by opacity), and `compose` refuses a text cutout under a subject-pop or a treated copy under a text effect. When a timeline has effects, `compose` also writes the runtime, the modules it uses and the font. `compose` draws the music's tail fade itself (`Timeline::fade_out`, above the panels and below the effects layer, so the CLI leaves it out of the segments) and returns the effects' notes, which the CLI and MCP surface. A `Joint::Flash` is a hard cut (`Joint::is_cut`) under a white layer: `compose` draws every flash, and the one marking a freeze-title's freeze (`Timeline::flashes`), as one layer above the stage and under the tail fade; the ffmpeg engine draws the same flash in `reel::segment_filter`. | `eidetic-ingest` |
| `eidetic-server` | Axum HTTP server (library crate). `serve()` owns the embedder worker and the route table: grid/search/detail, raw + playback streaming, thumbs, persons and face crops, and read-only WebDAV under `/dav/`. Loopback binds carry a Host-header DNS-rebinding guard; there is no auth, so a non-loopback `--bind` is refused unless `--expose` makes the exposure deliberate. `reel` is the reel page (`ServerDeps::reel`, `serve --reel`): one project's slots, a picker (similar shots and scoped search, a player for the in-point) and a preview render. The picker never offers a private-flagged candidate (both searches exclude `ScreensRepo::private_ids`) and lists the ones the screen marked last, with the mark and the model's reason, which only loopback surfaces show. What a project means stays in the CLI behind the `ReelHooks` seam (view, swap, render), which gets the file's bytes; the reel routes never write a file themselves and take no path from a request. Every POST passes `require_same_origin` (loopback Host, `Origin` equal to `http://<Host>`), every page carries the file's sha256 as its version so a save against a file changed since is refused, saves run one at a time and so does the preview render. The page's script is `picker.js`, served from a route so pages run no inline script (CSP). Raw, WebDAV, uncached face crops and the reel's slot frames open originals through `RootsRepo::originals` (probing only the roots of referenced assets) and answer 503 `offline:` when one cannot be read; the detail, reel and slot pages decide their offline notice by the same rule (the reel pages show it in place of a frame that would answer 503), and grid tiles carry an offline badge. | `eidetic-core`, `eidetic-db`, `eidetic-ingest`, `eidetic-ml` |
| `eidetic-cli` | Binary. Wires up dependencies and exposes subcommands; also hosts the reel/project/recipe/OTIO/dupes/preview modules and the MCP server (`eidetic mcp`). The reel planner (`reel::plan_sections`) is shared by prompt and recipe reels (ADR-0014); its chooser (`reel::pick`, the one place the tier order lives) defers shots the local screen flagged as junk or scored 3 or less, clipped frames and received footage as well as repeats, doubtful orientations and shots that would not fill the frame (`docs/footage-source.md`). Photo slots name their originals: `reel::slot_input` gives full renders and the effect checks their picture (decoded, cut and downscaled into the work dir), while planning, half-res previews and preview sheets read medium thumbnails. `eidetic engine install|status` wires `eidetic-render`; `reel`/`reel edit --engine` and the MCP `render` tool's `engine` render through `eidetic_render::compose`. For a text-behind-subject, a subject-pop or a freeze-title, `reel::require_cover` refuses a slot that is not cover-framed; edits that set or add one, or change its slot's footage, run `project::check_cutouts`, which runs `reel::check_text_behind` or `reel::check_subject_pop` on a few frames framed as the segment would be (`reel::Frames::Sample`); a recipe's plan runs the text-behind or subject-pop check on every visible frame (`reel::Frames::Every`, the frames the render checks) through `project::matte_check`, which keeps the person's share of every frame a text check matted from frame 0 so a subject-pop on the same slot mattes only the frames it did not reach. A freeze-title is checked, in edits, plans and the render alike, on its frozen frame alone (`reel::Frames::At`, from `reel::Frames::freeze`), and `reel::prepare_segment` holds that frame to the segment's end. The render's `reel::cutout` pass, shared by all three, mattes every frame of the prepared segment (for a freeze-title only the freeze frame: empty masks before it, its matte after), checks the shot and encodes the cutout (VP9 with alpha) beside it in the render work dir, after which a subject-pop's `reel::treat_segment` makes the treated copy (`seg_NNN-bg.mov`). `reel::Music::beats` carries the project's stored grid (already on the reel's timeline) to the render, `reel::panel_focus` follows `EffectKind::places_faces`, and `project::apply_ops` runs `effects::check_beats` on the final cut list of every edit. `embed` is `eidetic embed`'s pipeline: a pool of `--jobs` decode workers (photo decode, scene detection, frame extraction, motion) sends `ModelInput`s through a queue bounded in frames to the one thread that owns the `SiglipEmbedder`, and each asset is stored as soon as it is done; it installs no SIGINT handler, so Ctrl-C ends eidetic and its ffmpeg children together. `picker` wires the server's `ReelHooks` for `serve --reel`: the view reads the project's slots, the swap runs `project::edit_for_save`, the edit `reel edit` saves, with one exact swap (what `reel edit --dry-run --swap` saves) and saves only if the file still holds the bytes it was handed, and the render is `project::render_project` at the preview target. Under `--reel`, Ctrl-C kills the effects engine's process groups before exiting. In-place libraries (ADR-0016): `import --in-place` registers a root and rescans it, `rescan` rescans roots, `rm` never deletes a file inside a root and names what it left, `relink` switches a copy library to its originals (`--drop-copies` deletes the copies), `verify` reports CHANGED (dropping that location) and OFFLINE (marking that location missing, as a rescan does) for referenced files and LEFTOVER for a copy a stopped `relink --drop-copies` left beside a referenced asset, and never clears a mark: it says when a marked file is back, for a rescan to clear. `project::resolve_originals` points slots at where their referenced originals are now (renders refuse an offline slot; `apply_ops` and OTIO exports note it), `project::OfflineGate` keeps offline and private-flagged assets out of every planner and query-swap search (an exact swap places what it names, with a note), `reel::Photos::hashes` finds thumbnails of photos not named by their hash, and `readable_originals` (main.rs) holds offline assets back from every background pass. `screen` is `eidetic screen`'s run (ADR-0017, docs/screen.md): up to `--jobs` requests to the local Ollama at a time, each verdict stored as it comes back so a stopped run resumes, stopping at once when the server or model is gone and after 3 failed requests in a row. `screen --flagged`, `--clear` and `--recheck` are the owner's word on those verdicts: they touch only the database (no endpoint, no server), take refs as `resolve_asset` does and change nothing when one ref is bad. MCP has no way to clear or recheck a mark. Slots carry the verdict's `Screen` (never the reason) and the cut list marks it; MCP folds private flags into one `private`, and `preview::refuse_private` refuses a `preview_sheet` page with a private-flagged slot before anything is decoded. | `eidetic-core`, `eidetic-db`, `eidetic-ingest`, `eidetic-ml`, `eidetic-render`, `eidetic-server` |

Crates added later when there's actual code that wants to live in them:

- `eidetic-search` — composes `eidetic-ml` + `eidetic-db` for semantic search.
- `eidetic-e2e` — workspace-level end-to-end tests as a dedicated test crate (Cargo doesn't pick up `tests/` at workspace root).

**Rule:** there must be at least one concrete caller in another crate before a new crate exists. No empty skeletons.

---

## Conventions

### Cargo

- Workspace root has `[workspace.package]` and `[workspace.dependencies]`.
- Every sub-crate `Cargo.toml` opts in via `edition.workspace = true`, `rust-version.workspace = true`, `license.workspace = true`, `authors.workspace = true`. The parent block does **not** auto-flow.
- Sub-crates pull dependencies via `tokio = { workspace = true }` etc. Don't add a version anywhere except `[workspace.dependencies]`.

### Errors

- Library crates (`eidetic-core`, `eidetic-db`, `eidetic-ingest`, `eidetic-ml`, `eidetic-render`, `eidetic-server`): define typed errors with `thiserror`. One enum per crate (in `src/error.rs`, or module-local in `eidetic-core`). Callers can match.
- The one binary crate (`eidetic-cli`): use `anyhow::Result<()>` in `main`. Print and exit on error. (`eidetic-server` is a library crate driven by the CLI's `serve` command, not a binary.)
- No `unwrap()` outside tests. `expect()` only with a message that documents the invariant being asserted.

### Patterns

- **Newtype IDs** for every entity: `AssetId`, `PersonId`, `FaceId`. Prevents mixing IDs at the type level.
- **Repository structs** for DB access (`AssetsRepo`, `FacesRepo`, `RootsRepo`, `ScreensRepo`) — concrete types, not traits (the wait-for-two rule applies to abstractions too). Other crates call the repo, never `sqlx::Pool` directly; the only traits in the data layer are the algorithm seams (`VectorIndex`, `cluster::Face`).
- **`tokio::sync::mpsc`** for async pipelines (watcher → workers). Not `Arc<Mutex<Vec<…>>>`.
- **Sync by default**, async only at I/O boundaries.

### Testing

- Unit tests in-file with `#[cfg(test)] mod tests { … }`.
- Integration tests in `crates/<crate>/tests/`.
- DB tests run against a real SQLite database in a `tempfile::TempDir`, created and migrated per test. **No SQL mocks.** (Keep the `TempDir` guard bound for the whole test — dropping it deletes the database.)
- End-to-end tests live in `crates/eidetic-e2e/tests/` (when that crate exists).

### Commits

Light Conventional Commits: `<type>: <imperative subject under 60 chars>`. Body explains *why*, not what.

Types: `feat`, `fix`, `refactor`, `perf`, `test`, `docs`, `chore`, `build`, `ci`.

Don't add `Co-Authored-By` lines.

---

## Don't do

- Don't put business logic in `eidetic-cli` or `eidetic-server` binaries. They wire dependencies and call into the libs. Logic lives in lib crates.
- Don't `unwrap()` outside tests.
- Don't add a new abstraction (trait, generic, builder) for a single caller. Wait for two.
- Don't commit ML model files. They're auto-downloaded to `~/.cache/eidetic/models/`.
- Don't add a new crate without updating this file's workspace map.
- Don't add a dependency anywhere except the workspace `[workspace.dependencies]` table.
- Don't write `cargo test` into pre-commit hooks. CI runs tests; pre-commit stays at fmt + clippy.
- Don't add `Co-Authored-By` to commit messages.
- Don't invent file layout. The structure described here and in `IMPLEMENTATION_KICKOFF.md` is canonical.

---

## Run / build / test

```bash
# From workspace root (this directory):

cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check

# Single crate:
cargo build -p eidetic-core
cargo test -p eidetic-ingest

# CLI:
cargo run -p eidetic-cli -- <subcommand>
```

No database setup is needed: `eidetic-db` opens (and creates) a SQLite file at `EIDETIC_DATABASE_PATH`, defaulting to `~/.cache/eidetic/eidetic.db`.

---

## Where to read more

- `docs/adr/` — every architectural decision with context, trade-offs, and alternatives considered.
- `goals.md` — product scope. What this project is and isn't.
- `README.md` — short user-facing description.
- `../STACK_AUDIT.md`, `../IMPLEMENTATION_KICKOFF.md` — planning artifacts that pre-date the repo. Live outside the workspace, not committed. Useful for historical context if present, but ADRs are the authoritative source for current decisions.

# ADR-0011: Video pipeline = shell out to system ffmpeg, frames as moments

Date: 2026-08-21
Status: accepted

## Context

Since v0.2.0 videos import, dedupe and land in the grid as placeholder tiles — no thumbnail, no embedding, invisible to search. goals.md lists prompt-driven reel generation as the stretch goal, and reels need to know *where inside a video* a prompt matches, not just that the file matches. Whatever decodes video frames therefore shapes three features at once: thumbnails, semantic search, and reels.

The decode options:

1. **Link libav via `ffmpeg-next`/`ffmpeg-sys`.** Build-time C dependency on the libav* dev headers — strictly worse than the libheif situation ADR-0008/0009 just spent two releases containing, multiplied across every release-matrix target.
2. **Vendor ffmpeg binaries** (e.g. `ffmpeg-sidecar` downloads them at runtime). Adds a network fetch of an executable — a supply-chain and packaging liability for questionable gain.
3. **Shell out to system `ffmpeg`/`ffprobe`.** Zero build-time cost, zero link-time cost, works with whatever codecs the user's ffmpeg was built with. This is what Immich and PhotoPrism do for the same job.

## Decision

- **Shell out to `ffmpeg` and `ffprobe` found on `PATH`**, overridable via `EIDETIC_FFMPEG_PATH` / `EIDETIC_FFPROBE_PATH`. No new Cargo features: the dependency is runtime-optional, not build-optional.
- **Graceful degradation, loudly.** Without ffmpeg, videos keep importing exactly as today; thumbnail/embed passes log one warning naming the missing binary and skip video work. No command fails because ffmpeg is absent.
- **Probe at import** (`ffprobe -print_format json`): store `duration_secs`, `video_codec`, `width`, `height` on the asset (migration 004). Probe failure on a video-mimed file is a per-file warning, not an import failure.
- **Thumbnail = one frame at 10% of duration** (clamped to ≥0.5s in), piped out of ffmpeg as PNG on stdout and fed through the existing 256/1024 JPEG thumbnail path — videos and photos share the `.thumbs/` layout and the grid code.
- **Search = frames as moments.** `eidetic embed` samples up to 5 frames per video, evenly spaced across the middle 80% of the duration, embeds each with SigLIP, and stores them in a `frame_embeddings` table: `(asset_id, ts_secs, vector)`. A video's search score is the **max over its frames** (best matching moment), so one match inside a long video is enough to surface it. The matching timestamp rides along in results — that timestamp is the reel generator's cut point. (Since the 2026-12 update below: about one frame every 3 s, up to 60.)
- **Reels reuse the same data.** `eidetic reel` is a consumer of frame_embeddings + duration metadata, not a new pipeline: search picks moments, ffmpeg cuts and concatenates.
- **Every ffmpeg/ffprobe run has a deadline**, through `eidetic_ingest::subprocess::run`/`run_with`: short fixed deadlines for probes and single frames, budgets that grow with the media's duration for audio decodes, playback copies, scene detection and reel renders. On expiry only the direct child is killed and reaped, and the error names the program, the file, the elapsed time and the end of stderr. Preview sheets keep their own per-frame and per-sheet bounds.

## Consequences

**Good:**

- The no-native-deps build guard (ADR-0009) is untouched; release artifacts don't change.
- Codec coverage is the user's ffmpeg build's problem, which on every mainstream distro means "everything".
- One frame-sampling design serves thumbnails, search and reels; per-frame timestamps make "find the moment" queries and reel cuts the same operation.
- Max-over-frames scoring composes with the existing exact BruteForce scan — frame vectors are just more rows in the same in-process search.

**Bad / accepted:**

- A subprocess per video per operation. Fine at personal-library scale (hundreds of videos); batching exists as an escalation.
- 5 frames per video under-samples long multi-scene footage. Accepted: even coverage of the middle 80% catches the dominant scenes, and the sample count is a constant that can grow later without schema changes. (Superseded for search by the 2026-12 update below: about one frame every 3 s, up to 60.)
- Parsing ffprobe JSON couples us to its output format. Accepted: it has been stable for a decade and is versioned by the user's ffmpeg install.
- No hardware-accelerated decode. Irrelevant at this scale; ffmpeg flags could add it later.
- Deadlines have no override, and a file that times out times out again on every re-run. They sit far past plausible real speeds, so only a wedged decoder or a stalled disk should reach them.
- A timed-out scene detection stores nothing: the video falls back to even sampling and the next pass spends the scene budget on it again.
- If `EIDETIC_FFMPEG_PATH` points at a wrapper script, a timeout kills the wrapper, not the ffmpeg it started.

## Alternatives considered

- **`ffmpeg-next` (link libav).** Rejected: reintroduces the C build-dependency class of problem ADR-0008/0009 exist to fight, on all platforms at once.
- **`ffmpeg-sidecar` (auto-download binaries).** Rejected: runtime binary download is a supply-chain liability and violates the spirit of "nothing leaves or enters the machine" beyond model downloads the user opts into.
- **GStreamer.** Rejected: heavier system dependency surface than ffmpeg for no benefit here.
- **Average frame embeddings into one vector per video.** Rejected: a single averaged vector blurs multi-scene videos and throws away the timestamp — the exact datum reels need.
- **Scene detection (`select='gt(scene,0.4)'`) instead of even sampling.** Deferred: better cut points in principle, but adds a full decode pass per video at embed time. Even sampling is predictable and cheap; revisit if reel quality demands it.

## Update (2026-12): dense frame sampling

**Why.** On the owner's iPhone library (27 phone videos, 80–490 s), 25 videos had exactly 5 frame embeddings, one every 16–100 s. Phone clips are one continuous shot, so scene detection finds no cut and the even sampler's cap of 5 applied. A recipe query for "a person standing in front of a wide view under open sky" could not find the 6 s where that happens inside a 4-minute clip.

**Embed density** (`eidetic_ingest::video::embed_sample_timestamps`):

- About one frame every 3 s, at most 60 per video.
- A single-shot video (at most one shot of at least 0.5 s, whatever cuts were detected around it) is sampled evenly between 10% and 90% of its length, as before. The margins still skip fades. It gets `round(0.8·d/3) + 1` frames, capped at 60, and never fewer than the old sampler gave. So 4 s keeps its 2 frames (same timestamps), 10 s keeps 5, 30 s gets 9 (exactly 3 s apart), and 240 s gets 60 (3.25 s apart).
- A multi-shot video: each shot of at least 0.5 s wants `max(1, round(len/3))` frames, placed at the centres of equal bins, so every frame stays half a bin from a cut. If the wants exceed 60, every shot keeps one and the rest go, one at a time, to the shot with the longest stretch per frame. A longer shot therefore never gets fewer frames than a shorter one. With more than 60 shots, the 60 longest get one each (the old rule, with a higher cap). A rapid-cut montage samples once per shot, up to the cap.
- The new grid is not a superset of the old one (the old 240 s samples at 72 s and 120 s are off the new grid, and a shot with an even count loses its midpoint frame). So a video's best score can go down as well as up after re-sampling.
- **The faces pass keeps the old sampler** (`face_sample_timestamps`): at most 5 frames single-shot, one per shot up to 24. Denser faces from video are their own change. The two passes share the stored scene boundaries and the helpers that split shots and spread points evenly, but each has its own counts: the embed sampler's single-shot floor (the old 1–5 count) is its own function, so a faces change does not move the embed output or call for a `FRAME_SAMPLING` bump.

**Catch-up.** Migration 015 adds `frame_embeddings.sampling`, the sampler version that wrote the row. NULL means it came before the migration (version 1). `eidetic_db::FRAME_SAMPLING` is 2, and the video backlog (`PENDING_VIDEOS`, shared by `eidetic embed` and `eidetic stats`/`library_stats`) is now "no frame from the active model with `sampling >= FRAME_SAMPLING`". The next `eidetic embed` re-embeds every old-density video once, with motion and orientation measured on every new frame like any other. A second run does nothing. Until then the old frames stay searchable, and stats count those videos as pending.

- Why a version rather than comparing the stored count with what the sampler wants now: a video whose tail does not decode keeps fewer frames than wanted, so under a count rule it would stay pending and be re-embedded on every run. A version is plain SQL that stats can count without decoding anything, and a later density change is a one-line bump (a pinning test in video.rs fails until the constant and the pins move together).
- There is no shortcut that only re-stamps videos whose old timestamps already match the new sampler. That happens only for short clips (single-shot 3–16.9 s, or multi-shot clips that fit under the old cap), which are cheap to redo. In exchange there is no match logic that could wrongly mark old frames current forever.
- The migration replaces 009's `frame_embeddings (model_id)` index with `(model_id, sampling)`. The column sits after the vector blob, so without it the backlog query would read every frame's overflow pages.
- Known limit: a stale video whose re-embed yields no frame at all (every frame fails to decode) keeps its old rows, stays pending and is retried on each run, so `embed` does not print "Nothing to do." for that library. The old frames stay searchable.

**Search fairness.** An asset still scores its best row: a photo its one vector, a video its best frame. There is no correction for frame count. A photo that matches a query better than every frame of a dense video still ranks above it, at 60 frames as at 5 (tested on synthetic vectors in `eidetic-db/tests/assets.rs`). What denser sampling adds is more chances for noise. With independent frame noise σ, the expected best of 60 beats the best of 5 by about σ·(√(2 ln 60) − √(2 ln 5)) ≈ 1.07σ.

Measured with SigLIP 2 base (`crates/eidetic-cli/tests/embed_cost.rs`, hand-run). The library was 5 generated photos (a fractal, colour bars, a test pattern, solid red, cellular automaton) and the 7 generated clips below, each embedded at both samplings. Four queries were each aimed at one photo, plus one that matches nothing ("a red sports car"):

- **No video overtook the photo a query was aimed at.** Each target photo kept its rank: first for the fractal, colour bars and red queries, and sixth for "a test pattern" under both samplings, behind the colour-bars photo and four test-pattern clips that already outranked it with 5 frames.
- **The needle is found.** "A colourful fractal" found the 240 s single-shot clip's 6 s fractal inset at 150.9 s with dense sampling (+0.152, second only to the fractal photo at +0.160). The old 5 frames missed it (best +0.081, at 72 s).
- **The noise effect is real and small.** For the query that matches nothing, the 240 s clips' best scores rose by +0.011 and +0.017, about 2.5× their neighbour-to-neighbour score noise (0.004–0.007). Clips at most 30 s long moved by under +0.003. The two moves above a non-target photo that showed in the top four were within that noise. A 30 s test-pattern clip went 0.0018 above the test-pattern photo for "television colour bars" (its noise 0.0056; its frames show the same picture). The 240 s test-pattern clip went 0.0009 above the fractal photo for "a red sports car", which matches neither.
- A video's best score fell in 2 of 35 query-clip pairs (−0.0016 and −0.0019), because the new grid does not contain every old timestamp.

The rule was to correct only if a long video overtook a target photo through a frame that does not show the query, by a margin within that noise. That did not happen, so there is no correction. If it shows up on real libraries, the proposal is a per-asset penalty of about the size above, gated on frame counts above 24 so that videos at the old scene density are untouched.

**Orientation verdicts.** A clip's verdict averages its frames' scores. All seven clips got the same verdict from their 5 old frames and from their dense frames (six upright; one, an unconfident 90° hint both times). Mean scores moved by at most 0.003. This was base only, on generated footage. The so400m thresholds, calibrated on 3–5 frames per clip, still need the same check on the real calibration libraries after catch-up.

**Search cost.** `search_similar` no longer loads every vector and re-scores the whole library each time its over-fetch doubled. It reads each table once, 4096 rows a page, in one read transaction (keyset seeks on rowid and on the frame primary key; `+model_id` keeps SQLite off the model index, which would sort every page). It keeps the best score per asset. A filtered search reads only its candidates' rows, looked up by primary key 64 assets at a time, so a photos-only or person filter no longer reads the frame table. A corrupt vector now fails only a search it could rank in. Measured with `crates/eidetic-db/tests/search_scale.rs` (release build, 32-core machine, database on the local disk; 1000 photos plus 10,000 videos, 1152-dim; each video's frames share a base vector plus noise, as real frames do; median of 5 queries, limit 20; peak Rust heap only, SQLite's page cache is not counted):

| | 10k × 5 frames | 10k × 60 frames |
|---|---|---|
| Before: time / peak heap | 281 ms / 232 MiB | 3729 ms / 2750 MiB |
| Before, photos-only filter | 340 ms | 5378 ms |
| After: time / peak heap | 108 ms / 19 MiB | 1246 ms / 19 MiB |
| After, photos-only filter (paged scan, before the key lookups) | 76 ms | 887 ms |
| Database size | 0.26 GB | 2.98 GB |

- At 60 frames, a query costs 4.4× what one cost before at 5 frames: the same order of magnitude, not parity. It is linear in stored frame rows (11.5× from 5 to 60 frames), mostly reading about 3 GB of blobs that spill into overflow pages. It is bounded by the 60-frame cap.
- Memory no longer grows with the library.
- `fetch_stats` takes about 1.7 s at this size, at 5 and at 60 frames, both before and after the change, so the new backlog condition did not add to it. Where that time goes was not profiled.
- The follow-ups are one scan for all of a recipe's queries (each recipe query is a full scan today) and an in-memory vector cache in the long-lived MCP server and `eidetic serve`.
- **`eidetic dupes` compares at the old density.** Its video comparison matches every frame of one video against every frame of the other, which would be 3600 dot products for a pair of 60-frame videos against 25 at 5 frames (144×), over every pair of videos. So each set is first thinned to at most 24 evenly spaced frames, the old cap, which keeps the per-pair cost at the old worst case (576) and the sets within the 5–24 frames its `video_duplicate` threshold was calibrated on. The command still loads every frame vector before thinning, and the number of pairs is still quadratic in the number of videos.

**Embed cost.** Each frame costs what it did before: one ffmpeg seek for the frame, one for its motion companion 0.2 s later, and four SigLIP vision passes (the embedding and three orientation turns). Measured with `crates/eidetic-cli/tests/embed_cost.rs`, which does the embed worker's per-frame work for the old sample set (the faces pass's sampler, which is the embed sampler as it was) and the new one on generated clips. Setup: SigLIP 2 base on the CPU of a 32-core machine. Totals include the one scene detection both pay.

| Clip | Old frames | Old total | New frames | New total | New: decoding / model |
|---|---|---|---|---|---|
| 240 s, 1080p30 H.264 test pattern | 5 | 6.1 s | 60 | 34.0 s | 19.1 s / 11.4 s |
| 240 s, 720p30 H.264, fractal inset at 150 s | 5 | 4.2 s | 60 | 31.7 s | 19.4 s / 10.7 s |
| 60 s, 4K60 10-bit HEVC HLG (tone-mapped) | 5 | 11.4 s | 17 | 25.1 s | 14.6 s / 4.8 s |
| 60 s, 720p30 H.264 | 5 | 3.2 s | 17 | 9.3 s | 5.5 s / 3.0 s |
| 30 s, 720p30 H.264 | 5 | 2.6 s | 9 | 4.2 s | 1.9 s / 1.6 s |
| 10 s, 720p30 H.264 (one detected cut) | 1 | 1.3 s | 5 | 3.9 s | 2.4 s / 0.9 s |
| 4 s, 720p30 H.264 | 2 | 1.2 s | 2 | 1.3 s | 0.4 s / 0.4 s |

A four-minute clip costs 5–8× what it did; so400m's vision passes are about 3.5× base's, so with it the model share grows. Catching up a library is a one-time run of that size per long video. `eidetic embed` prints each video's seconds next to its frame count.

**Decode stays one seek per frame.** Decoding is 62% of a 240 s clip's dense embed time, so the brief's one-pass decode was prototyped: one ffmpeg run whose `select` keeps each sample and its companion, tone-mapping only those, piped out as PNG.

| Clip | 2 × n frames by seeking | One pass | Bare full decode |
|---|---|---|---|
| 240 s 1080p30 H.264 | 19.1 s | 1.9 s | 1.8 s |
| 240 s 720p30 H.264 | 19.1 s | 1.5 s | 1.4 s |
| 60 s 4K60 HEVC HLG, 17 samples | 14.7 s | 7.1 s | 6.5 s |

The synthetic H.264 clips decode at thousands of frames a second, which real footage does not. On the phone-like clip, one pass is only 2.1× faster, and almost all of its time is the full decode, which grows with the clip's length. Seeking costs the same per frame however long the clip is, and frames are capped at 60. For a 4K60 HEVC clip, one pass would be about 2× faster at 4 minutes and no faster from about 8 minutes, inside the owner's 80–490 s phone clips. It would also hold up to 120 full-resolution frames from one run in memory (gigabytes at 4K), or need them shrunk first, and a run that fails part-way would lose every frame unless it falls back to seeking. Keeping one seek per frame keeps the old rule that a clip with an unreadable tail still embeds its good frames. If decode time matters on real libraries, the levers are a one-pass decode on the GPU (as scene detection already uses, 4× faster than the CPU on a 4K60 iPhone clip) and batching the four vision passes per frame.

## References

- ADR-0008 (HEIC decode), ADR-0009 (distribution) — the system-dependency history this decision answers to.
- Immich ffmpeg usage: shell-out with per-codec flag sets, same architecture.

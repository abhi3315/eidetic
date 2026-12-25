# Eidetic

Self-hosted media intelligence system. A personal photo and video library with semantic search over photos *and* video moments, deduplication, face grouping, and prompt-driven reel generation.

Written in Rust.

## What works today

- `eidetic import <file|dir>`: import photos/videos into the library
  - Filters non-media files by magic bytes (not extension)
  - Deduplicates by content hash
  - Extracts EXIF: date taken, GPS, camera make/model, lens, focal length, aperture, shutter, ISO, orientation, altitude, plus a JSONB tail with every other tag kamadak-exif can parse
  - Reverse-geocodes GPS coordinates to country, state, and nearest-place name using an offline GeoNames cities500 dataset (~13 MB, auto-downloaded into `~/.cache/eidetic/geonames/` on first import; photo coordinates never leave the machine)
  - Stores files in a content-addressable layout under `EIDETIC_LIBRARY_DIR`
  - Supports: JPEG, PNG, WebP, GIF, BMP, TIFF, HEIC/HEIF (via libheif, on by default — see [Build features](#build-features)), DNG/Apple ProRAW (via embedded JPEG preview), and videos (MP4/MOV/MKV/WebM and friends)
  - Videos are probed with ffprobe ([ADR-0011](docs/adr/0011-video-pipeline.md)): duration, codec, rotation-aware dimensions, creation date, the camera make and model from the container tags (iPhone's `com.apple.quicktime.make`/`model`, Android's `com.android.manufacturer`/`model`, a camera's `©mak`/`©mod`), every other container tag kept alongside like a photo's EXIF, and the QuickTime GPS tag iPhones write — which geocodes offline exactly like photo EXIF. Libraries imported before videos' make was read get it with `eidetic import --backfill-camera` (no path): it re-reads the container tags of every video with no make and none stored, reads files only, resumes where an interrupted run stopped, and prints how many it filled, found without a make, found missing (an unmounted drive: skipped, never an error), found offline (referenced on a root that is not available: skipped the same way) and could not read; see [docs/footage-source.md](docs/footage-source.md#backfill). A representative frame becomes the thumbnail. ffmpeg is a *runtime* dependency: without it videos still import, and one warning tells you what to install.
  - `--in-place`: reference the files where they are instead of copying them ([ADR-0016](docs/adr/0016-library-storage.md)). See [Copy or in place](#copy-or-in-place) below
- `eidetic import --in-place <dir> [--exclude <glob>]… [--replace-excludes]`: make `<dir>` a library *root* and import its files without copying. Each file is hashed where it is, read-only; metadata, geocoding, thumbnails and the duplicate rule are exactly a copy import's, and the asset's storage path is the file itself. Thumbnails, playback copies and face crops still go to `EIDETIC_LIBRARY_DIR`; nothing is ever written inside a root. A file whose bytes are already in the library becomes another *location* of that asset instead of a skipped duplicate (`Linked` in the summary). Running it again on the same root rescans it. `--exclude` skips files or directories matching a glob: `*` and `?` within one name, case-insensitive; a pattern with no `/` matches a name anywhere (`*.aae`, `@eaDir`), one with `/` is anchored at the root (`Hidden/*`). Excludes add up across imports and are stored with the root; `--replace-excludes` replaces them with this run's list (none clears them). Symbolic links and special files inside a root are skipped, never followed, and a file name that is not valid UTF-8 is reported as failed. Refused, naming both paths: a root inside the library directory, a root that contains the library, cache or models directory or the database, and a root inside or around another root
- `eidetic rescan [<root>]`: bring one root, or all of them, up to date with its directory. A file whose size and mtime are unchanged is *trusted* without hashing (an unchanged 3,000-file root rescans in a few hundredths of a second); a changed one is *re-hashed*; a new one is *imported* (or *linked* when its bytes are known). A file that was renamed or moved inside the root keeps its asset, so its embeddings, faces and reel slots survive (*moved*). A file edited in place becomes a new asset for its new bytes, and the old asset loses that path (*edited*). A vanished path whose asset is still elsewhere in the root is *gone*; one now excluded is *dropped*; any other is marked *missing*, never deleted, and comes back when the file does. An asset with no present file is *offline*. A root whose directory is missing or empty (an unplugged disk, an unmounted mount point) is reported unavailable once, and nothing about it changes. One summary line per root; exits 1 when a file could not be read
- `eidetic relink <dir> [--drop-copies [--dry-run]]`: switch assets imported by copy to their originals under `<dir>`, keeping ids, embeddings, faces and projects. It links every file whose bytes are already in the library (counts: linked, already linked, no match, skipped, failed; a file matching nothing is listed, never imported), and with `--drop-copies` deletes each copy once its original is re-hashed and still holds its bytes. See [Switching a copy library to in place](#copy-or-in-place). Exits 1 when a file failed to link, a copy was kept or could not be deleted, or the run was interrupted (a dry run's `WOULD KEEP` alone does not)
- `eidetic embed`: generate SigLIP 2 embeddings for all imported images and videos (~4.3 GiB model download on first run, so400m; `EIDETIC_MODEL=base` is 1.4 GiB). Videos are scene-detected once (ffmpeg), then sampled about one frame every 3 s, up to 60 per video, with each frame stored under its timestamp: a single-shot clip (most phone videos) evenly between 10% and 90% of its length, a multi-shot one inside every shot, the longest shots getting the most frames when the cap binds. So a 4-minute clip has a frame every ~3 s, and search can find the few seconds where something happens. Re-running `eidetic embed` re-samples, once, every video embedded at the old density (at most 5 frames for a single shot, 24 by scene); until then they stay searchable through their old frames and `eidetic stats` counts them as pending. A 4-minute clip costs 5–8 times what it did to embed (34 s instead of 6 s for a 1080p clip with `base` on the CPU; the numbers are in ADR-0011), and the progress line shows each video's seconds. The faces pass keeps its sparser sampling (at most 5 frames for a single shot, one per shot up to 24). Each sampled moment also gets a **motion** score: the mean pixel change between that frame and one decoded 0.2s later (0..1). It is plain frame differencing — camera pans count as motion, and the scale is uncalibrated, so the planner only compares moments against each other. Videos embedded before motion scoring existed keep their embeddings and show motion as unmeasured (never as zero); `eidetic embed --backfill-motion` measures them without loading a model. Each sampled video moment is also checked for **sideways content** (phones filming with orientation lock on record clips whose metadata says upright while the picture lies on its side): the frame is embedded as it is and turned a quarter either way and scored against fixed SigLIP prompts, which costs two extra vision passes per moment. Each frame is also turned 180° and scored for **upside-down** content (a phone held the wrong way up), one more vision pass: on the same library its one upside-down clip scored +0.022 against at most +0.0032 for the 81 upright ones, and the thresholds rest on that alone (one real positive; a flipped copy of an upright clip just scores its negative). Reels turn a clip automatically when turning it clearly helps, flag doubtful ones in the cut list, and leave the rest to `reel edit --rotate`. It is a zero-shot guess with thresholds measured per model, for `base` and `so400m` only (other models' clips are not checked). On 119 real clips (a 92-video trip library plus 27 iPhone 4K clips: 10 sideways, 1 upside down) `so400m` separates both kinds from upright clips, while `base` cannot separate its weakest sideways clip from upright ones (it only hints it, among false hints), and neither turns every clip on its own. Photos are checked under `so400m` only, from their one frame: on the trip library's 233 photos the 12 it scored highest were all sideways, and a photo turns from a margin of 0.018 (11 of them); from 0.006 it is only flagged, and that band mixes sideways photos with upright pets and food shot from above. The thresholds come from that one library. `base` does not check photos (one frame was too noisy). Videos and photos embedded before it existed are checked by `eidetic embed --backfill-sideways`.
  - `--jobs N` decodes N assets at once (photo decoding, scene detection, frame extraction and motion) while the one loaded model embeds them, so the model is not left waiting on ffmpeg. The default is half the available threads, at most 8, and the first line of the run says what it picked. Lower it on a small machine: scene detection is a full ffmpeg decode that uses several cores by itself. `--jobs 1` decodes one asset at a time, in the order earlier releases used. Memory grows with N: each worker holds one full-size decode (a 48 MP photo is about 140 MB decoded, a 4K frame 25–50 MB, plus that worker's ffmpeg), and the queue in front of the model holds at most 64 pictures already shrunk to the model's input (about 0.5 MB each, 2.4 MB at most). The results do not depend on N: on the CPU a run with `--jobs 4` stores bit for bit what `--jobs 1` stores (a test checks this). On CUDA it has not been measured; GPU kernels are not promised to be deterministic from run to run, so compare two runs with a small tolerance rather than bit for bit. Progress lines count assets as they finish. The backfills (`--backfill-motion`, `--backfill-sideways`) stay sequential and refuse `--jobs`.
- `eidetic search "dog on beach"`: find photos *and video moments* by natural-language description
  - Structured filters combine with semantic ranking: `--person "Maa"`, `--after 2025-01-01`, `--before 2025-06-01`, `--place kashmir`, `--kind image|video`
  - Video results carry the timestamp of the best-matching frame (`@7.0s` on default output, `ts` as a field)
  - `--limit N`: number of results (default 10)
  - `--fields score,ts,date,path`: tab-separated column output (`screen` prints the [local screen](docs/screen.md)'s mark, e.g. `junk: receipt`)
  - `--json`: full JSON array, with the screen's whole verdict (`screen`, null when not screened); plain output adds `screen: <mark>` to a flagged hit
- `eidetic reel "sunset at the beach"`: cut a short mp4 from the best-matching photos and video moments (needs ffmpeg)
  - `--audio track.mp3`: detect the track's beats (pure-Rust Ellis tracker) and land every cut on the grid — 4 beats per shot normally, 2 in high-energy sections, fewer fast cuts when the library has fewer distinct clips than the reel has cuts — with the music laid underneath and faded out. Tracks with no stable tempo fall back to fixed-length cuts. A `--features downbeats` build can use the Beat This! model instead: real downbeats, so cuts are one bar (half a bar when hot) in any meter and hero shots land on bar lines. Select with `EIDETIC_BEAT_TRACKER`; see [docs/beat-tracking.md](docs/beat-tracking.md)
  - `--audio-start auto|SECS` (default auto): where in the track the reel's music begins. Most songs spend their first half minute on an intro, so a 30 s reel cut from 0:00 can miss the drop entirely; auto starts on the bar line that puts the track's first long high-energy section about a third of the way into the reel (and stays at 0:00 when the track has none, or the drop is already early enough), with a 50 ms fade-in. `--audio-start 0` keeps the top. The project records the start; renders and the OTIO export use it
  - **Loudness**: tracks usually arrive mastered loud (the showcase reels measured about -9.5 LUFS), which plays louder than everything else on a phone and clips on some players. So every render with music is normalised to -14 LUFS integrated, where phone and streaming players normalise, with the true peak at most -1.5 dBTP (under -1 dBTP once encoded to AAC). It takes two passes with ffmpeg's EBU R128 `loudnorm`: the first measures the span the reel carries (the track's first audio stream, same seek, length and fades as the final mux), the second applies one linear gain when the track allows it and otherwise lets loudnorm ride the gain (dynamic). A span quieter than -50 LUFS (silence, hiss) is left as is, since boosting it would only amplify noise. Either way the music comes out as 48 kHz AAC. The render notes the measured level, and the mode that ran when it normalised (`note: music track.mp3: -9.5 LUFS integrated, 0.4 dBTP true peak over the reel's span; normalised (linear) …`); the MCP `render` tool returns the same line in its `notes`. The measurement runs before any footage is encoded. There is no flag to keep a track's own level. A track ffmpeg cannot decode fails the render, naming it
  - `--portrait`: 1080x1920 — the Instagram/Shorts format; overrides a recipe's `orientation` (with a note). Framing is per-clip auto: shots with faces get a face-following cover-crop; scenic shots render fit-inside over a blurred backdrop (no black bars, no butchered panoramas). Force a style with `--frame cover|blur|pad`
  - **Voiceover mode** (speech build): when `--audio` is narration rather than music, Whisper transcribes it and each spoken span auto-selects the best-matching shot — "here we reached Pangong" puts the Pangong clip on screen while you say it. Mode is detected automatically: beats → music-synced, speech → voiceover, neither → fixed cuts
  - Video hits become ~4s clips around the matched frame, snapped inside the shot's scene boundaries so cuts never splice across shots; photos hold 3s with a Ken Burns push-in. A video is only used for a slot it has the footage to fill from its in-point (an unsynced cut runs at least 0.5 s), so no slot runs past its clip's end or comes out shorter than 0.3 s: a clip too short for every slot is left out, and the plan notes count it (`1 clip(s) shorter than their slot were left out (…)`). On a beat grid a span no remaining shot can fill is held by the shot before it when that shot is long enough (a photo always is), so every cut stays on the beat; otherwise the reel ends there and the notes say how far short of the track it runs
  - **Photos render from the original** at full resolution: HEIC through libheif, DNG from its largest embedded preview, JPEG/PNG/WEBP directly, with EXIF orientation applied. Each slot's photo is decoded once per render, only ever scaled down, to the size its framing needs (for the push-in, only the frame-shaped window it shows, 15% over the frame, so the zoom never upsamples), and written as a JPEG (quality 95) to the render's work dir, never into the library. A photo whose original is missing or cannot be decoded renders from its 1024px medium thumbnail, with a note naming the slot. Planning (the sharpness floor, the picture sizes), half-res previews and preview sheets still read the thumbnail. Projects saved before this named the thumbnail as each photo's source; `reel edit` (or MCP `edit_reel`, with no ops) moves those slots back to their originals and says so, and until then a full render reads the thumbnail with a note naming each such slot
  - **Quality floor**: candidates whose matched frame/photo is blurry (Laplacian variance below `--min-sharpness`, default 12) never enter the reel. The same decode measures exposure: a frame mostly near black with no lights in it, or mostly blown out, is placed only after every other unused shot apart from ones the screen deferred (a city at night or a starfield still passes), and the cut list marks it (`[frame mostly near black]`). Footage received from someone else — a WhatsApp or Telegram forward, a download, an app export, told apart by filename, size and software tag — is placed only after every unused camera or unknown-source shot (`[received: WhatsApp filename]`); every slot shows its source. Swaps and voiceover plans defer neither (a swap still marks what it brings in). The rule and the thresholds are in [docs/footage-source.md](docs/footage-source.md). Once `eidetic screen` has run, a shot it flagged private is never planned or query-swapped in, and a junk-flagged or low-scored one (score 3 or less) is placed only after every other unused shot, clipped and received ones included (`[junk: receipt]`); an exact swap still places what it names, with a note ([docs/screen.md](docs/screen.md)). Music reels crossfade where the track crosses an energy-section boundary, put the best shot on each drop, and fade the video tail out with the audio
  - **Quality signals in planning**: high-energy sections prefer video moments with more measured motion (weighed against the semantic score, never below the weak-tail floor); near-duplicates — other files of a scene already placed, judged by cosine ≥ 0.92 between stored embeddings of the active model — wait until nothing distinct is left, and query swaps skip them the same way (another scene of a video already in the reel comes before a repeat). Voiceover diversity only picks among a span's relevant hits, so a relevant repeat beats an unrelated shot. A retime re-reads motion and repeats at the slot's new midpoint. When the library runs short, the repeat is used and the cut list says so (`[similar to 3]`). Shots that fill the frame come first too: a landscape shot that a portrait reel would fit over a blurred fill (or the reverse, a portrait shot pillarboxed in a landscape reel) waits until no other unused shot of the right orientation is left, apart from shots in doubt of being sideways, received footage, clipped frames and shots the screen flagged, which come after it, as do repeats; the cut list marks each one (`[landscape shot letterboxed over a blurred fill]`) and the plan notes count them. Swaps and voiceover plans do not apply this preference. No motion data or embeddings from another model? Planning falls back to plain score order. Cut lists also show each slot's pixel size and metadata rotation; they warn when a rotation won't be applied, but metadata can't prove a picture is upright
  - **Every render writes a project file** (`reel.eidetic.json`): the persisted cut list plus size/framing/audio/beat grid. `eidetic reel edit reel.eidetic.json` mutates it and re-renders — `--swap 3 "the beach clip"` (SigLIP-resolved, keeps the slot length so beat sync survives, so it takes only a clip long enough for the slot and is refused when every match is shorter), `--drop 5`, `--pin 1`/`--unpin 1`, `--retime 2 3.5` (0.3 s or more; a video slot retimed past the end of its clip is refused, naming the clip's length and the longest retime that fits, unless a swap in the same edit replaces it), `--transition 4 crossfade:0.8` (cut/crossfade/dip/slide/whip, or `flash`: a hard cut under a white flash that peaks on the cut and fades out, `flash:FADE:STRENGTH` with fade 0.1–0.6 s, default 0.3, and strength 0.1–1.0, default 0.6; it takes no overlap and both engines draw it), `--rotate 6 -90` (turn a clip whose content is sideways although its metadata is upright, as phones filming with orientation lock record it), `--look warm` (one grade over the whole reel: natural, vivid, warm, cool, film, mono; also `reel --look` and a recipe's `look`), `--reorder 3,1,2`. Every number in one edit, `--reorder` included, is the one printed before it (so `--drop 2 --reorder 4,1,3` on a four-slot reel); a transition moves with its shot when reordered. The cut list `reel edit` prints names each slot's original file, its asset id and, for a video, its in-point (`4. IMG_2201.MOV (asset 3f2c…) [from 0:12.5, 4.0s]`), so you can name a slot's clip and time back to it. **Exact swaps**: `--swap 4 IMG_2201@0:12.5` puts that clip in slot 4 from 12.5 s in, and `--swap 4 @3.5` moves slot 4's own in-point (a slip: the clip, its turn and its framing stay). The clip is an asset id, a hash prefix of 8+ hex digits, a storage path or an original filename (any case, extension optional); the time is seconds (`12.5`) or `m:ss(.s)`; a video without one starts at 0 and a photo takes none. The value is read as: `@TIME` is a slip; `CLIP@TIME`, with no spaces in CLIP, is that clip; a value without spaces that names a clip in the library is that clip from 0 (`--swap 4 IMG_3000` for a photo); anything else is a search, so `--swap 4 "the waterfall"` works as before. A file with spaces in its name is named by id or hash. An exact swap keeps the slot's length (beat sync) and is refused with the numbers when it does not fit: a clip shorter than the slot, or an in-point too late (the refusal names the latest one), as are a time given to a photo, a pinned slot and a name that matches nothing. A filename several assets share (iPhone numbers repeat across years and phones) takes the one inside the project's scope when only one is; otherwise the edit is refused, listing each with its id, date, place and length. With a time, a Live Photo's still is set aside for its movie. The pick is placed as asked: it is not checked for repeats (the notes say when it repeats a slot), it may sit outside the scope or be a shot the local screen flagged (the notes say both), its score is 0 (placed by hand), and its turn and sideways note start fresh, as after any swap. Over MCP the same op is `{"op":"swap","slot":4,"asset":"IMG_2201","start":12.5}`, and `{"op":"swap","slot":4,"start":3.5}` slips. A render replaces the output only once ffmpeg succeeds, so a failed one leaves the previous reel in place
  - **Recipes** (`--recipe recipes/trip-montage.json`, [docs/recipes](docs/recipes/README.md)): a JSON file of intent, not clips. The opening, calm stretches, the music's drops and the closing each get their own search queries and leanings (photos or videos, faces, motion), planned against any library and track with one no-repeat rule across the reel. `eidetic reel check-recipe FILE` validates one without loading a model; nine starter recipes ship in `recipes/` (trip montage, POV ride, squad, waterfall day, day to night, city walk, slow nature, family moments, postcard). A section can also ask for an effect (`"recipe": 2`): the planner places a shape-split, a text-behind-subject showing the shot's `{place}`, a subject-pop, a punch-in (with music) or a freeze-title (on the reel's last slot only, so in the closing section) only where the footage fits it and the effects engine is installed, and says where each went or why not. A section may list up to three alternatives, tried in order until one places; `recipes/postcard.json` uses all four, its opening trying the text first and a blurred-background subject-pop when no shot takes it. A recipe may also say its `orientation` (`portrait` or `landscape`), which sizes the reel unless `--portrait` or `--size` is given; postcard is portrait
  - `--after 2025-03-01 --before 2025-03-15 --place Goa`: scope the reel to a date window and a place, with the same meaning as `eidetic search` (`--before` is exclusive; `--place` matches the place, state or country). Every search the plan makes uses it, prompt or recipe, each recipe section together with its own `kind` and `person`. The scope is saved in the project file and printed under the cut list's title (`Scope: taken on or after 2025-03-01 and before 2025-03-15, place matching "Goa"`), and a query swap (`reel edit --swap N "query"`) searches within it, so it can't pull in a shot from another trip; an exact swap may name a clip outside it, and the edit's notes say so; nothing changes a saved scope, so plan a new reel for another one. When the scope leaves too few shots, the reel reuses shots as it would on a small library and the messages name the scope; a scope nothing falls inside is refused before any model loads. Undated assets count by their import date. Photo times are camera-local and video times UTC ([#99](https://github.com/abhi3315/eidetic/issues/99)), so a day boundary can be a few hours off. Over MCP, `create_reel` takes `after`, `before` and `place`
  - `--variations 3`: cut N candidate reels (different shot pools, cycled transition styles) as half-res previews (`reel.v1.preview.mp4` …); pick with your eyes, then `eidetic reel edit reel.v2.eidetic.json` renders the winner full-res to `reel.v2.mp4`
  - `--export otio`: write the timeline as OpenTimelineIO — opens with live clips in Kdenlive 25.04+ / DaVinci Resolve 18.5+ for hand-polish (cuts only; Eidetic's effects, such as titles, are not drawn but are listed in the timeline metadata, `metadata.eidetic.effects`, as the project file stores them (params, version and seed), so they can be rebuilt in the editor)
  - `--duration N` target seconds (default 30), `--size WxH` (default 1920x1080, or the recipe's `orientation`), `--output file`, `--dry-run` to print the cut list
- `eidetic faces`: detect faces in imported images and videos, then group them into people
  - Video faces come from the sampled frames (needs ffmpeg), pass a stricter quality gate, and may *join* existing people but never form new ones — motion blur and compression artifacts are the classic cluster poison. A person's page deep-links to the moment they appear
  - Detection is YuNet, embedding is AuraFace (512-dim) by default — both permissively licensed, see [ADR-0010](docs/adr/0010-face-stack.md)
  - `EIDETIC_FACE_MODEL`: `auraface` (default), `sface` (smaller/faster, 128-dim), or `buffalo_l` (InsightFace; better accuracy but **non-commercial weights** you download yourself)
  - `--cluster-only`: re-run grouping over already-detected faces without scanning again
  - A face joins an existing person when it's close enough; leftovers are grouped into new candidates once at least 3 agree
  - Names are durable, and clustering honours stored constraints (rejections, must/must-not links; a must-not link always wins over a conflicting merge). The constraint *storage* is fully wired, but only naming has a command today — merge/split/reject editing is future CLI surface
- `eidetic screen`: an opt-in local vision-model screen ([docs/screen.md](docs/screen.md), [ADR-0017](docs/adr/0017-local-screen.md)). Each photo's medium thumbnail, or a numbered 4x2 grid of 8 frames of each video, goes to an Ollama server on this machine (`--endpoint`, default `http://127.0.0.1:11434`, refused unless it is a loopback address; no redirect or proxy is followed, cloud models are refused, and there is no flag to send media elsewhere), and a 1-10 score, flags (junk: screenshot, document, receipt, app screen, QR code; private: bathroom, medical, nudity, IDs) and a one-line reason are stored per asset with the model's name and digest. `--model` (default `gemma4:12b`), `--jobs` (default 1), `--timeout` (seconds per request, default 120). Resumable: an asset already screened by the same digest is skipped, offline assets are skipped and counted, and three failed requests in a row stop the run. With `gemma4:12b` on an RTX 5070 Ti it takes about 10.5 GB of VRAM, about 1 s per photo and 1.5 s per video grid. Plans never place a private-flagged shot and place junk or low-scored ones last; the slot picker hides private ones and lists junk last with the reason on hover; search and MCP results carry the score and flags (over MCP, private ones only as `private`, and never the reason). It is a signal you override with an exact swap, or for good: `eidetic screen --flagged` lists what it marked, with the reason, and `eidetic screen --clear <ref>` clears a wrong mark (the asset then reads as never screened and later runs leave it alone; `--recheck <ref>` takes that back). These three need no server
- `eidetic persons`: list grouped people with face counts
- `eidetic name-person <id> <name>`: name a person
- `eidetic transcribe`: transcribe speech in videos with Whisper (needs a `--features speech` build), so search finds spoken words — "ask not what your country" returns the video where it's said, at the moment it's said, ranked above visual matches. Transcripts are recall fuel, never displayed as subtitles: casual home audio transcribes too roughly to show. Silent tracks are skipped by an energy gate
- `eidetic transcode`: generate browser-playable H.264 copies of videos whose codec or container browsers can't stream (HEVC iPhone footage, MKV). Cheap remux when only the container is wrong; originals never touched; the web player picks the copy automatically
- `eidetic serve`: localhost web viewer — thumbnail grid (videos play inline with seeking), semantic search, per-asset detail, and a People section with face-crop grids per person (naming stays in the CLI). **There is no authentication**: loopback binds carry a DNS-rebinding guard, and a non-loopback `--bind`/`EIDETIC_BIND` is refused unless you pass `--expose` — doing so hands the whole library to anyone who can reach the port. Also exposes the library read-only over **WebDAV** at `/dav/` in a virtual `year/month/filename` tree — mount it from any file manager (`dav://127.0.0.1:8080/dav/`). With `--reel <project>` it adds a reel page at `/reel` for picking replacement clips for a reel's slots and previewing the result ([Pick clips in the browser](#pick-clips-in-the-browser))
- `eidetic rm <id|hash|path>…`: remove assets — the database rows plus the stored original, thumbnails, playback copies and face crops. Dry-run by default; `--force` deletes. A file inside a library root is never deleted: `rm` removes the asset's rows and derived files and names the original it left in place. The next `eidetic rescan` of that root imports it again; to keep it out, move it out of the root or add an exclude (`eidetic import --in-place <root> --exclude <pattern>`). A copy's stored original is deleted only when it resolves inside the library directory
- `eidetic verify`: integrity check — re-hashes every stored original against the database, reports corruption, missing files and orphans; exits non-zero on damage. Files referenced in place are re-hashed too: one whose bytes changed is `CHANGED`, and verify drops that location from the database, so the next rescan imports the new bytes as a new asset. It is the only check that catches an edit that kept the file's size and mtime. A missing or unreadable file is `OFFLINE`, and verify marks its location missing until the next rescan sees the file again (verify never clears that mark, and says so when a marked file is back). Those are the only writes it makes, all in the database; nothing inside a root is touched. Each unavailable root is reported once (`UNAVAILABLE <root> (N file(s) not checked)`). It counts copied and referenced assets separately (`Verifying N asset(s) (C copied, R referenced)`, then one result line for each), and a file in the library holding a referenced asset's bytes (a copy a stopped `relink --drop-copies` left) is `LEFTOVER`, not an orphan. The summary's offline count is per asset (`N offline (referenced assets with no present location)`), the same count `stats` prints. Exits 1 on `CORRUPT`, `MISSING` or `CHANGED`; offline files and unplugged disks alone are not damage. The orphan scan stays inside the library directory
- `eidetic dupes`: report perceptual duplicates — re-exported photos, re-encoded/remuxed/truncated copies of videos — by comparing the SigLIP embeddings the library already stores. Reporting only; nothing is deleted
- `eidetic mcp`: serve the library to an AI agent over MCP on stdio ([ADR-0012](docs/adr/0012-mcp-agent-pairing.md)) — the agentic edit engine. Context tools (`search_library`, `list_persons`, `faces_in`, `scenes`, `beats`, `transcript`, `library_stats`) plus edit tools (`create_reel` → `edit_reel` → `render` → `export_otio`, with `validate_recipe` and `create_reel`'s `recipe` for planning from a [recipe](docs/recipes/README.md), and `list_effects` for the effects such as titles that `edit_reel` can add), with `library_stats` reporting the same active-model readiness as `eidetic stats`; the agent iterates on the cut list for free and renders once. By default tools return **metadata only** — paths, timecodes, scores, transcript excerpts, never pixels. `render` with `preview: true` writes a half-res cut beside the output with its extension replaced (`reel.mp4` → `reel.preview.mp4`), leaving the full-res reel and the project alone. Every tool that takes a project path reads only regular files under 8 MiB, and refuses a project whose numbers are out of range (no slots, frame sides outside 16–8192 px, a slot with a non-positive duration or a negative start, a joint over 3 s, more than 2000 slots, a reel over an hour) or whose output is not an `.mp4`, before any ffmpeg run; `edit_reel` refuses such a project too, so repair it by hand, with `eidetic reel edit`, or plan it again with `create_reel`. A project file is a list of files to write, so the tools that write for one (`render`, its preview, `export_otio`, the `edit_reel` save, and `create_reel`'s claims) follow one ownership rule: a destination may be written only if nothing exists there, or if the file there is one Eidetic wrote for that same project. Every project carries an `id`; renders carry it as their mp4 `comment` tag and OTIO exports in their timeline metadata, so re-rendering and re-exporting a project keeps working and nothing else gets replaced. Destinations that are symbolic links, or sit under a linked directory, are refused without following the link (the error names the real directory, so a host whose home sits under a link has to use real paths), and nothing is ever written into the library directory. A refusal names the path and writes nothing. Projects planned before ids existed are refused by `render` and `export_otio` until `edit_reel` with `"ops": []` adopts them (any edit adopts too); renders and exports an earlier version left beside them carry no id, so they stay protected until you re-render with `eidetic reel edit <project>` (add `--export otio` for the `.otio`) or move them aside. The rule keeps a project's write list off unrelated files; it is not a sandbox, and the id is an identity rather than a secret. The CLI (`eidetic reel`, `eidetic reel edit`) is your own command and is not restricted by it. Register in Claude Code with `claude mcp add eidetic -- eidetic mcp` (any MCP client works, including local LM Studio/Ollama — no cloud required), and hand the agent [docs/director-playbook.md](docs/director-playbook.md) for taste
  - **`--allow-previews` (privacy opt-in, off by default)**: `eidetic mcp --allow-previews` adds one tool, `preview_sheet`, which returns a JPEG contact sheet of a reel project straight to the model — one tile per slot (a video slot's midpoint frame or the photo, framed and rotated the way the render will be), labelled with slot number, duration and transition. That lets a shell-less vision client (Claude Desktop, LM Studio) catch same-scene repeats and sideways clips itself. The trade: **those are real frames from your library**, and with a cloud client they go to its provider. With a fully local model nothing leaves the machine. `preview_sheet` only decodes tile files that resolve to regular files inside the library directory (`EIDETIC_LIBRARY_DIR`, symlinks and `..` followed). A photo's tile is its medium thumbnail, found by the hash its source names, and the slot's source only when it has none; a video's tile is its source. If any tile file is something else (an absolute path elsewhere, a `..` escape, a symlink leading out of the library), the whole project is refused before ffmpeg runs, and the error names the slot. Reels planned by `create_reel` against the current library pass; a project planned before the library directory moved does not when it has a video slot, or a photo without a thumbnail in the current library. The rule bounds the paths a project names; it does not guarantee that no outside pixels reach the model: `render` and `export_otio` don't apply it and read whatever sources the project names, so a render can contain frames from outside the library; it can no longer land inside the library directory, where `preview_sheet` would accept it, because MCP tools never write there. Without the flag the tool isn't listed and a direct call is refused before any file is read. Sheets are bounded (24 slots per sheet, paged with `first`; 320px tiles; sources over 50 MP and any ffmpeg buffer over 256 MiB are refused; per-frame and per-sheet ffmpeg timeouts), write nothing to disk outside a temp dir they remove, and never touch the project or the rendered reel. Register it with `claude mcp add eidetic -- eidetic mcp --allow-previews`
- `eidetic stats`: library summary — asset counts, size and date range; how many assets have a stored embedding from any model; and readiness for the active `EIDETIC_MODEL`: its id, how many assets are ready under it, and the images and videos still pending `eidetic embed` for it. Pending videos include those sampled at an older frame density; search still ranks them by their old frames until `eidetic embed` re-samples them. The model id is read from configuration, so stats never loads or downloads a model. It also counts library roots (and how many are unavailable now), copied and referenced assets, offline ones (referenced assets with no present location, the same count `verify` prints), and how many of those have no known file left (`eidetic rm` removes those; a rescan cannot bring them back); the size split into copied (in the library directory) and referenced (in roots); and how many copies are *relinkable*, with an original in an available root that `eidetic relink <root> --drop-copies` would let it delete, and their size. MCP `library_stats` returns the same under `storage`
- `eidetic hash <file>`: SHA-256 a file, no setup needed
- `eidetic eval --coco-csv <path> --coco-images <dir> [--limit N]`: text-to-image retrieval eval on the COCO 5K Karpathy split. Reports R@1/5/10 + MRR; bypasses the database.

## Quick start

```bash
# 0. Install the CLI (or prefix every `eidetic` below with `cargo run --release -p eidetic-cli --`)
cargo install --path crates/eidetic-cli

# 1. Import your photos
#    The SQLite database is created and migrated on first connect — there is
#    no server to start and nothing to configure.
eidetic import ~/Pictures/

# 2. Generate embeddings (downloads the SigLIP 2 so400m model, ~4.3 GiB, on first run)
eidetic embed

# 3. Search
eidetic search "golden hour at the beach"
eidetic search "birthday cake" --limit 5 --fields score,date,path

# 4. See what's in the library
eidetic stats

#    Optional: screen out junk and private shots with a local model
#    (Ollama from ollama.com/download, then `ollama pull gemma4:12b`)
eidetic screen
#    (a wrong mark: find it with `eidetic screen --flagged`, then
#    `eidetic screen --clear <ref>`)

# 5. Cut a reel: a starter recipe, your music, phone format
#    (faces: `eidetic faces`; Beat This bars: a --features downbeats build and
#    EIDETIC_BEAT_TRACKER=beat-this once to fetch its model)
eidetic reel --recipe recipes/trip-montage.json --audio song.mp3 --portrait -o trip.mp4
#    ...or only from one trip: its dates (--before is exclusive) and place
eidetic reel --recipe recipes/trip-montage.json --after 2025-03-01 --before 2025-03-15 \
    --place Goa --audio song.mp3 -o goa.mp4

# 6. Fix what you see, then re-render (slot numbers are the printed cut list)
eidetic reel edit trip.eidetic.json --swap 4 "the waterfall" --rotate 7 -90 --look warm
#    ...or put a clip you know at slot 2, from 12.5 s in, and start slot 5 at 3 s
eidetic reel edit trip.eidetic.json --swap 2 IMG_2201@0:12.5 --swap 5 @3

# 7. ...or pick the clips in the browser (see below)
eidetic serve --reel trip.eidetic.json
```

### Pick clips in the browser

`eidetic serve --reel trip.eidetic.json` serves the normal viewer plus a
reel page at `http://127.0.0.1:8080/reel` for that one project file:

1. The page lists the slots in order: a frame at each in-point, the
   filename, in-point and length, a 🔒 on pinned slots, the effect over a
   slot, and where each slot starts in the reel and in the music.
2. Click a slot. Before you search it shows the shots most like the slot's
   current one; the search box runs the usual semantic search, limited to
   the project's scope. Tiles say `video 12.3 s` or `photo`, and which
   slots already use them.
3. Pick a video, scrub the player to the in-point (or type it), and the bar
   shows the slot's fixed length as a window from there. **Play window**
   plays just that part. Save stays off while the window runs past the
   clip's end. A photo needs no in-point. From the slot's own clip, the
   save moves its in-point and keeps its turn and framing (a slip).
4. Saving runs the same exact swap as `reel edit --swap N <clip>@<time>`
   with the same checks; a refusal is shown on the page as `reel edit`
   prints it. Each save rewrites the project file atomically, and one
   changed on disk since the page loaded (another `reel edit`, an agent) is
   refused with a reload message instead of being overwritten.
5. **Render preview** renders the edited project at preview size beside
   its output (`trip.preview.mp4`, what `render` with `preview: true`
   writes), shows the time it has taken or the error, and plays the result
   on the page. One render runs at a time. A project saved before Eidetic
   gave projects an id is not rendered until a save (or `reel edit
   --dry-run`) records one.

The page saves edits and has no authentication, so `--reel` binds loopback
only, even with `--expose`. Every change is a POST that must carry an
`Origin` matching the loopback host it was sent to, and the only files it
writes are the project named on the command line and its preview render.
Effects, retimes, reorders, drops and transitions stay in `reel edit`.
Videos whose codec browsers cannot play (iPhone HEVC on Linux) need
`eidetic transcode` before they can be scrubbed; their in-point can still be
typed.

The reel planner starts the music where its first long drop lands about a
third of the way in, turns clips whose content lies on its side or upside down, and never
repeats a scene while it has another. Every reel is a project file you can
keep editing, by hand or through an agent (`eidetic mcp`).

## Copy or in place

`eidetic import <dir>` copies every file into `EIDETIC_LIBRARY_DIR`, named by
its hash. Eidetic owns those bytes: nothing outside can change them, and you
can wipe the camera card afterwards. It costs a second copy of everything, and
the copies have no file names on disk.

`eidetic import --in-place <dir>` keeps one copy, where it is, under its own
names, so other tools (Immich, a file manager) can read the same folder. The
library directory then holds only thumbnails, playback copies and face crops,
a few GB that can sit on a faster disk. The price: the files can change or
vanish behind Eidetic's back, so you run `eidetic rescan` after changing them,
and anything on an unplugged disk is offline until it is back.

Use copies for cards and one-off folders you'll delete. Use in place for a big
archive you already keep organised. Both modes live in one library.

**Switching a copy library to in place.** If you imported by copy and still
have the originals in a folder, `eidetic relink <dir>` links them without
importing anything or re-embedding: every photo or video under `<dir>` whose
bytes are already in the library becomes a location of that asset. `<dir>`
becomes a root (with `import --in-place`'s overlap rules), or it is a root or
a folder inside one already, and only that folder is walked. Files that match
nothing are listed as `NO MATCH` and left alone. They are not imported, but
`eidetic import --in-place <root>`, and any later `eidetic rescan` of that
root, imports them unless you exclude them. Run it again and it hashes nothing
it already linked and changes nothing.

`eidetic relink <dir> --drop-copies` then switches each linked copy to its
original and deletes the copy in the library. Each original is re-hashed first:
one whose bytes differ (even an edit that kept the size and mtime) keeps its
copy, is reported `KEPT`, and loses that location. For each asset the switch
is committed before the copy is deleted, so an interrupted run (Ctrl-C stops
between two assets) leaves every asset either a whole copy or a reference
with a confirmed original. A copy left behind by a run stopped between the two
shows up in `eidetic verify` as `LEFTOVER`, and the next `--drop-copies`
deletes it after the same re-hash. Asset ids, embeddings, faces, persons,
thumbnails and playback copies stay. A reel project whose slots name the
deleted copies finds their originals from the asset ids when it is edited or
rendered. `--drop-copies --dry-run` lists what would go (`WOULD DROP`) and
the bytes freed, without hashing or deleting anything, though the link step
still runs and records locations. The first run reads every file twice, once
to link and once before its copy goes, so on a few hundred GB on an external
disk plan for hours.

**Offline.** An original is readable when its root is there now (checked
live: the directory exists and is not empty) and its file still has the size
and mtime it was hashed at, so an edited file is never served under the old
asset, even before a rescan. Otherwise the asset is offline:

- `search` and the viewer still list it, from its thumbnail, marked offline
  (`--json` and MCP `search_library` carry an `offline` key; `--fields offline`
  gives its root). That mark is what the last rescan and the roots mounted now
  say: a file changed or deleted since the last rescan is not marked until the
  next one, and is caught only when something below opens it.
- Reels never plan it, and edit swaps never pick it; the plan notes how many
  assets were left out, and so does the error when that leaves no footage.
- `/raw`, WebDAV, the face crops not made yet and the reel page's slot frames
  answer 503 `offline: <root> is not available (not mounted?); mount it and run
  eidetic rescan` (or say the file changed or was not found, and to run
  `eidetic rescan`). The reel and slot pages show that message where the
  slot's frame would be; a photo slot with a thumbnail keeps showing it.
  `/play` still plays the browser copy, which lives in the library directory.
- `stats` and `verify` print one offline count, labelled the same: referenced
  assets with no present location, including those with no known file at all
  (the old asset of a file edited in place). MCP `library_stats` and a
  rescan's per-root count use the same rule.
- A render of a project with an offline slot is refused naming the slot. An
  edit keeps the slot with a note, and refuses only an op that has to read it
  (a video retime, a cutout check). OTIO exports keep its last path.
- `thumbnail`, `faces`, `transcode`, `transcribe` and `embed` skip offline
  assets, and ones with no known file, with a count; they are not failures.
- MCP `preview_sheet` cannot show files inside a root yet, and says so.

Keep mount points empty: an unmounted mount point that still holds stray
files (`.Trash`, `lost+found`) looks mounted, so a rescan marks its files
missing (offline, never deleted; they come back on the next rescan with the
disk mounted). Checking a root waits at most 5 s, but opening a file on a dead
network mount can still wait for the kernel's timeout. Sidecar files such as
Apple's `*.aae` are best excluded; they are not media and get sniffed again on
every rescan.

## Configuration

All settings have sensible defaults (`~/.cache/eidetic/`). Override with environment variables:

| Variable | Default | Description |
|---|---|---|
| `EIDETIC_DATABASE_PATH` | `~/.cache/eidetic/eidetic.db` | SQLite database file. Created on first run; no server process. |
| `EIDETIC_LIBRARY_DIR` | `~/.cache/eidetic/library` | Content-addressable file store |
| `EIDETIC_MODELS_CACHE` | `~/.cache/eidetic/models` | SigLIP 2 ONNX model cache |
| `EIDETIC_CACHE_DIR` | `~/.cache/eidetic` | Render scratch space. Each render works in its own `render/reel-*` directory here (the per-slot H.264 segments and, with music, the silent join before the mux) and removes it when it ends. An effects-engine render writes 10-bit ProRes segments instead, several times larger (a minute at 1080x1920 is over a gigabyte), plus a silent intermediate, and composes in a `render/comp-*` directory beside them while it runs; a failed one keeps that composition, named in the error (one stopped with Ctrl-C does not). The only other thing Eidetic keeps there is the optional effects engine in `engine/`, written by `eidetic engine install` ([below](#effects-engine-optional)); by default it is the same directory as the library and database. Contact sheets (the MCP `preview` tool) grab their frames in a `render/preview-*` directory here too. A render killed outright (SIGKILL, a crash) can leave a `render/reel-*`, `render/comp-*` or `render/preview-*` directory behind; all are safe to delete. With the three paths above set and no home directory, it falls back to `eidetic-<uid>` in the system temp directory. |
| `EIDETIC_LOG` | `info,ort=error` | Log level (trace/debug/info/warn/error). `ort=error` mutes ONNX Runtime's non-actionable noise — CoreML graph partitioning, and the per-initializer warnings some model exports emit. Real ort failures still surface. |
| `EIDETIC_MODEL` | `so400m` | SigLIP 2 variant: `so400m` (1152-dim, 4.3 GiB download, best retrieval and orientation detection; [ADR-0007](docs/adr/0007-embedding-model-so400m.md)), `large` (1024-dim, 3.3 GiB), or `base` (768-dim, 1.4 GiB, about 3.5x cheaper per image: pick it on a CPU-only machine). Unknown values are rejected rather than silently falling back. Each variant's files come from a pinned HuggingFace commit, and embeddings are keyed by `<variant>@<commit>` ([ADR-0013](docs/adr/0013-pinned-siglip-revisions.md)). After changing this, or after upgrading from a build that predates pinning, `eidetic embed` re-embeds the whole library under the new id. Rows from another id stay on disk but never rank until each asset's re-embed replaces them; if nothing matches the active id yet, search errors loudly instead of returning empty results. |
| `EIDETIC_ACCELERATOR` | _unset_ (= CPU) | ONNX Runtime execution provider: `cpu`, `cuda`, or `coreml`. `cuda` needs a build with `--features cuda` plus an ONNX Runtime ≥ 1.27 CUDA build at runtime (see [ADR-0006](docs/adr/0006-gpu-execution-provider.md)). CoreML is macOS-only and **does not currently accelerate this workload** — see "Why CoreML is opt-in" below. |
| `EIDETIC_FACE_MODEL` | `auraface` | Face detection/recognition pair: `auraface` (YuNet + AuraFace, 512-dim), `sface` (smaller, 128-dim), or `buffalo_l` (InsightFace, **non-commercial weights**). Face rows and detection runs are keyed by model, so switching re-queues face work for the new pair. |
| `EIDETIC_SPEECH_MODEL` | `small` | Whisper model for `eidetic transcribe` (speech builds): `base`, `small`, or `large-v3-turbo`. Transcript runs are keyed by model, so switching re-transcribes. |
| `EIDETIC_BEAT_TRACKER` | `auto` | Beat tracker for music reels: `auto` (Beat This if built with `downbeats` and its model is already cached and verified, else Ellis; never downloads), `ellis`, or `beat-this` (downloads the pinned ~11 MB model on first use, verifies SHA-256, and errors rather than substituting Ellis). Unknown values are rejected. See [docs/beat-tracking.md](docs/beat-tracking.md). |
| `EIDETIC_BIND` | `127.0.0.1:8080` | `eidetic serve` bind address (same as `--bind`). Non-loopback values are refused without `--expose` — the server has no authentication — and always with `--reel`. |
| `EIDETIC_FFMPEG_PATH` / `EIDETIC_FFPROBE_PATH` | found on `PATH` | Explicit ffmpeg/ffprobe binaries when they aren't on PATH. Point them at the binaries themselves: if a run times out, only the process Eidetic started is killed, so a wrapper script would leave its ffmpeg running. |
| `ORT_DYLIB_PATH` | _unset_ | CUDA builds only: path to an ONNX Runtime ≥ 1.27 CUDA `libonnxruntime.so` loaded at runtime ([ADR-0006](docs/adr/0006-gpu-execution-provider.md)). |

Copy `.env.example` to `.env` and adjust as needed. There is no config file; env vars are the only configuration layer for now.

### Why CoreML is opt-in

CoreML EP is wired up via `ort 2.0.0-rc.12` and registers correctly on macOS, but in practice it does not accelerate SigLIP 2 inference on Apple Silicon (M1 Pro tested). Per-image vision-encoder benchmarks via Python `onnxruntime`:

| Model preprocessing | CPU EP | CoreML EP |
|---|---|---|
| As-shipped from `onnx-community` | **148 ms/img** | 265 ms/img |
| With `onnxruntime.transformers.optimizer` fusions | 151 ms/img | 231 ms/img |

End-to-end COCO 5K eval (Rust): CPU 35 min, CoreML 2.36× slower. Recall@1, R@5, R@10 are bit-identical between the two, so accuracy is not the issue.

Why this is happening (all documented unfixed bugs):

- The `onnx-community` SigLIP 2 export uses `auto_pad=SAME_LOWER` on the patch-embedding Conv. CoreML's `MLProgram` compiler refuses to compile this op ([apple/coremltools#2127](https://github.com/apple/coremltools/issues/2127), open since Jan 2024). The legacy `NeuralNetwork` format compiles, but fragments the graph into ~95 CoreML subgraphs that never reach ANE.
- fp16 model weights produce slightly faster CoreML execution, but ort's optimizer crashes on `SimplifiedLayerNormFusion` for fp16 transformers ([microsoft/onnxruntime#25824](https://github.com/microsoft/onnxruntime/issues/25824)). Forcing `GraphOptimizationLevel::Level1` works around the crash but fp16 on Apple's CPU is itself slower than fp32 (no native fp16 ALUs).
- ANE never engages even when CoreML runs the fp16 path. Measured 0% utilization, 0 W.

Current behavior: `EIDETIC_ACCELERATOR=coreml` registers the CoreML EP and runs correctly, but for typical workloads (importing a photo library, ad-hoc searches) you should leave the variable unset and use CPU. The flag and the wiring are kept so that future ort releases or alternate ONNX exports of SigLIP 2 don't require a code change.

## Database

Embedded SQLite — a single file at `~/.cache/eidetic/eidetic.db` (override with `EIDETIC_DATABASE_PATH`). No server, no Docker, no connection string. SQLite is compiled into the binary; the file is created on first run.

```bash
# Inspect it with the standard CLI
sqlite3 ~/.cache/eidetic/eidetic.db '.tables'

# Back it up (safe while eidetic is running)
sqlite3 ~/.cache/eidetic/eidetic.db ".backup '/tmp/eidetic-backup.db'"

# Wipe everything and start fresh
rm ~/.cache/eidetic/eidetic.db*
```

Migrations run automatically on every `eidetic` startup that opens the database. They are idempotent and safe to run repeatedly.

Embeddings live in their own `embeddings` table as raw f32 blobs, and search is **exact** brute-force cosine computed in-process — 100% recall, no ANN index to tune. See [ADR-0005](docs/adr/0005-vector-storage-sqlite.md) for why, and for the escalation path if a library ever outgrows it.

## System dependencies

Eidetic uses `libheif` to decode HEIC/HEIF photos (the format iPhones produce by default). Install it once:

- **macOS:** `brew install libheif`
- **Ubuntu / Debian:** `sudo apt install libheif-dev libheif-plugin-x265 libheif-plugin-libde265`
- **Other Linux:** install the `libheif` development package plus the x265 (encoder) and libde265 (decoder) plugins via your distribution's package manager.

The x265 plugin is only needed if you run the test suite (which encodes synthetic HEIC fixtures at setup). The libde265 plugin is needed any time you decode an existing HEIC file. macOS Homebrew's `libheif` bundles both directly, so no extra step there.

If `libheif` isn't installed, a default-features Eidetic fails at *startup*, not on first HEIC file: the library is linked dynamically, so the loader resolves it before `main` runs and every command — `eidetic --version` included — dies with a dynamic-linker error. This applies to the released Linux/macOS archives too, which ship with HEIC on ([ADR-0009](docs/adr/0009-distribution.md)). Build or download `--no-default-features` if you want a binary with no such requirement (and no HEIC).

Video features (thumbnails, frame embeddings, reels) shell out to **ffmpeg/ffprobe** at runtime — no build dependency at all ([ADR-0011](docs/adr/0011-video-pipeline.md)). Install with `brew install ffmpeg` / `sudo apt install ffmpeg`, or point `EIDETIC_FFMPEG_PATH` / `EIDETIC_FFPROBE_PATH` at binaries elsewhere. Without ffmpeg everything else works; videos import but stay un-thumbnailed and un-searchable until you install it and run `eidetic thumbnail` + `eidetic embed`. HDR video (the HLG every recent iPhone records, or PQ/HDR10) is tone-mapped to SDR wherever it is decoded — thumbnails, embeddings, faces, playback copies, reels and preview sheets — through ffmpeg's `zscale` filter (libzimg; the Homebrew and Debian/Ubuntu builds have it). Without it, HDR stays washed out and one warning says so.

### Effects engine (optional)

Reels with effects ([ADR-0015](docs/adr/0015-hyperframes-engine-and-effects.md)) render through [HyperFrames](https://www.npmjs.com/package/hyperframes), which Eidetic installs only when you ask. Plain cut reels never need it.

It needs **Node.js >= 22.19** with npm. `eidetic engine install` then puts the pinned `hyperframes@0.10.9` (about 113 MB of npm packages, installed with `npm ci --ignore-scripts` from a lockfile built into Eidetic) and a 283 MB headless Chrome under `<EIDETIC_CACHE_DIR>/engine` (default `~/.cache/eidetic/engine`). It refuses a cache dir below a group- or world-writable directory such as `/tmp`, because HyperFrames will not run from one. Every engine process runs with telemetry, update checks and automatic or optional installs turned off, keeps its cache, config, temp files and npm cache inside that directory, and uses the same ffmpeg as Eidetic.

`eidetic engine status` shows the Node, npm, engine and browser it finds, and installs nothing. Deleting `<EIDETIC_CACHE_DIR>/engine` removes all of it.

`--engine auto|ffmpeg|hyperframes` on `eidetic reel` and `eidetic reel edit`, and the `engine` parameter of the MCP `render` tool, pick the renderer. `auto` picks the effects engine for a project with effects and ffmpeg for everything else; `ffmpeg` is refused for a project with effects, naming them. `hyperframes` renders the same reel through the engine: the same framing, tone map and look, prepared as 10-bit ProRes segments, then every cut, crossfade, dip, slide and whip drawn with ffmpeg xfade's own formulas (and every flash with the same `strength × (1 − t/fade)` white layer the ffmpeg engine overlays on the incoming shot), the picture's tail fade (with music) drawn the way ffmpeg's `fade` draws it, the effects over them, then the same music fade and project tag. Without the engine installed it fails at once, naming `eidetic engine install`. It refuses a transition longer than the shot it enters (ffmpeg nests two joints there) and names `--engine ffmpeg`, or, for a project with effects, says to shorten the transition.

Effects are built in; today there are six. `freeze-title` ends the reel: it goes on the reel's last slot only (any slot after it would cut away from a held ending, so an edit that moves it off the end is refused; dropping the slots after it is fine), cover-framed, 1–12 s. For the slot's last `hold` seconds (1–3, default 1.5, after the transition into the slot) the footage freezes on one frame, a white flash marks the freeze, the title (`text`, 1–24 characters, upper-case, in `colour`) rises in behind the person matted from that one frame, and an optional `subtitle` (up to 30 characters, in `accent`, `#ffd166` by default) fades in at the bottom of the safe zone, over the person. Both lines are sized from their length and the frame's width, so a long title shrinks instead of wrapping or leaving the frame. Its check is text-behind-subject's (one person, room above the head, a calm band) run on the freeze frame alone, at add, at a params change, a swap, retime or rotate of its slot, and again at render: `eidetic reel edit reel.eidetic.json --add-effect freeze-title 12 12 '{"text":"Goa","subtitle":"March 2026"}'`. `punch-in` zooms the footage of a run of 1–16 slots (30 s at most) in on the music's beats between the cuts: `style` `pulse` (the default) zooms in over 0.06 s on each hit and eases back out before the next, `punch` snaps in and holds, then snaps back out; `scale` runs 1.04–1.30 (default 1.12); `every` puts a hit on every 1st, 2nd (the default) or 4th beat after each slot's cut, never on the cut itself or in a slot's last 0.15 s. A video slot with face data zooms about the face, anything else about the frame's centre. The hits come from the project's beat grid, so it needs a reel planned with music, and an edit that would leave its range with no hit at all is refused with each slot's count of beats; they are not stored, so a retime, drop or reorder moves them on the next render: `eidetic reel edit reel.eidetic.json --add-effect punch-in 6 9 '{"style":"punch","every":2}'`. `subject-pop` keeps the person in a single cover-framed slot of 1–8 s as filmed while the background behind them blurs, turns grey or dims (`background`: `blur`, the default, `mono` or `dim`; `amount` 0–1, default 0.6), fading in just after the slot opens. ffmpeg treats a copy of the slot's segment and the person's cutout sits on top, so where the matte is soft (hair) a faint halo can show. It needs one person who does not fill the frame: adding it, changing its params, or a swap, retime or rotate of its slot mattes a few frames and refuses naming the frame, the person's share of it and the limit, and the render checks every frame. Like text-behind-subject it refuses a slot that is not cover-framed: `eidetic reel edit reel.eidetic.json --add-effect subject-pop 5 5 '{"background":"mono","amount":0.8}'`. `text-behind-subject` sets one line of heavy capitals (up to 16, plus an optional `kicker` line above, in `colour`, white by default) behind the person in a single cover-framed slot of 1.5–6 s: the letters rise into place, the head covers their lower part, and they sink away just before the slot ends. It needs a person whose head leaves room under the top of the safe zone and a calm band (sky, a plain wall) where the letters go, so adding it, changing its params, or a swap, retime or rotate of its slot mattes a few frames of the slot and refuses with what was measured and the limit (no person, the head too close to the top, a busy background, a head that moves too much), and the render checks every frame and fails naming the slot. It refuses a pad- or blur-framed slot (`--frame pad`, auto on a landscape reel, auto on a clip without face data, scenic photos): plan with `--frame cover`. The person-matte model (~176 MB) is downloaded the first time: `eidetic reel edit reel.eidetic.json --add-effect text-behind-subject 5 5 '{"text":"Ladakh","kicker":"July 2026"}'`. `shape-split` is a covering effect for drops: over a run of 3–10 short slots (0.25–3 s each, 10 s at most), each slot after the first opens on its own beat as a geometric panel over the ones already showing (a wedge, slanted slices, a shatter from the centre, an iris), with a white stroke along each new split; slices and shatters turn so a video slot's detected face stays inside its shape, and the render's notes say when no arrangement can (photos and clips turned a quarter are not placed and get no note). The transitions inside its range must be cuts (the shapes are the joints), every slot in it plays until later shapes have opened over it in full (holding its last frame when the footage runs out), and `shapes` picks the shapes, else the seed does: `eidetic reel edit reel.eidetic.json --add-effect shape-split 4 8 '{"shapes":["wedge","slice","slice","iris"]}'`. `title` is bold text (and an optional subtitle in an accent colour) over a run of 1.5–12 s of slots, words rising in from a clipped line and leaving just before the range ends, over a dark gradient for legibility and inside the safe zone platform buttons leave free. It draws in the bundled Inter font only, so text outside Latin, Greek and Cyrillic (Devanagari, CJK, emoji) is refused. Add one with `eidetic reel edit reel.eidetic.json --add-effect title 1 2 '{"text":"Kashmir","subtitle":"Winter 2026","position":"top"}'` (slot numbers from the cut list; `--set-effect-params N PARAMS` and `--remove-effect N` change it, `--effect-seed` seeds the ones a call adds), or over MCP with `edit_reel`'s `add_effect` op (`list_effects` gives each effect's params schema). At most one effect covers a slot. An effect stays on its slots through swaps, retimes and transitions; a drop shrinks its range, dropping all of its slots removes it (the edit says so), and a reorder that would split a range is refused naming the effect. A project with effects saves as format version 3 (4 with a shape-split, 5 with a text-behind-subject, 6 with a subject-pop, 7 with a punch-in, 8 with a freeze-title or a flash transition), which older builds refuse; one without saves exactly as before. The two engines can still differ by a frame at cuts whose times are not on the 30 fps frame grid: ffmpeg cuts at each segment's real frame count, the engine at the exact start.

A failed engine render leaves any earlier file at the output alone, and keeps what it handed the engine, `<EIDETIC_CACHE_DIR>/render/comp-*` (the page and hard links to its segments), for a look; the error names it, and it is safe to delete. Ctrl-C during an engine render from the CLI kills the engine's processes and publishes nothing. Over MCP, a client that disconnects mid-render leaves the render running until it finishes (it may still publish) or hits its deadline, which kills the whole engine; if the `eidetic mcp` process itself is killed, the engine's processes outlive it.

## Build

```bash
# Install pre-commit hook (runs fmt + clippy on every commit)
./scripts/install-hooks.sh

# Build
cargo build --workspace

# Test (no services required — tests create their own temp SQLite database)
cargo test --workspace
```

### Build features

| Feature | Default | What it does |
|---|---|---|
| `heic` | **on** | HEIC/HEIF decoding via libheif. Needs the libheif C library installed at build time (`libheif-dev` / `libheif-devel`). |
| `cuda` | off | NVIDIA GPU inference via the ONNX Runtime CUDA execution provider. Requires an ONNX Runtime ≥ 1.27 CUDA build supplied at runtime through `ORT_DYLIB_PATH`, plus CUDA 13 + cuDNN 9 on the host. See [ADR-0006](docs/adr/0006-gpu-execution-provider.md). |
| `speech` | off | Speech-to-text over video audio via whisper.cpp (`eidetic transcribe` + spoken-word search). Off by default because whisper-rs compiles C through cmake, which is a heavier build dependency than the libheif linkage `heic` already brings in. Model (~466 MB, `EIDETIC_SPEECH_MODEL`: `base`, `small` default, `large-v3-turbo`) downloads on first run. |
| `downbeats` | off | Beat and downbeat inference with Beat This! (ISMIR 2024) via the `beat-this` crate, run on the same ONNX Runtime as the other models. The crate pulls `rten`, `symphonia` and `rubato` in unconditionally (pure Rust, unused at runtime here), so this costs compile time only. Model files download only when `EIDETIC_BEAT_TRACKER=beat-this` is set. See [docs/beat-tracking.md](docs/beat-tracking.md). |
| `speech-cuda` | off | `speech` with whisper.cpp's CUDA kernels — GPU transcription. Needs nvcc at build time with a host compiler your CUDA toolkit supports: nvcc 12.9 cannot parse gcc 16 headers (Fedora 44+), so install a compat gcc (`sudo dnf install gcc14-c++`) and build with `CUDAHOSTCXX=$(which g++-14)`, or use a CUDA 13 toolkit. |

```bash
# Default: HEIC support, CPU inference. Needs libheif installed.
cargo build --release -p eidetic-cli

# No system dependencies at all — pure-Rust decoders only (no HEIC).
cargo build --release -p eidetic-cli --no-default-features

# GPU build
cargo build --release -p eidetic-cli --features cuda
```

### Running the GPU build

A `cuda` build loads ONNX Runtime dynamically and refuses to start without `ORT_DYLIB_PATH` (otherwise ort would silently download a CPU-only runtime). Verified working recipe on an RTX 5070 Ti (Blackwell, sm_120):

```bash
# One-time: fetch an ORT >= 1.27 CUDA build and cuDNN 9 (no login needed)
D=~/.cache/eidetic/ort && mkdir -p $D && cd $D
curl -LO https://github.com/microsoft/onnxruntime/releases/download/v1.29.0/onnxruntime-linux-x64-gpu_cuda12-1.29.0.tgz
curl -LO https://developer.download.nvidia.com/compute/cudnn/redist/cudnn/linux-x86_64/cudnn-linux-x86_64-9.25.0.15_cuda12-archive.tar.xz
tar xzf onnxruntime-*.tgz && tar xJf cudnn-*.tar.xz

# Every run
export ORT_DYLIB_PATH=$D/onnxruntime-linux-x64-gpu_cuda12-1.29.0/lib/libonnxruntime.so
export LD_LIBRARY_PATH=$D/onnxruntime-linux-x64-gpu_cuda12-1.29.0/lib:$D/cudnn-linux-x86_64-9.25.0.15_cuda12-archive/lib
EIDETIC_ACCELERATOR=cuda eidetic embed
```

Measured on the RTX 5070 Ti: embedding CPU time drops ~22× (133 s → 6 s of CPU work for an 80-asset library); embeddings are bit-identical in ranking to the CPU path.

HEIC is on by default because it is the primary format for iPhone photos and libheif is the mature, correct decoder for it (LGPL, so linking it from this MIT/Apache codebase is distribution-clean). The trade-off is a system dependency; `--no-default-features` drops it entirely at the cost of HEIC support. See [ADR-0008](docs/adr/0008-heic-decode.md).

## Documentation

- [`AGENTS.md`](AGENTS.md): context for AI agents working on this codebase
- [`docs/adr/`](docs/adr/): architecture decisions
- [`docs/footage-source.md`](docs/footage-source.md): how reels tell the owner's own footage from received footage, the exposure check, and the camera backfill
- [`docs/screen.md`](docs/screen.md): the opt-in local vision screen, what it sends where (loopback only), its cost, and how reels use its flags
- [`goals.md`](goals.md): what this project is and isn't

## Acknowledgments

Geographic data © [GeoNames](https://www.geonames.org/), licensed under
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). Used for the
offline reverse geocoding that populates the place columns during import.

Downbeat inference (`downbeats` builds) uses Beat This! by Francesco
Foscarin, Jan Schlüter and Gerhard Widmer (ISMIR 2024), through
[beat-this-rs](https://github.com/danigb/beat-this-rs) by danigb (MIT). The
ONNX models are fetched from a pinned beat-this-rs commit and are not
redistributed here.

Effects draw their text in [Inter](https://github.com/rsms/inter) 4.1 by The
Inter Project Authors, licensed under the SIL Open Font License 1.1. The font
is bundled in the binary; its licence is at
[`crates/eidetic-render/fonts/Inter-LICENSE.txt`](crates/eidetic-render/fonts/Inter-LICENSE.txt).

The text-behind-subject, subject-pop and freeze-title effects cut the person out with the
`u2net_human_seg` model from [U-2-Net](https://github.com/xuebinqin/U-2-Net) by
Xuebin Qin et al. (Apache-2.0), in the ONNX export and with the pre- and
post-processing of [rembg](https://github.com/danielgatis/rembg) by Daniel Gatis
(MIT). The model (~176 MB) is fetched from rembg's `v0.0.0` release the first
time one of them is planned, added or rendered, checked against a pinned size and SHA-256, and is not
redistributed here.

## License

MIT OR Apache-2.0 at your option.

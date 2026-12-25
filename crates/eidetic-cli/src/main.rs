mod dupes;
mod embed;
mod eval;
mod mcp;
mod otio;
mod picker;
mod preview;
mod project;
mod recipe;
mod reel;
mod screen;

use anyhow::Context;
use clap::{Parser, Subcommand};
use eidetic_core::Config;
use eidetic_ingest::ImportOutcome;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{mpsc, oneshot};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "eidetic",
    version,
    about = "Personal media intelligence engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

// One value of this enum exists per process, parsed once; the size skew
// clippy flags (Reel's subcommand + flags) costs nothing worth boxing.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// Compute the SHA-256 hash of a file.
    Hash {
        /// Path to the file.
        path: PathBuf,
    },
    /// Import a file or directory into the library.
    Import {
        /// File or directory to import.
        #[arg(
            required_unless_present = "backfill_camera",
            conflicts_with = "backfill_camera"
        )]
        path: Option<PathBuf>,
        /// Reference the files where they are instead of copying them into
        /// the library. <path> becomes a library root; nothing inside it is
        /// written.
        #[arg(long, conflicts_with = "backfill_camera")]
        in_place: bool,
        /// Skip files or directories matching this glob (`*`, `?`,
        /// case-insensitive; no `/` matches a name anywhere, a pattern with
        /// `/` is anchored at the root). Added to the root's stored
        /// excludes. Repeatable.
        #[arg(long, value_name = "GLOB", requires = "in_place")]
        exclude: Vec<String>,
        /// Replace the root's stored excludes with the given --exclude list
        /// (none clears them).
        #[arg(long, requires = "in_place")]
        replace_excludes: bool,
        /// Import nothing: re-read the container tags of videos already in
        /// the library that have no camera make (imported before videos'
        /// make and model were read) and store their make, model and tags.
        /// Reads the files only; a run that stops resumes where it left off.
        /// A file that is missing (an unmounted drive), offline (referenced
        /// on a root that is not available, or changed since its last
        /// rescan) or unreadable is skipped and counted. Needs ffprobe.
        #[arg(long)]
        backfill_camera: bool,
    },
    /// Re-read library roots: trust files whose size and mtime are
    /// unchanged, re-hash changed ones, import new ones, follow moves, mark
    /// vanished files missing. All roots when none is given.
    Rescan {
        /// A root added with `eidetic import --in-place`.
        root: Option<PathBuf>,
    },
    /// Switch copied assets to originals in place: every photo or video
    /// under <dir> whose bytes are already in the library becomes a
    /// location of that asset (nothing is imported; files that match
    /// nothing are listed). <dir> becomes a library root, or is (or is
    /// inside) one already. Walks like `eidetic rescan`; resumable, and a
    /// second run changes nothing.
    Relink {
        /// The directory holding the originals.
        dir: PathBuf,
        /// Then switch each linked copy asset to its original and delete
        /// its copy in the library, each only after re-hashing the original
        /// and finding the asset's bytes; one that differs keeps its copy.
        /// Thumbnails, playback copies, faces and embeddings stay.
        #[arg(long)]
        drop_copies: bool,
        /// With --drop-copies: list what would be dropped and the bytes
        /// freed, without hashing, switching or deleting anything (the link
        /// step still runs).
        #[arg(long, requires = "drop_copies")]
        dry_run: bool,
    },
    /// Show library statistics.
    Stats,
    /// Generate embeddings for all imported images that don't have one yet.
    /// Video moments also get a motion score measured from decoded frames.
    Embed {
        /// Only measure motion for already-embedded video moments that
        /// have none (embedded before motion scoring existed, or whose
        /// companion frame failed to decode). Needs ffmpeg; loads no model
        /// and changes no embedding. Sequential; --jobs does not apply.
        #[arg(long)]
        backfill_motion: bool,
        /// Only score already-embedded video moments, and photos under a
        /// model with photo thresholds (so400m), for sideways or upside-down
        /// content (a picture on its side or upside down while its metadata
        /// says upright): embedded before the scores existed. Loads the
        /// embedding model, and needs ffmpeg for videos; changes no embedding.
        /// Sequential; --jobs does not apply.
        #[arg(long, conflicts_with = "backfill_motion")]
        backfill_sideways: bool,
        /// Assets decoded at once (photo decoding, scene detection, frame
        /// extraction and motion) while one model embeds them. Defaults to
        /// half the available threads, at most 8. Each worker holds one
        /// full-size picture; scene detection is an ffmpeg decode that uses
        /// several cores itself, so lower it on a small machine. --jobs 1
        /// decodes one asset at a time, in the order of earlier releases; at
        /// most 512 (tokio's blocking thread pool). The backfills stay
        /// sequential.
        #[arg(
            long,
            conflicts_with_all = ["backfill_motion", "backfill_sideways"],
            value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=512),
        )]
        jobs: Option<usize>,
    },
    /// Generate missing thumbnails for previously-imported images.
    Thumbnail,
    /// Screen photos and videos with a vision model on this machine
    /// (Ollama): a 1-10 score, junk flags (screenshot, document, receipt,
    /// app screen, QR code) and private flags (bathroom, medical, nudity,
    /// IDs). Opt-in: nothing is screened unless this command runs.
    ///
    /// Each photo's medium thumbnail, or a numbered grid of 8 frames of
    /// each video, is sent only to the Ollama server at --endpoint, which
    /// must be on this machine; no redirect or proxy is followed, cloud
    /// models are refused, and there is no flag to send media anywhere
    /// else. Plans never place a private-flagged shot and place junk or
    /// low-scored ones last; an exact swap still places one, marked. An
    /// asset already screened by the same model digest is skipped, so a
    /// stopped run resumes. A wrong mark is found with --flagged and
    /// cleared with --clear; neither needs the server. See docs/screen.md.
    Screen {
        /// Record that you looked at these assets and the screen's mark is
        /// wrong: plans, swaps, the slot picker, search and preview sheets
        /// treat them as unscreened, and later runs leave them alone, under
        /// a new model digest too. Each REF is an id, content hash, storage
        /// path, or an unambiguous original filename; one bad REF changes
        /// nothing.
        #[arg(
            long,
            num_args = 1..,
            value_name = "REF",
            conflicts_with_all = ["recheck", "flagged", "model", "endpoint", "jobs", "timeout"],
        )]
        clear: Vec<String>,
        /// Take a clearing back: the screen's earlier mark applies again
        /// and the next run screens these assets again. REFs as for --clear.
        #[arg(
            long,
            num_args = 1..,
            value_name = "REF",
            conflicts_with_all = ["flagged", "model", "endpoint", "jobs", "timeout"],
        )]
        recheck: Vec<String>,
        /// List the assets the screen marked (private, junk or low score)
        /// and the ones you cleared, with the model's reason. Sends
        /// nothing anywhere.
        #[arg(long, conflicts_with_all = ["model", "endpoint", "jobs", "timeout"])]
        flagged: bool,
        /// The Ollama model to screen with (`ollama pull <model>` first).
        #[arg(long, default_value = "gemma4:12b")]
        model: String,
        /// The Ollama server: [http://]HOST[:PORT], HOST localhost,
        /// 127.0.0.1 or [::1]. Anything else is refused.
        #[arg(long, default_value = "http://127.0.0.1:11434")]
        endpoint: String,
        /// Assets in flight at once. Above 1 only helps when Ollama runs
        /// requests in parallel (OLLAMA_NUM_PARALLEL) or video frames are
        /// slow to decode.
        #[arg(
            long,
            default_value_t = 1,
            value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=8),
        )]
        jobs: usize,
        /// Seconds one screen request may take, the model's first load
        /// included. Three failed requests in a row stop the run.
        #[arg(
            long,
            default_value_t = 120,
            value_parser = clap::value_parser!(u64).range(1..=3600),
        )]
        timeout: u64,
    },
    /// Detect and group faces in imported images.
    ///
    /// Runs detection over images not yet scanned, then clusters: each new face
    /// joins an existing person if it is close enough, and the remaining
    /// unassigned faces are grouped into new candidate people.
    Faces {
        /// Skip detection and only re-run clustering over stored faces.
        #[arg(long)]
        cluster_only: bool,
    },
    /// List grouped people and their face counts.
    Persons,
    /// Give a person a name, so their faces stop being an unnamed candidate.
    NamePerson {
        /// Person UUID, as shown by `eidetic persons`.
        id: String,
        /// The name to assign.
        name: String,
    },
    /// Start the HTTP server (localhost-bound).
    Serve {
        /// Address to bind. Defaults to 127.0.0.1:8080.
        /// Override via --bind or EIDETIC_BIND env var.
        #[arg(long)]
        bind: Option<String>,
        /// Allow binding a non-loopback address. The server has no
        /// authentication: exposing it means anyone who can reach the port
        /// gets the whole library — originals, faces, locations, WebDAV.
        #[arg(long)]
        expose: bool,
        /// Also serve a page at /reel for this reel project file
        /// (reel.eidetic.json): pick replacement clips for its slots,
        /// save them to the file, and render a preview. It saves edits
        /// without authentication, so it binds loopback only.
        #[arg(long, value_name = "PROJECT")]
        reel: Option<PathBuf>,
    },
    /// Run COCO 5K (Karpathy) text-to-image retrieval eval. Bypasses the
    /// library entirely; embeds images and captions in-memory.
    Eval {
        /// Path to the COCO captions CSV (e.g. test_5k_mscoco_2014.csv).
        #[arg(long)]
        coco_csv: PathBuf,
        /// Directory containing the COCO images named per the CSV.
        #[arg(long)]
        coco_images: PathBuf,
        /// Limit to first N images for fast iteration. Omit for full 5K.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Search the library by natural-language description.
    Search {
        /// The text query, e.g. "dog on beach".
        query: String,

        /// Maximum number of results to return.
        #[arg(long, default_value = "10")]
        limit: u32,

        /// Comma-separated fields to include in output.
        /// Valid: path, score, date, make, model, lat, lon, mime, ts,
        /// speech, offline, screen (the local screen's mark, e.g.
        /// `junk: receipt` or `screen 7/10`; empty when not screened).
        /// Defaults to path-only when omitted.
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,

        /// Output results as a JSON array with all fields.
        #[arg(long)]
        json: bool,

        /// Only assets containing this (named) person.
        #[arg(long)]
        person: Option<String>,

        #[command(flatten)]
        scope: ScopeArgs,

        /// Only this kind of asset: image or video.
        #[arg(long)]
        kind: Option<String>,
    },
    /// Cut a short reel from the library for a prompt (needs ffmpeg).
    /// Every render writes a project file next to the output; `reel edit`
    /// mutates it.
    ///
    /// --after, --before and --place limit every search the plan makes,
    /// the prompt's or each recipe section's (with the section's own kind
    /// and person). The scope is saved in the project file; a query swap
    /// (`reel edit --swap N "query"`) searches within it, and an exact swap
    /// may name a clip outside it.
    ///
    /// Footage received from someone else (messenger forwards, downloads:
    /// see docs/footage-source.md) is placed only after every unused camera
    /// or unknown-source shot, and frames mostly near black or blown out
    /// after every other shot apart from screened-down ones (below); the
    /// cut list marks each one that is still
    /// used. Swaps and voiceover reels ignore both.
    ///
    /// Once `eidetic screen` has run, a shot it flagged private is never
    /// placed, and one it flagged as junk or scored 3 or less only after
    /// every other unused shot, received and clipped ones included. A query
    /// swap never brings a private one in; an exact swap places what it
    /// names and says it is flagged. Unscreened shots are planned as before.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Reel {
        #[command(subcommand)]
        action: Option<ReelAction>,

        #[command(flatten)]
        scope: ScopeArgs,

        /// What the reel is about, e.g. "sunset at the beach". Not used with
        /// --recipe, whose sections carry their own queries.
        #[arg(required_unless_present = "recipe", conflicts_with = "recipe")]
        prompt: Option<String>,

        /// Plan from a reel recipe (a JSON file, e.g. recipes/trip-montage.json):
        /// its sections choose the opening, calm, drop and closing shots.
        /// See docs/recipes/README.md.
        #[arg(long, value_name = "FILE")]
        recipe: Option<PathBuf>,

        /// A recipe parameter: --param place=Rishikesh. Repeatable. It only
        /// fills the recipe's text; --place limits what the searches find.
        #[arg(long = "param", value_name = "NAME=VALUE", requires = "recipe")]
        params: Vec<String>,

        /// Target length in seconds.
        #[arg(long, default_value = "30")]
        duration: f64,

        /// Output file. Refuses to overwrite an existing file.
        #[arg(long, short, default_value = "reel.mp4")]
        output: PathBuf,

        /// Output frame size, WIDTHxHEIGHT. Overrides a recipe's orientation
        /// (with a note); without it the recipe's orientation decides
        /// [default: 1920x1080]
        #[arg(long, value_name = "WIDTHxHEIGHT")]
        size: Option<String>,

        /// Music track to cut to: beats are detected and cuts land on them;
        /// the audio is laid under the reel with a fade-out.
        #[arg(long)]
        audio: Option<PathBuf>,

        /// Where in --audio the reel's music starts: seconds, or auto (the
        /// default), which starts on the bar line that puts the track's first
        /// long high-energy section about a third of the way into the reel —
        /// most songs spend their first half minute on an intro. 0 = the top.
        #[arg(long, value_name = "SECS|auto", requires = "audio", value_parser = parse_audio_start)]
        audio_start: Option<AudioStart>,

        /// Vertical 1080x1920 — the Instagram/Shorts format. Overrides
        /// --size and a recipe's orientation. Framing defaults to auto: see
        /// --frame.
        #[arg(long)]
        portrait: bool,

        /// One colour grade over every shot: natural (default), vivid, warm,
        /// cool, film or mono. Overrides a recipe's look.
        #[arg(long, value_parser = reel::Look::parse)]
        look: Option<reel::Look>,

        /// Framing style: auto (on portrait output, faces → follow them with
        /// a cover-crop, scenic shots → fit over a blurred backdrop;
        /// landscape output pads), cover, blur, pad.
        ///
        /// Whatever the style, the planner prefers shots that fill the
        /// frame: a shot that would render letterboxed or pillarboxed (a
        /// landscape shot fitted into a portrait reel, or the reverse)
        /// waits until no other unused shot that fills it is left, apart
        /// from shots in doubt of being sideways, received footage, clipped
        /// frames and shots the screen flagged as junk or scored low, which
        /// come after it. The cut list marks it. Voiceover reels do not apply this preference;
        /// there the mark only reports framing. Only orientation counts.
        /// Under cover only faceless photos in music and recipe reels,
        /// which are always fitted over a blurred backdrop, can still
        /// letterbox.
        #[arg(long, default_value = "auto")]
        frame: String,

        /// Also export the timeline for an NLE: `--export otio` writes
        /// <output>.otio (opens in Kdenlive 25.04+ / Resolve 18.5+).
        #[arg(long, value_name = "FORMAT")]
        export: Option<String>,

        /// Blur floor (Laplacian variance at 640px): candidates whose
        /// matched frame or photo scores below this never enter the reel.
        /// The same decode scores exposure: a frame mostly near black (with
        /// no lights in it) or blown out to white is placed only after every
        /// other unused shot apart from ones `eidetic screen` deferred, and
        /// the cut list marks it. 0 disables both.
        #[arg(long, default_value_t = reel::MIN_SHARPNESS)]
        min_sharpness: f64,

        /// Cut N candidate reels instead of one — different shot pools and
        /// transition styles, rendered as half-resolution previews
        /// (reel.v1.preview.mp4 …). Pick with your eyes, then render the
        /// winner full-res: `eidetic reel edit reel.v2.eidetic.json`.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=9))]
        variations: u32,

        /// Renderer: auto (hyperframes when the project has effects, else
        /// ffmpeg), ffmpeg, or hyperframes (the optional effects engine;
        /// needs `eidetic engine install`). A recipe's effects are placed
        /// only under auto or hyperframes; ffmpeg plans it without them.
        #[arg(long, default_value = "auto", value_parser = reel::Engine::parse)]
        engine: reel::Engine,

        /// Print the cut list without rendering.
        #[arg(long)]
        dry_run: bool,
    },
    /// Generate browser-playable copies of videos whose codec or container
    /// a browser can't stream (needs ffmpeg). Originals are never modified.
    Transcode,
    /// Transcribe speech in videos so search can find spoken words
    /// (needs a build with --features speech, plus ffmpeg).
    Transcribe,
    /// Report perceptual duplicates: re-exported photos and re-encoded or
    /// truncated copies of videos. Reporting only — nothing is deleted.
    Dupes {
        /// Similarity floor for photos; videos shift by the same amount from
        /// their own default. Defaults are the active model's (base 0.985,
        /// so400m 0.995).
        #[arg(long)]
        threshold: Option<f32>,
    },
    /// Remove assets from the library: the database rows, the stored
    /// original, thumbnails, playback copies and face crops. An original
    /// referenced in place inside a library root is never deleted. Without
    /// --force this only prints what would be removed.
    Rm {
        /// Asset references: id, content hash, storage path, or an
        /// unambiguous original filename.
        refs: Vec<String>,

        /// Actually delete. The default is a dry run.
        #[arg(long)]
        force: bool,
    },
    /// Verify library integrity: re-hash every stored original against the
    /// database and report corruption, missing files and orphans. Files
    /// referenced in place are reported CHANGED (and that location is
    /// dropped from the database) or OFFLINE (and that location is marked
    /// missing until a rescan sees the file again); nothing inside a root is
    /// written.
    Verify,
    /// Serve the library to an AI agent over MCP on stdio (goals-v0.8.md).
    /// By default tools return metadata only — paths, timecodes, scores,
    /// transcripts — never pixels. Register in Claude Code with:
    ///   claude mcp add eidetic -- eidetic mcp
    Mcp {
        /// Privacy opt-in: expose the preview_sheet tool, which returns a
        /// JPEG contact sheet of a reel's slots (real frames from your
        /// photos and videos) to the connected model. With a cloud client
        /// those pixels go to its provider. Off by default; without this
        /// flag the tool is not listed and refuses to run.
        #[arg(long)]
        allow_previews: bool,
    },
    /// Install or inspect the optional effects engine (HyperFrames,
    /// ADR-0015). Plain reels never need it.
    Engine {
        #[command(subcommand)]
        action: EngineAction,
    },
}

/// The date window and place `search` and `reel` limit their searches to
/// (see [`project::Scope`]).
#[derive(clap::Args)]
struct ScopeArgs {
    /// Only assets taken on/after this date (YYYY-MM-DD).
    #[arg(long)]
    after: Option<String>,

    /// Only assets taken before this date (YYYY-MM-DD, exclusive).
    #[arg(long)]
    before: Option<String>,

    /// Only assets whose place/state/country matches this substring.
    #[arg(long)]
    place: Option<String>,
}

impl ScopeArgs {
    fn parse(self) -> anyhow::Result<project::Scope> {
        project::Scope::parse(
            self.after.as_deref(),
            self.before.as_deref(),
            self.place,
            "--",
        )
    }
}

#[derive(Subcommand)]
enum EngineAction {
    /// Install the pinned HyperFrames and its headless Chrome under
    /// <EIDETIC_CACHE_DIR>/engine. Needs Node.js >= 22.19 with npm.
    Install,
    /// Show Node.js, npm, the engine and its browser. Installs nothing.
    Status,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // parsed once per run
enum ReelAction {
    /// Check a reel recipe without planning anything: no model, no library.
    /// Prints its sections (with --param values filled in) or every problem
    /// found, by where it is in the file.
    CheckRecipe {
        /// The recipe file.
        recipe: PathBuf,
        /// A parameter value to fill in: --param place=Rishikesh. Repeatable.
        #[arg(long = "param", value_name = "NAME=VALUE")]
        params: Vec<String>,
    },
    /// Edit a reel project file and re-render it. All slot numbers refer
    /// to the cut list as last printed (1-based); when several ops are
    /// combined in one call they are resolved against that same numbering,
    /// then applied as pin/unpin → retime → transition → swap → rotate →
    /// drop → reorder. A transition belongs to its shot and moves with it on
    /// --reorder; to set the joint into a NEW position, reorder first and
    /// transition in a second edit. Effect edits use the same slot numbers;
    /// effect ranges then follow --drop (an effect whose slots are all
    /// dropped is removed) and --reorder (refused if it would split one).
    Edit {
        /// The project file a previous render wrote (reel.eidetic.json).
        project: PathBuf,

        /// Replace slot N's footage, keeping its length so beat sync
        /// survives. Repeatable, one per slot; refuses pinned slots.
        /// --swap 4 IMG_2201@0:12.5 places that clip from that in-point;
        /// --swap 4 @3.5 moves slot 4's own in-point (a slip, nothing else
        /// changes); --swap 4 "the waterfall" searches. The value is read
        /// as: @TIME = a slip; CLIP@TIME (CLIP without spaces) = that clip;
        /// a word without spaces that names a clip in the library = that
        /// clip from 0; anything else = a search. CLIP is an asset id, a
        /// hash prefix (8+ hex digits), a storage path or an original
        /// filename (any case, extension optional); name a file with spaces
        /// in its name by id or hash. TIME is seconds (12.5) or m:ss(.s);
        /// photos take none. A search stays within the project's scope,
        /// avoids repeats, never takes a shot `eidetic screen` flagged
        /// private and takes only a clip long enough for the slot (refused
        /// when every match is shorter); an exact clip is placed as asked,
        /// even outside the scope or flagged by the screen (a note says
        /// so), and refused (with the latest in-point) if the slot's length
        /// does not fit in it.
        #[arg(long, num_args = 2, value_names = ["SLOT", "QUERY|CLIP@TIME|@TIME"])]
        swap: Vec<String>,

        /// Remove slot N (later cuts move earlier). Repeatable. Refuses
        /// pinned slots.
        #[arg(long)]
        drop: Vec<usize>,

        /// Pin slot N: --swap and --drop refuse to touch it. Repeatable.
        #[arg(long)]
        pin: Vec<usize>,

        /// Unpin slot N. Repeatable.
        #[arg(long)]
        unpin: Vec<usize>,

        /// Set slot N's length in seconds (0.3 or more): --retime N 2.5.
        /// Repeatable. A video slot must hold the new length from its
        /// in-point: a retime past the end of its clip is refused, naming
        /// the clip's length and the longest retime that fits. A slot a
        /// --swap in the same edit replaces is checked by that swap against
        /// its new clip instead.
        #[arg(long, num_args = 2, value_names = ["SLOT", "SECS"])]
        retime: Vec<String>,

        /// Set the transition INTO slot N: --transition N crossfade.
        /// Styles: cut, crossfade, dip, slide, whip — optionally with
        /// :secs (e.g. crossfade:0.8) — and flash, a cut under a white
        /// flash: flash, flash:FADE or flash:FADE:STRENGTH (fade 0.1-0.6 s,
        /// default 0.3; strength 0.1-1.0, default 0.6). Repeatable.
        /// Whichever shot ends up first has no joint, so its transition is
        /// ignored.
        #[arg(long, num_args = 2, value_names = ["SLOT", "STYLE"])]
        transition: Vec<String>,

        /// Turn slot N's picture clockwise: --rotate N 90. Degrees are 0,
        /// 90, 180, 270 or -90 (counter-clockwise); 0 undoes an earlier
        /// turn. For clips whose content is sideways although the player
        /// shows them upright (filmed with orientation lock on). Repeatable.
        #[arg(long, num_args = 2, value_names = ["SLOT", "DEGREES"], allow_hyphen_values = true)]
        rotate: Vec<String>,

        /// Grade the whole reel: natural, vivid, warm, cool, film or mono.
        #[arg(long, value_parser = reel::Look::parse)]
        look: Option<reel::Look>,

        /// Reorder the (surviving) slots: a comma-separated permutation
        /// using the printed numbers, e.g. --reorder 3,1,2. With --drop,
        /// list every slot not dropped, still by its printed number.
        #[arg(long)]
        reorder: Option<String>,

        /// Put a built-in effect over slots FIRST to LAST with its params
        /// as a JSON object: --add-effect title 2 3 '{"text":"Kashmir",
        /// "subtitle":"2026"}', --add-effect shape-split 4 8 '{}',
        /// --add-effect text-behind-subject 5 5 '{"text":"Ladakh"}',
        /// --add-effect subject-pop 5 5 '{"background":"mono"}', or
        /// --add-effect punch-in 3 6 '{"style":"punch","every":2}'.
        /// Effects: title, shape-split (a covering effect: the slots after
        /// its first must join with cuts), text-behind-subject (one
        /// cover-framed slot with a person in it; its footage is checked
        /// for room above the head before the edit is saved), subject-pop
        /// (one cover-framed slot whose background blurs, greys or dims
        /// behind the person; its footage is checked for one person who
        /// does not fill the frame), punch-in (the footage of 1-16 slots, at
        /// most 30 s, zooms in on the music's beats; needs a reel with
        /// music). At most one effect per slot; the effects engine renders
        /// them. Repeatable.
        #[arg(long, num_args = 4, value_names = ["EFFECT", "FIRST", "LAST", "PARAMS"])]
        add_effect: Vec<String>,

        /// Seed for the effects this call adds (default 0).
        #[arg(long, value_name = "SEED", requires = "add_effect")]
        effect_seed: Option<u32>,

        /// Remove effect N, numbered as under "Effects:" in the cut list.
        /// Repeatable.
        #[arg(long, value_name = "N")]
        remove_effect: Vec<usize>,

        /// Replace effect N's params with a new JSON object:
        /// --set-effect-params 1 '{"text":"Ladakh"}'. Repeatable.
        #[arg(long, num_args = 2, value_names = ["N", "PARAMS"])]
        set_effect_params: Vec<String>,

        /// Render target. Defaults to overwriting the project's own
        /// output; any other existing path is refused.
        #[arg(long, short)]
        output: Option<PathBuf>,

        /// Also export the timeline for an NLE: `--export otio` writes
        /// <output>.otio (opens in Kdenlive 25.04+ / Resolve 18.5+).
        #[arg(long, value_name = "FORMAT")]
        export: Option<String>,

        /// Renderer: auto (hyperframes when the project has effects, else
        /// ffmpeg), ffmpeg (refused for a project with effects), or
        /// hyperframes (the optional effects engine; needs `eidetic engine
        /// install`).
        #[arg(long, default_value = "auto", value_parser = reel::Engine::parse)]
        engine: reel::Engine,

        /// Apply and save the edits and print the new cut list, but skip
        /// the render.
        #[arg(long)]
        dry_run: bool,
    },
}

/// Validate --export and hand back the target path for a render output.
fn export_path(format: Option<&str>, output: &std::path::Path) -> anyhow::Result<Option<PathBuf>> {
    match format {
        None => Ok(None),
        Some("otio") => Ok(Some(otio::path_for(output))),
        Some(other) => anyhow::bail!("unknown --export format {other:?}; supported: otio"),
    }
}

fn format_bytes(bytes: u64) -> String {
    const GB: u64 = 1 << 30;
    const MB: u64 = 1 << 20;
    const KB: u64 = 1 << 10;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

// Returns None on failure so a flaky network or busted cache never blocks an
// import; the user sees a stderr warning and place columns stay NULL.
fn open_geocoder() -> Option<eidetic_core::geocoder::Geocoder> {
    use eidetic_core::geocoder::Geocoder;
    let dir = Geocoder::default_data_dir();
    if let Err(e) = Geocoder::ensure_dataset(&dir) {
        eprintln!("warning: GeoNames dataset unavailable ({e}); skipping reverse geocoding");
        return None;
    }
    match Geocoder::open(&dir) {
        Ok(g) => Some(g),
        Err(e) => {
            eprintln!(
                "warning: GeoNames dataset present but failed to load ({e}); skipping reverse geocoding"
            );
            None
        }
    }
}

const VALID_FIELDS: &[&str] = &[
    "path", "score", "date", "make", "model", "lat", "lon", "mime", "ts", "speech", "offline",
    "screen",
];

/// Where an offline hit's original was, for search output: its root, or
/// `no-location`.
fn offline_where(o: &eidetic_db::Offline) -> String {
    match &o.root {
        Some(root) => root.display().to_string(),
        None => "no-location".into(),
    }
}

fn format_result(
    r: &eidetic_db::SearchResult,
    fields: &[String],
    offline: Option<&eidetic_db::Offline>,
    screen: Option<&eidetic_core::screen::Screen>,
) -> String {
    let mut parts = Vec::new();
    for field in fields {
        let value = match field.as_str() {
            "path" => r.storage_path.display().to_string(),
            "score" => format!("{:.3}", r.score),
            "date" => r
                .date_taken
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_default(),
            "make" => r.camera_make.clone().unwrap_or_default(),
            "model" => r.camera_model.clone().unwrap_or_default(),
            "lat" => r.latitude.map(|l| format!("{l:.6}")).unwrap_or_default(),
            "lon" => r.longitude.map(|l| format!("{l:.6}")).unwrap_or_default(),
            "mime" => r.mime_type.clone().unwrap_or_default(),
            // For videos: the second offset of the best-matching moment.
            "ts" => r.frame_ts.map(|ts| format!("{ts:.1}")).unwrap_or_default(),
            "speech" => r.speech.clone().unwrap_or_default(),
            "offline" => offline.map(offline_where).unwrap_or_default(),
            "screen" => screen.map(|s| s.mark()).unwrap_or_default(),
            other => unreachable!(
                "unknown field {other:?} should have been rejected by VALID_FIELDS check"
            ),
        };
        parts.push(value);
    }
    parts.join("\t")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // EIDETIC_LOG → RUST_LOG → default. Fall through silently on parse errors;
    // there's no logger yet to warn through.
    let filter = std::env::var("EIDETIC_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|s| EnvFilter::try_new(&s).ok())
        // `ort=error` rather than `ort=warn`: ONNX Runtime emits a warning per
        // graph initializer for some exports (SFace produces eight on every
        // load) and CoreML logs its graph partitioning. Neither is actionable
        // by the user. Real ort failures are logged at error and still show.
        .unwrap_or_else(|| EnvFilter::new("info,ort=error"));
    // Logs go to stderr: stdout is the data channel (search --json, --fields,
    // reel cut lists) and must stay pipeable into jq/awk without EIDETIC_LOG
    // gymnastics.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    match cli.command {
        Command::Hash { path } => {
            let hash = eidetic_ingest::hash_file(&path)
                .with_context(|| format!("failed to hash {}", path.display()))?;
            println!("{hash}  {}", path.display());
        }

        Command::Import {
            path,
            in_place,
            exclude,
            replace_excludes,
            backfill_camera,
        } => {
            if backfill_camera {
                let config = Config::from_env()?;
                let pool = eidetic_db::connect(&config)
                    .await
                    .context("failed to connect to database")?;
                let repo = eidetic_db::AssetsRepo::new(pool);
                let Some(c) = eidetic_ingest::backfill_video_camera(&repo)
                    .await
                    .context("camera backfill failed")?
                else {
                    anyhow::bail!(
                        "camera backfill needs ffprobe; install ffmpeg (or set \
                         EIDETIC_FFPROBE_PATH) and re-run"
                    );
                };
                println!(
                    "Camera backfill: {} filled, {} without a make, {} missing, {} offline, {} \
                     unreadable",
                    c.filled, c.no_make, c.missing, c.offline, c.unreadable
                );
                if c.offline > 0 {
                    eprintln!(
                        "Offline videos are on library roots that are not available, or changed \
                         since the last rescan: mount the root and run `eidetic rescan`, then \
                         re-run the backfill"
                    );
                }
                return Ok(());
            }
            let path = path.expect("clap requires a path without --backfill-camera");
            if in_place {
                return import_in_place(&path, &exclude, replace_excludes).await;
            }
            if !path.is_file() && !path.is_dir() {
                anyhow::bail!("{} is not a file or directory", path.display());
            }

            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);

            let geocoder = open_geocoder();

            if path.is_file() {
                match eidetic_ingest::import_file(&path, &repo, &config.paths, geocoder.as_ref())
                    .await
                {
                    ImportOutcome::Imported(id) => {
                        println!("Imported  {} ({})", path.display(), id);
                    }
                    ImportOutcome::Duplicate(id) => {
                        println!(
                            "Duplicate {} (already in library as {})",
                            path.display(),
                            id
                        );
                    }
                    ImportOutcome::Skipped => {
                        println!("Skipped   {} (not a media file)", path.display());
                    }
                    ImportOutcome::Failed(e) => {
                        eprintln!("Failed    {}: {e}", path.display());
                        std::process::exit(1);
                    }
                }
            } else if path.is_dir() {
                let summary =
                    eidetic_ingest::import_dir(&path, &repo, &config.paths, geocoder.as_ref())
                        .await
                        .with_context(|| format!("cannot import {}", path.display()))?;

                println!("Imported   {:>6} files", summary.imported);
                println!("Duplicates {:>6} files", summary.duplicates);
                println!("Skipped    {:>6} files", summary.skipped);
                println!("Failed     {:>6} files", summary.failed.len());
                for (p, e) in &summary.failed {
                    eprintln!("  {}: {e}", p.display());
                }

                if !summary.failed.is_empty() {
                    std::process::exit(1);
                }
            }
        }

        Command::Rescan { root } => {
            rescan(root.as_deref()).await?;
        }

        Command::Relink {
            dir,
            drop_copies,
            dry_run,
        } => {
            relink(&dir, drop_copies, dry_run).await?;
        }

        Command::Stats => {
            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);
            // Read from EIDETIC_MODEL; stats never loads the model.
            let (model_id, _dim) = eidetic_ml::active_model()
                .context("failed to resolve the active embedding model")?;
            let s = repo
                .fetch_stats(model_id)
                .await
                .context("failed to fetch stats")?;

            println!("Assets     {:>8}", s.total);
            println!("  images   {:>8}", s.images);
            println!("  videos   {:>8}", s.videos);
            println!(
                "Stored     {:>8}   (assets with an embedding from any model)",
                s.embedded
            );
            println!("Model      {model_id}");
            println!("  ready    {:>8}", s.ready());
            println!(
                "  pending  {:>8} images, {} videos",
                s.pending_images, s.pending_videos
            );
            if s.pending_images + s.pending_videos > 0 {
                println!(
                    "           run `eidetic embed` to embed them for this model \
                     (or re-sample videos at the current frame density)"
                );
            }
            println!("Thumbs pending {:>4}", s.thumbnails_pending);
            let roots = repo.roots();
            let storage = roots.storage_stats(&roots.snapshot().await?).await?;
            println!(
                "Roots      {:>8}   ({} unavailable)",
                storage.roots, storage.roots_unavailable
            );
            println!("  copied   {:>8}", s.total - storage.referenced);
            println!("  referenced {:>6}", storage.referenced);
            println!(
                "  offline  {:>8}   ({OFFLINE_MEANING}){}",
                storage.offline,
                if storage.offline > storage.no_location {
                    "; mount the root and run `eidetic rescan`"
                } else {
                    ""
                }
            );
            if storage.no_location > 0 {
                println!(
                    "  no location {:>5}   of them; `eidetic rm` removes them (a rescan cannot \
                     bring them back)",
                    storage.no_location
                );
            }
            if storage.relinkable > 0 {
                println!(
                    "  relinkable {:>6}   copies whose original is in a root ({}): `eidetic \
                     relink <root> --drop-copies` frees it",
                    storage.relinkable,
                    format_bytes(storage.relinkable_bytes as u64)
                );
            }
            println!("Size       {:>8}", format_bytes(s.total_bytes as u64));
            println!(
                "  copied   {:>8}   (in the library directory)",
                format_bytes(storage.copied_bytes as u64)
            );
            println!(
                "  referenced {:>6}   (in library roots)",
                format_bytes(storage.referenced_bytes as u64)
            );
            if let Some(earliest) = s.earliest {
                println!("Earliest   {}", earliest.format("%Y-%m-%d"));
            }
            if let Some(latest) = s.latest {
                println!("Latest     {}", latest.format("%Y-%m-%d"));
            }
        }

        Command::Eval {
            coco_csv,
            coco_images,
            limit,
        } => {
            tokio::task::spawn_blocking(move || eval::run(&coco_csv, &coco_images, limit))
                .await
                .context("eval thread panicked")??;
        }

        Command::Embed {
            backfill_motion,
            backfill_sideways,
            jobs,
        } => {
            let config = Config::from_env()?;

            let models_dir = config.paths.models_cache.clone();

            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);

            if backfill_motion {
                return backfill_motion_scores(&repo).await;
            }
            if backfill_sideways {
                return backfill_sideways_scores(&repo, &models_dir).await;
            }
            embed::run(repo, models_dir, jobs).await?;
        }

        Command::Screen {
            clear,
            recheck,
            flagged,
            model,
            endpoint,
            jobs,
            timeout,
        } => {
            // The owner's commands read and write the database only: no
            // endpoint, no connection.
            if flagged || !clear.is_empty() || !recheck.is_empty() {
                let config = Config::from_env()?;
                let pool = eidetic_db::connect(&config)
                    .await
                    .context("failed to connect to database")?;
                let repo = eidetic_db::AssetsRepo::new(pool);
                return if flagged {
                    screen::flagged(&repo).await
                } else if clear.is_empty() {
                    screen::set_cleared(&repo, &recheck, false).await
                } else {
                    screen::set_cleared(&repo, &clear, true).await
                };
            }
            // Refused before the library is opened.
            let endpoint = eidetic_ingest::screen::Endpoint::parse(&endpoint)?;
            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);
            screen::run(
                repo,
                config.paths.library_dir.clone(),
                screen::Options {
                    model,
                    endpoint,
                    jobs,
                    timeout: std::time::Duration::from_secs(timeout),
                },
            )
            .await?;
        }

        Command::Thumbnail => {
            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);

            let pending = repo
                .fetch_unthumbnailed()
                .await
                .context("failed to fetch unthumbnailed assets")?;
            let pending =
                readable_originals(&repo, pending, |a| (a.id, &mut a.storage_path)).await?;

            if pending.is_empty() {
                println!("Nothing to do.");
                return Ok(());
            }

            // Without ffmpeg, videos cannot thumbnail — leave them pending
            // (with one warning) rather than counting them as failures.
            let ffmpeg_ok = eidetic_ingest::video::ffmpeg().is_some();
            let (pending, held_back): (Vec<_>, Vec<_>) = pending
                .into_iter()
                .partition(|a| ffmpeg_ok || !a.mime_type.starts_with("video/"));
            if !held_back.is_empty() {
                eprintln!(
                    "Skipping {} video(s): ffmpeg not found. Install ffmpeg (or set \
                     EIDETIC_FFMPEG_PATH) and re-run `eidetic thumbnail`.",
                    held_back.len()
                );
            }
            if pending.is_empty() {
                println!("Nothing to do.");
                return Ok(());
            }

            let total = pending.len();
            println!("Generating thumbnails for {total} asset(s)…");

            let mut generated = 0u32;
            let mut failed = 0u32;

            for (i, asset) in pending.into_iter().enumerate() {
                let lib = config.paths.library_dir.clone();
                let storage_path = asset.storage_path.clone();
                let storage_clone = asset.storage_path.clone();
                let hash_clone = asset.hash.clone();
                let id = asset.id;
                let is_video = asset.mime_type.starts_with("video/");

                // A video imported while ffprobe was absent has no stored
                // duration; re-probe and backfill so the representative frame
                // lands at 10% instead of an opening black frame.
                let mut duration = asset.duration_secs;
                if is_video && duration.is_none() {
                    let probe_path = storage_path.clone();
                    if let Ok(Some(p)) = tokio::task::spawn_blocking(move || {
                        eidetic_ingest::video::probe(&probe_path)
                    })
                    .await
                    .context("probe thread panicked")?
                    {
                        repo.update_video_probe(id, &(&p).into())
                            .await
                            .context("failed to store probe metadata")?;
                        duration = p.duration_secs;
                    }
                }

                let result = tokio::task::spawn_blocking(move || {
                    if is_video {
                        eidetic_ingest::thumbnail::generate_video_thumbnails(
                            &storage_clone,
                            &hash_clone,
                            &lib,
                            duration,
                        )
                    } else {
                        eidetic_ingest::thumbnail::generate_thumbnails(
                            &storage_clone,
                            &hash_clone,
                            &lib,
                        )
                    }
                })
                .await
                .context("thumbnail thread panicked")?;

                match result {
                    Ok(()) => match repo.mark_thumbnailed(id).await {
                        Ok(()) => {
                            println!("[{}/{}] {}", i + 1, total, storage_path.display());
                            generated += 1;
                        }
                        Err(e) => {
                            // Keep going. Rows whose mark failed stay false
                            // and are retried on the next run, same pattern
                            // as eidetic embed.
                            eprintln!(
                                "  [{}/{}] mark failed for {}: {e}",
                                i + 1,
                                total,
                                storage_path.display()
                            );
                            failed += 1;
                        }
                    },
                    Err(e) => {
                        eprintln!(
                            "  [{}/{}] generate failed for {}: {e}",
                            i + 1,
                            total,
                            storage_path.display()
                        );
                        failed += 1;
                    }
                }
            }

            if failed > 0 {
                println!("Done. Generated {generated}, failed {failed}.");
                std::process::exit(1);
            } else {
                println!("Done. Generated {generated}.");
            }
        }

        Command::Faces { cluster_only } => {
            let config = Config::from_env()?;
            let models_dir = config.paths.models_cache.clone();

            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let assets_repo = eidetic_db::AssetsRepo::new(pool.clone());
            let faces_repo = eidetic_db::FacesRepo::new(pool);

            // Detector and recognizer identity, resolved from
            // EIDETIC_FACE_MODEL without loading either model. Runs and rows
            // are keyed on these so a model change turns the library back
            // into pending work instead of silently mixing two embedding
            // spaces (auraface and buffalo_l are both 512-dim).
            let (detector_id, embedder_id) = eidetic_ml::face::active_models()
                .context("failed to resolve the active face models")?;

            if !cluster_only {
                let pending = faces_repo
                    .fetch_undetected(detector_id)
                    .await
                    .context("failed to fetch undetected assets")?;
                let videos = faces_repo
                    .fetch_videos_undetected(detector_id)
                    .await
                    .context("failed to fetch undetected videos")?;
                let pending =
                    readable_originals(&assets_repo, pending, |(id, path)| (*id, path)).await?;
                let videos =
                    readable_originals(&assets_repo, videos, |(id, path, _)| (*id, path)).await?;
                let ffmpeg_ok = eidetic_ingest::video::ffmpeg().is_some()
                    && eidetic_ingest::video::ffprobe().is_some();
                if !videos.is_empty() && !ffmpeg_ok {
                    eprintln!(
                        "Skipping {} video(s): ffmpeg/ffprobe not found. Install ffmpeg and \
                         re-run `eidetic faces`.",
                        videos.len()
                    );
                }
                let videos = if ffmpeg_ok { videos } else { Vec::new() };

                if pending.is_empty() && videos.is_empty() {
                    println!("No new assets to scan.");
                } else {
                    println!("Loading face models (downloads on first run)…");

                    // Same worker shape as `embed`: the blocking thread owns the
                    // models, the async loop feeds it paths one at a time.
                    // Capacity 1 keeps the worker in lockstep with the DB
                    // writes, so no queue builds up if storage stalls.
                    type ImageReply =
                        oneshot::Sender<eidetic_ml::Result<Vec<eidetic_ml::AnalyzedFace>>>;
                    /// (ts, faces at that ts) per decodable sampled frame, or
                    /// a display-ready reason the video was skipped entirely.
                    type VideoReply =
                        oneshot::Sender<Result<Vec<(f64, Vec<eidetic_ml::AnalyzedFace>)>, String>>;
                    enum FaceJob {
                        Image(PathBuf, ImageReply),
                        Video(PathBuf, Vec<f64>, VideoReply),
                    }
                    let (job_tx, mut job_rx) = mpsc::channel::<FaceJob>(1);

                    let worker = tokio::task::spawn_blocking(move || -> eidetic_ml::Result<()> {
                        let mut analyzer = eidetic_ml::FaceAnalyzer::load(&models_dir)?;
                        while let Some(job) = job_rx.blocking_recv() {
                            match job {
                                FaceJob::Image(path, reply) => {
                                    let _ = reply.send(analyzer.analyze_path(&path));
                                }
                                FaceJob::Video(path, timestamps, reply) => {
                                    // Same partial-tolerance as embed: frames
                                    // that decode contribute; a video with no
                                    // decodable frame reports its first error.
                                    let mut per_ts = Vec::new();
                                    let mut first_err = None;
                                    let sdr = eidetic_ingest::video::sdr_filter(&path);
                                    for ts in timestamps {
                                        let frame = match eidetic_ingest::video::extract_frame(
                                            &path, ts, sdr,
                                        ) {
                                            // A wedged decoder: the rest would
                                            // wait out the same deadline.
                                            Err(
                                                e @ eidetic_ingest::Error::SubprocessTimeout {
                                                    ..
                                                },
                                            ) => {
                                                first_err = first_err.or(Some(e.to_string()));
                                                break;
                                            }
                                            other => other,
                                        };
                                        let result = frame
                                            .map_err(|e| e.to_string())
                                            .and_then(|f| {
                                                f.ok_or_else(|| {
                                                    "ffmpeg disappeared mid-run".to_string()
                                                })
                                            })
                                            .and_then(|frame| {
                                                analyzer.analyze(&frame).map_err(|e| e.to_string())
                                            });
                                        match result {
                                            Ok(faces) => per_ts.push((ts, faces)),
                                            Err(e) => first_err = first_err.or(Some(e)),
                                        }
                                    }
                                    let _ = reply.send(match (per_ts.is_empty(), first_err) {
                                        (true, Some(e)) => Err(e),
                                        (_, _) => Ok(per_ts),
                                    });
                                }
                            }
                        }
                        Ok(())
                    });

                    let total = pending.len();
                    if total > 0 {
                        println!("Scanning {total} images for faces");
                    }

                    let (mut scanned, mut found, mut failed) = (0u32, 0u32, 0u32);
                    for (i, (asset_id, path)) in pending.into_iter().enumerate() {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if job_tx
                            .send(FaceJob::Image(path.clone(), reply_tx))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let result = reply_rx
                            .await
                            .context("face worker panicked or died mid-job")?;

                        match result {
                            Ok(analyzed) => {
                                let new_faces: Vec<_> = analyzed
                                    .iter()
                                    .map(|f| eidetic_db::NewFace {
                                        asset_id,
                                        bbox: (
                                            f.detection.bbox.x,
                                            f.detection.bbox.y,
                                            f.detection.bbox.width,
                                            f.detection.bbox.height,
                                        ),
                                        landmarks: f.detection.landmarks.as_template_order(),
                                        score: f.detection.score,
                                        embedding: f.embedding.clone(),
                                        ts_secs: None,
                                    })
                                    .collect();

                                match faces_repo
                                    .record_detection(
                                        asset_id,
                                        &new_faces,
                                        detector_id,
                                        embedder_id,
                                    )
                                    .await
                                {
                                    Ok(_) => {
                                        println!(
                                            "[{}/{}] {} — {} face(s)",
                                            i + 1,
                                            total,
                                            path.display(),
                                            new_faces.len()
                                        );
                                        scanned += 1;
                                        found += new_faces.len() as u32;
                                    }
                                    Err(e) => {
                                        // No detection run recorded, so this
                                        // asset is retried on the next pass.
                                        eprintln!("  failed to store {}: {e}", path.display());
                                        failed += 1;
                                    }
                                }
                            }
                            Err(e) => {
                                eprintln!("  skipped {}: {e}", path.display());
                                failed += 1;
                            }
                        }
                    }

                    // ---- video pass (goals-v0.5.md #2) ----
                    // Video faces may MATCH existing people but never seed
                    // clusters (enforced in cluster_faces); on top of that a
                    // stricter quality gate keeps blurred/compressed crops
                    // out entirely, and near-identical detections across a
                    // video's sampled frames collapse to the best one.
                    let video_total = videos.len();
                    if video_total > 0 {
                        println!("Scanning {video_total} video(s) for faces");
                    }
                    let mut vid_found = 0u32;
                    for (i, (asset_id, path, duration)) in videos.into_iter().enumerate() {
                        let scenes = video_scenes(&assets_repo, asset_id, &path).await?;
                        let timestamps =
                            eidetic_ingest::video::face_sample_timestamps(duration, &scenes);
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if job_tx
                            .send(FaceJob::Video(path.clone(), timestamps, reply_tx))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let result = reply_rx
                            .await
                            .context("face worker panicked or died mid-job")?;

                        match result {
                            Ok(per_ts) => {
                                let new_faces = video_faces_to_record(asset_id, &per_ts);
                                match faces_repo
                                    .record_detection(
                                        asset_id,
                                        &new_faces,
                                        detector_id,
                                        embedder_id,
                                    )
                                    .await
                                {
                                    Ok(_) => {
                                        println!(
                                            "[{}/{}] {} — {} face(s)",
                                            i + 1,
                                            video_total,
                                            path.display(),
                                            new_faces.len()
                                        );
                                        scanned += 1;
                                        vid_found += new_faces.len() as u32;
                                    }
                                    Err(e) => {
                                        eprintln!("  failed to store {}: {e}", path.display());
                                        failed += 1;
                                    }
                                }
                            }
                            Err(e) => {
                                eprintln!("  skipped {}: {e}", path.display());
                                failed += 1;
                            }
                        }
                    }
                    found += vid_found;

                    drop(job_tx);
                    worker
                        .await
                        .context("face worker thread panicked")?
                        .context("failed to load face models; check your connection and that the model cache is intact")?;

                    println!("Scanned {scanned} assets, found {found} faces, failed {failed}.");
                }
            }

            let summary = cluster_faces(&faces_repo).await?;
            if summary.skipped {
                println!(
                    "Clustering: nothing changed since the last run ({} face(s) unassigned); \
                     skipped. New faces, names, links or a model change re-run it.",
                    summary.unassigned
                );
            } else {
                println!(
                    "Clustering: {} face(s) joined an existing person, {} new person(s) proposed, \
                     {} face(s) still unassigned.",
                    summary.attached, summary.new_people, summary.unassigned
                );
            }
            if summary.new_people > 0 {
                println!(
                    "Run `eidetic persons` to see them, then `eidetic name-person <id> <name>`."
                );
            }
        }

        Command::Persons => {
            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::FacesRepo::new(pool);

            let people = repo
                .list_persons()
                .await
                .context("failed to list persons")?;
            if people.is_empty() {
                println!("No people yet. Run `eidetic faces` first.");
                return Ok(());
            }
            for p in people {
                let name = p.name.unwrap_or_else(|| "(unnamed)".to_string());
                println!("{}\t{}\t{} face(s)", p.id, name, p.face_count);
            }
        }

        Command::NamePerson { id, name } => {
            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::FacesRepo::new(pool);

            let uuid = uuid::Uuid::parse_str(&id)
                .with_context(|| format!("{id:?} is not a valid person UUID"))?;
            repo.name_person(eidetic_core::PersonId::from(uuid), &name)
                .await
                .context("failed to name person")?;
            println!("Named {id} → {name}");
        }

        Command::Serve { bind, expose, reel } => {
            use std::net::SocketAddr;

            let config = Config::from_env()?;
            let addr_str = bind
                .or_else(|| std::env::var("EIDETIC_BIND").ok())
                .unwrap_or_else(|| "127.0.0.1:8080".to_string());
            let addr: SocketAddr = addr_str
                .parse()
                .with_context(|| format!("invalid bind address: {addr_str}"))?;

            // The server has no authentication, so a non-loopback bind hands
            // the whole library — originals, faces, locations, WebDAV — to
            // anyone who can reach the port. Make that a deliberate act, not
            // a typo in EIDETIC_BIND.
            if !addr.ip().is_loopback() && !expose {
                anyhow::bail!(
                    "{addr} is not a loopback address. This server has no \
                     authentication; anyone on the network can browse the \
                     whole library. Pass --expose to bind it anyway."
                );
            }
            // The reel page writes the project file for whoever can reach
            // it, so it stays on this machine whatever --expose says.
            if reel.is_some() && !addr.ip().is_loopback() {
                anyhow::bail!(
                    "--reel saves edits and has no authentication, so it binds a loopback \
                     address only; {addr} is not one"
                );
            }
            // Read once now, so a bad file fails before the model loads.
            let reel = match reel {
                Some(path) => {
                    let path = std::path::absolute(&path)
                        .with_context(|| format!("cannot resolve {}", path.display()))?;
                    project::ReelProject::load(&path)?;
                    Some(eidetic_server::ReelDeps {
                        hooks: picker::hooks(path.clone(), config.clone()),
                        project: path,
                    })
                }
                None => None,
            };
            let with_reel = reel.is_some();

            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool.clone());
            let faces = eidetic_db::FacesRepo::new(pool);

            let deps = eidetic_server::ServerDeps {
                repo,
                faces,
                library_dir: config.paths.library_dir.clone(),
                models_cache: config.paths.models_cache.clone(),
                reel,
            };

            println!(
                "Loading model (downloads ~4.3 GiB on first run; 1.4 GiB with EIDETIC_MODEL=base)…"
            );
            if with_reel {
                // A preview through the effects engine runs processes that
                // lead their own groups, which the terminal's Ctrl-C misses:
                // kill them before exiting.
                tokio::select! {
                    served = eidetic_server::serve(addr, deps) => served?,
                    _ = tokio::signal::ctrl_c() => {
                        eidetic_ingest::subprocess::kill_running_groups();
                        std::process::exit(130);
                    }
                }
            } else {
                eidetic_server::serve(addr, deps).await?;
            }
        }

        Command::Reel {
            action: Some(ReelAction::CheckRecipe { recipe, params }),
            ..
        } => {
            check_recipe(&recipe, &params)?;
        }

        Command::Reel {
            action:
                Some(ReelAction::Edit {
                    project,
                    swap,
                    drop,
                    pin,
                    unpin,
                    retime,
                    transition,
                    rotate,
                    look,
                    reorder,
                    add_effect,
                    effect_seed,
                    remove_effect,
                    set_effect_params,
                    output,
                    export,
                    engine,
                    dry_run,
                }),
            ..
        } => {
            reel_edit(
                &project,
                &swap,
                &drop,
                &pin,
                &unpin,
                &retime,
                &transition,
                &rotate,
                look,
                reorder,
                EffectFlags {
                    add: &add_effect,
                    seed: effect_seed,
                    remove: &remove_effect,
                    set: &set_effect_params,
                },
                output,
                export.as_deref(),
                engine,
                dry_run,
            )
            .await?;
        }

        Command::Reel {
            action: None,
            prompt,
            recipe,
            params,
            duration,
            output,
            size,
            audio,
            audio_start,
            look,
            portrait,
            frame,
            export,
            min_sharpness,
            variations,
            engine,
            dry_run,
            scope,
        } => {
            let scope = scope.parse()?;
            // clap excuses `requires` here once the prompt is present, so
            // check by hand: parameters without a recipe would vanish.
            anyhow::ensure!(
                params.is_empty() || recipe.is_some(),
                "--param fills a recipe's templates; pass --recipe with it"
            );
            anyhow::ensure!(
                duration.is_finite() && duration > 0.0 && duration <= 3600.0,
                "--duration {duration} is outside 0..3600 seconds"
            );
            let recipe = match &recipe {
                Some(path) => Some(project::RecipeUse {
                    recipe: load_recipe(path)?,
                    params: recipe::parse_params(&params)?,
                }),
                None => None,
            };
            let prompt = match (&recipe, prompt) {
                (Some(r), _) => r.recipe.name.clone(),
                (None, Some(p)) => p,
                (None, None) => unreachable!("clap requires a prompt or a recipe"),
            };
            let size = size
                .as_deref()
                .map(|s| {
                    s.split_once('x')
                        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
                        .filter(|(w, h)| *w > 0 && *h > 0)
                        .with_context(|| format!("invalid --size {s:?}, expected e.g. 1920x1080"))
                })
                .transpose()?;
            let size = if portrait {
                Some(recipe::Orientation::Portrait.size())
            } else {
                size
            };
            // Validate the frame style's name before doing any expensive
            // work; what auto means follows the size the plan settles on
            // (a recipe's orientation, when no size is given).
            reel::Fit::parse(&frame, portrait)?;
            // With variations only the reel.vN.mp4 paths are written; they
            // get their own overwrite checks once planned.
            if !dry_run && variations <= 1 && output.exists() {
                anyhow::bail!(
                    "{} already exists; pass a different --output",
                    output.display()
                );
            }

            let config = Config::from_env()?;
            // Before planning, so a missing engine loads no model.
            if !dry_run {
                engine.check_installed(&config.paths.cache_dir)?;
            }
            let spec = project::ReelSpec {
                prompt,
                recipe,
                audio_start: audio_start.and_then(|a| a.0),
                look,
                duration,
                output,
                size,
                frame,
                audio,
                min_sharpness,
                variations,
                engine,
                scope,
            };
            let embed = project::siglip(config.paths.models_cache.clone());
            let projects = project::plan_projects(&spec, &config, &embed).await?;
            // Previews trade pixels for speed and land beside the output
            // (reel.v1.preview.mp4); the project files keep the real
            // geometry and output so the winner re-renders full-res.
            let preview = variations > 1;
            if !dry_run {
                for (p, _) in projects.iter().filter(|(p, _)| p.output != spec.output) {
                    for path in [&p.output, &p.render_target(preview).path] {
                        if path.exists() {
                            anyhow::bail!(
                                "{} already exists; pass a different --output",
                                path.display()
                            );
                        }
                    }
                }
            }

            for (proj, notes) in &projects {
                proj.print_cut_list();
                for note in notes {
                    eprintln!("note: {note}");
                }
            }
            if dry_run {
                return Ok(());
            }
            // Every plan persists its cut list (goals-v0.8.md phase 0)
            // before any render: the project file is what `reel edit` and
            // agents mutate, and it is there to fix when a render fails.
            for (proj, _) in &projects {
                let proj_path = project::ReelProject::path_for(&proj.output);
                proj.save(&proj_path)?;
                println!("Project {}", proj_path.display());
                if let Some(otio_path) = export_path(export.as_deref(), &proj.output)? {
                    otio::export(proj, &otio_path)?;
                    println!("OTIO    {}", otio_path.display());
                }
            }
            for (proj, _) in &projects {
                let target = proj.render_target(preview);
                println!("Rendering {}x{} @ 30fps…", target.width, target.height);
                let written = target.path.clone();
                let interrupted = render_stoppable(proj, target, &config, engine)
                    .await
                    .map_err(|e| with_effect_hint(e, proj))?;
                println!("Wrote {}", written.display());
                if interrupted {
                    anyhow::bail!("interrupted (Ctrl-C); stopped after this reel");
                }
            }
            if preview {
                let target = projects[0].0.render_target(true);
                println!(
                    "Previews are {}x{}; re-render the winner full-res with \
                     `eidetic reel edit <winner>.eidetic.json`",
                    target.width, target.height
                );
            }
        }

        Command::Mcp { allow_previews } => {
            mcp::serve(allow_previews).await?;
        }

        Command::Engine { action } => {
            use eidetic_render::engine::{self, EngineState};
            let config = Config::from_env()?;
            let dir = engine::engine_dir(&config.paths.cache_dir);
            match action {
                EngineAction::Status => {
                    // The engine's `--version` and browser probes run in
                    // their own process groups, which the terminal's Ctrl-C
                    // misses.
                    let (s, _) = kill_groups_on_ctrl_c(tokio::task::spawn_blocking(move || {
                        engine::status(&dir)
                    }))
                    .await;
                    let s = s?;
                    let engine_line = match &s.engine {
                        EngineState::Installed { version } => {
                            format!("hyperframes {version} in {}", s.dir.display())
                        }
                        EngineState::NotInstalled => {
                            "not installed (run `eidetic engine install`)".to_string()
                        }
                        EngineState::Broken { error } => format!("broken: {error}"),
                    };
                    let (major, minor) = engine::MIN_NODE;
                    let node_line = match s.node {
                        Some(v) if engine::node_too_old(&v) => {
                            format!("{v} (too old: needs >= {major}.{minor})")
                        }
                        Some(v) => v,
                        None => format!("not found (needs >= {major}.{minor})"),
                    };
                    println!("Node     {node_line}");
                    println!("npm      {}", s.npm.as_deref().unwrap_or("not found"));
                    println!("Engine   {engine_line}");
                    let browser_line = match &s.browser {
                        Ok(Some(path)) => path.display().to_string(),
                        Ok(None) => "not installed".to_string(),
                        Err(error) => format!("error: {error}"),
                    };
                    println!("Browser  {browser_line}");
                }
                EngineAction::Install => {
                    println!(
                        "Installing hyperframes {} (~113 MB of npm packages and a 283 MB \
                         headless Chrome) into {}",
                        engine::HYPERFRAMES_VERSION,
                        dir.display()
                    );
                    let (joined, interrupted) =
                        kill_groups_on_ctrl_c(tokio::task::spawn_blocking(move || {
                            engine::install(&dir)
                        }))
                        .await;
                    let installed = match joined? {
                        Ok(installed) => installed,
                        // The marker is written last, so a failed install
                        // never counts as installed.
                        Err(e) if interrupted => {
                            return Err(anyhow::Error::new(e).context(
                                "engine install interrupted; nothing was marked installed",
                            ));
                        }
                        Err(e) => {
                            return Err(anyhow::Error::new(e).context("engine install failed"));
                        }
                    };
                    println!(
                        "Engine ready: hyperframes {} in {}\nBrowser: {}",
                        installed.version,
                        installed.dir.display(),
                        installed.browser.display()
                    );
                }
            }
        }

        Command::Transcode => {
            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);

            if eidetic_ingest::video::ffmpeg().is_none() {
                anyhow::bail!(
                    "ffmpeg not found. Install it (or set EIDETIC_FFMPEG_PATH) and re-run."
                );
            }

            let candidates = repo
                .fetch_videos_no_playback()
                .await
                .context("failed to fetch videos")?;

            // The codec policy lives in eidetic-core; a video whose original
            // already plays in every browser needs no copy and is skipped
            // permanently (playback_path stays NULL and it keeps being
            // re-checked here, which costs one in-memory filter pass).
            let pending: Vec<_> = candidates
                .into_iter()
                .filter(|c| {
                    !eidetic_core::playback::is_browser_playable(
                        c.video_codec.as_deref(),
                        &c.mime_type,
                    )
                })
                .collect();
            let pending =
                readable_originals(&repo, pending, |c| (c.id, &mut c.storage_path)).await?;

            if pending.is_empty() {
                println!("Nothing to do: every video already plays in a browser.");
                return Ok(());
            }

            let total = pending.len();
            println!("Transcoding {total} video(s) for browser playback…");

            let mut done = 0u32;
            let mut failed = 0u32;
            for (i, c) in pending.into_iter().enumerate() {
                // Imported without ffprobe? Probe now so remux-vs-reencode is
                // decided on real data, and backfill the metadata.
                let codec = match c.video_codec {
                    Some(codec) => Some(codec),
                    None => {
                        let probe_path = c.storage_path.clone();
                        match tokio::task::spawn_blocking(move || {
                            eidetic_ingest::video::probe(&probe_path)
                        })
                        .await
                        .context("probe thread panicked")?
                        {
                            Ok(Some(p)) => {
                                repo.update_video_probe(c.id, &(&p).into())
                                    .await
                                    .context("failed to store probe metadata")?;
                                p.video_codec
                            }
                            _ => None,
                        }
                    }
                };

                let dest =
                    eidetic_core::playback::playback_path(&config.paths.library_dir, &c.hash);
                let src = c.storage_path.clone();
                let codec_safe = eidetic_core::playback::is_safe_codec(codec.as_deref());
                let dest_clone = dest.clone();
                let result = tokio::task::spawn_blocking(move || {
                    eidetic_ingest::video::transcode_to_playback(&src, &dest_clone, codec_safe)
                })
                .await
                .context("transcode thread panicked")?;

                match result {
                    Ok(Some(())) => match repo.set_playback_path(c.id, &dest).await {
                        Ok(()) => {
                            let how = if codec_safe { "remuxed" } else { "re-encoded" };
                            println!("[{}/{}] {} ({how})", i + 1, total, c.storage_path.display());
                            done += 1;
                        }
                        Err(e) => {
                            eprintln!("  failed to record {}: {e}", c.storage_path.display());
                            failed += 1;
                        }
                    },
                    Ok(None) => anyhow::bail!("ffmpeg disappeared mid-run"),
                    Err(e) => {
                        eprintln!("  [{}/{}] {e}", i + 1, total);
                        failed += 1;
                    }
                }
            }

            if failed > 0 {
                println!("Done. Transcoded {done}, failed {failed}. Re-run to retry.");
                std::process::exit(1);
            } else {
                println!("Done. Transcoded {done}.");
            }
        }

        Command::Transcribe => {
            #[cfg(not(feature = "speech"))]
            {
                anyhow::bail!(
                    "this build has no speech support; rebuild with \
                     `cargo install --path crates/eidetic-cli --features speech` \
                     (needs cmake and a C compiler for whisper.cpp)"
                );
            }
            #[cfg(feature = "speech")]
            {
                let config = Config::from_env()?;
                let models_dir = config.paths.models_cache.clone();
                let pool = eidetic_db::connect(&config)
                    .await
                    .context("failed to connect to database")?;
                let repo = eidetic_db::AssetsRepo::new(pool);

                if eidetic_ingest::video::ffmpeg().is_none() {
                    anyhow::bail!(
                        "ffmpeg not found. Install it (or set EIDETIC_FFMPEG_PATH) and re-run."
                    );
                }

                // Written into every run so switching EIDETIC_SPEECH_MODEL
                // re-queues the library instead of leaving stale transcripts
                // looking finished.
                let speech_model = eidetic_ml::speech::active_model()
                    .context("failed to resolve the active speech model")?;

                let pending = repo
                    .fetch_videos_untranscribed(speech_model)
                    .await
                    .context("failed to fetch videos")?;
                let pending = readable_originals(&repo, pending, |(id, path)| (*id, path)).await?;
                if pending.is_empty() {
                    println!("Nothing to do.");
                    return Ok(());
                }

                let total = pending.len();
                println!(
                    "Transcribing {total} video(s) (downloads the whisper model on first run)…"
                );

                // Worker owns the whisper model; jobs carry decoded PCM.
                type SpeechReply =
                    oneshot::Sender<eidetic_ml::Result<Vec<eidetic_ml::speech::SpeechSegment>>>;
                let (job_tx, mut job_rx) = mpsc::channel::<(Vec<f32>, SpeechReply)>(1);
                let worker = tokio::task::spawn_blocking(move || -> eidetic_ml::Result<()> {
                    let transcriber = eidetic_ml::speech::SpeechTranscriber::load(&models_dir)?;
                    while let Some((pcm, reply)) = job_rx.blocking_recv() {
                        let _ = reply.send(transcriber.transcribe(&pcm));
                    }
                    Ok(())
                });

                let (mut done, mut silent, mut failed) = (0u32, 0u32, 0u32);
                for (i, (id, path)) in pending.into_iter().enumerate() {
                    let audio_path = path.clone();
                    let pcm = tokio::task::spawn_blocking(move || {
                        eidetic_ingest::video::extract_audio_pcm(&audio_path)
                    })
                    .await
                    .context("audio thread panicked")?;

                    let pcm = match pcm {
                        Ok(Some(pcm)) => pcm,
                        Ok(None) => anyhow::bail!("ffmpeg disappeared mid-run"),
                        Err(e) => {
                            eprintln!("  [{}/{}] audio decode failed: {e}", i + 1, total);
                            failed += 1;
                            continue;
                        }
                    };

                    // Silent or speechless tracks are a completed run with
                    // zero segments — whisper hallucinates on silence, so it
                    // never sees them.
                    if !eidetic_ingest::video::has_audible_content(&pcm) {
                        repo.store_transcript(id, &[], speech_model)
                            .await
                            .context("failed to record silent run")?;
                        println!(
                            "[{}/{}] {} (no audible audio)",
                            i + 1,
                            total,
                            path.display()
                        );
                        silent += 1;
                        continue;
                    }

                    let (reply_tx, reply_rx) = oneshot::channel();
                    if job_tx.send((pcm, reply_tx)).await.is_err() {
                        break;
                    }
                    let result = reply_rx
                        .await
                        .context("speech worker panicked or died mid-job")?;
                    match result {
                        Ok(segments) => {
                            let rows: Vec<(f64, f64, String)> = segments
                                .into_iter()
                                .map(|s| (s.start_secs, s.end_secs, s.text))
                                .collect();
                            match repo.store_transcript(id, &rows, speech_model).await {
                                Ok(()) => {
                                    println!(
                                        "[{}/{}] {} ({} segment(s))",
                                        i + 1,
                                        total,
                                        path.display(),
                                        rows.len()
                                    );
                                    done += 1;
                                }
                                Err(e) => {
                                    eprintln!("  failed to store {}: {e}", path.display());
                                    failed += 1;
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("  skipped {}: {e}", path.display());
                            failed += 1;
                        }
                    }
                }

                drop(job_tx);
                worker
                    .await
                    .context("speech worker thread panicked")?
                    .context("failed to load the whisper model")?;

                if failed > 0 {
                    println!(
                        "Done. Transcribed {done}, silent {silent}, failed {failed}. Re-run to retry."
                    );
                    std::process::exit(1);
                } else {
                    println!("Done. Transcribed {done}, silent {silent}.");
                }
            }
        }

        Command::Dupes { threshold } => {
            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);

            // Only vectors from the active model are comparable; resolving
            // the id does not load the model.
            let (model_id, _dim) = eidetic_ml::active_model()
                .context("failed to resolve the active embedding model")?;
            // A library embedded by another model has nothing to compare yet.
            repo.check_model(model_id).await?;
            let photos = repo
                .fetch_all_image_embeddings(model_id)
                .await
                .context("failed to load image embeddings")?;
            let videos = repo
                .fetch_all_frame_embedding_sets(model_id)
                .await
                .context("failed to load frame embeddings")?;

            // The model's thresholds; a custom --threshold shifts the video
            // one by the same amount relative to the photo default.
            let sim = eidetic_ml::similarity(model_id);
            let threshold = threshold.unwrap_or(sim.photo_duplicate);
            let video_threshold =
                (sim.video_duplicate + (threshold - sim.photo_duplicate)).clamp(0.5, 1.0);
            let mut pairs = dupes::photo_pairs(&photos, threshold);
            pairs.extend(dupes::video_pairs(&videos, video_threshold));

            if pairs.is_empty() {
                println!(
                    "No perceptual duplicates among {} photo(s) and {} video(s). \
                     (Exact duplicates never import in the first place.)",
                    photos.len(),
                    videos.len()
                );
                return Ok(());
            }

            let groups = dupes::group(&pairs);
            println!(
                "{} duplicate group(s) across {} asset(s):",
                groups.len(),
                groups.iter().map(Vec::len).sum::<usize>()
            );
            for (i, members) in groups.iter().enumerate() {
                println!("group {}:", i + 1);
                for (_, path) in members {
                    println!("  {}", path.display());
                }
            }
            println!("Nothing was changed; review and delete by hand if warranted.");
        }

        Command::Rm { refs, force } => {
            if refs.is_empty() {
                anyhow::bail!("nothing to remove; pass asset ids, hashes or paths");
            }
            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);

            let mut manifests = Vec::new();
            for needle in &refs {
                let id = repo
                    .resolve_asset(needle)
                    .await
                    .with_context(|| format!("failed to resolve {needle:?}"))?
                    .with_context(|| format!("no asset matches {needle:?}"))?;
                let manifest = repo
                    .fetch_removal_manifest(id)
                    .await?
                    .with_context(|| format!("asset {id} vanished mid-run"))?;
                manifests.push(manifest);
            }

            for m in &manifests {
                println!(
                    "{}  {}  ({} face(s){}{})",
                    m.id,
                    m.original_filename,
                    m.face_ids.len(),
                    if m.playback_path.is_some() {
                        ", playback copy"
                    } else {
                        ""
                    },
                    if m.referenced {
                        "; referenced in place, the original stays"
                    } else {
                        ""
                    }
                );
            }
            if !force {
                println!(
                    "Dry run: {} asset(s) listed. Re-run with --force to delete them, \
                     their thumbnails, playback copies and face crops.",
                    manifests.len()
                );
                return Ok(());
            }

            let lib = &config.paths.library_dir;
            // Which roots are mounted, probed once and within the deadline,
            // to say where the originals left in place are.
            let snapshot = if manifests.iter().any(|m| !m.locations.is_empty()) {
                repo.roots().snapshot().await?
            } else {
                eidetic_db::Snapshot::default()
            };
            let mut removed = 0u32;
            for m in manifests {
                // DB first: if this fails nothing on disk is touched; if a
                // file removal fails afterwards, verify will report the
                // orphan rather than the library lying about a half-gone
                // asset.
                if !repo.delete_asset(m.id).await? {
                    eprintln!("  {} was already gone from the database", m.id);
                    continue;
                }
                // Only Eidetic's own copy is deleted: a file inside a library
                // root is the user's, whatever the asset's mode.
                let mut paths = Vec::new();
                if !m.referenced {
                    match eidetic_ingest::own_copy(&m.storage_path, lib) {
                        Some(true) => paths.push(m.storage_path.clone()),
                        Some(false) => eprintln!(
                            "  warning: {} is outside the library directory; left in place",
                            m.storage_path.display()
                        ),
                        None => {}
                    }
                }
                paths.extend([
                    eidetic_ingest::thumbnail::thumbnail_path(
                        lib,
                        &m.hash,
                        eidetic_ingest::thumbnail::ThumbSize::Small,
                    ),
                    eidetic_ingest::thumbnail::thumbnail_path(
                        lib,
                        &m.hash,
                        eidetic_ingest::thumbnail::ThumbSize::Medium,
                    ),
                ]);
                if let Some(p) = &m.playback_path {
                    paths.push(p.clone());
                }
                for f in &m.face_ids {
                    paths.push(lib.join(".faces").join(format!("{}.jpg", f.as_uuid())));
                }
                for p in paths {
                    match std::fs::remove_file(&p) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => eprintln!("  warning: could not remove {}: {e}", p.display()),
                    }
                }
                println!(
                    "Removed {} ({}){}",
                    m.id,
                    m.original_filename,
                    left_in_place(&m, &snapshot)
                );
                removed += 1;
            }
            println!("Done. Removed {removed} asset(s).");
        }

        Command::Verify => {
            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);

            let assets = repo
                .fetch_all_hashes()
                .await
                .context("failed to list assets")?;
            let total = assets.len();
            let roots = repo.roots();
            let referenced = roots.reference_ids().await?;
            let (copies, _): (Vec<_>, Vec<_>) = assets
                .into_iter()
                .partition(|(id, _, _)| !referenced.contains(id));
            println!(
                "Verifying {total} asset(s) ({} copied, {} referenced)…",
                copies.len(),
                referenced.len()
            );

            let mut known = std::collections::HashSet::new();
            let (mut ok, mut corrupt, mut missing) = (0u32, 0u32, 0u32);
            let checked = verify_referenced(&roots).await?;
            // A shard file of a referenced asset is a copy a relink left
            // behind (stopped between switching the asset and deleting it).
            let leftover_of: std::collections::HashMap<String, (eidetic_core::AssetId, String)> =
                roots
                    .reference_assets()
                    .await?
                    .into_iter()
                    .map(|a| {
                        let root = a.locations.first().map_or_else(
                            || "<root>".to_string(),
                            |l| l.root_path.display().to_string(),
                        );
                        (a.hash.to_string(), (a.id, root))
                    })
                    .collect();
            for (id, expected, path) in copies {
                known.insert(expected.clone());
                let p = path.clone();
                let hashed = tokio::task::spawn_blocking(move || eidetic_ingest::hash_file(&p))
                    .await
                    .context("hash thread panicked")?;
                match hashed {
                    Ok(actual) if actual.to_string() == expected => ok += 1,
                    Ok(actual) => {
                        eprintln!(
                            "CORRUPT  {id}  {}\n  expected {expected}\n  actual   {actual}",
                            path.display()
                        );
                        corrupt += 1;
                    }
                    Err(e) => {
                        eprintln!("MISSING  {id}  {} ({e})", path.display());
                        missing += 1;
                    }
                }
            }

            // Orphans: CAS files (two-level hash shards) whose stem no row
            // claims. Derived trees (.thumbs/.playback/.faces) are skipped —
            // they are regenerable and cleaned by rm.
            let copied_ok = ok;
            let (mut orphans, mut leftovers) = (0u32, 0u32);
            let lib = &config.paths.library_dir;
            if lib.is_dir() {
                for shard in std::fs::read_dir(lib).into_iter().flatten().flatten() {
                    let name = shard.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with('.') || !shard.path().is_dir() || name.len() != 2 {
                        continue;
                    }
                    for sub in std::fs::read_dir(shard.path())
                        .into_iter()
                        .flatten()
                        .flatten()
                    {
                        for file in std::fs::read_dir(sub.path())
                            .into_iter()
                            .flatten()
                            .flatten()
                        {
                            let path = file.path();
                            let stem = path
                                .file_stem()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            if known.contains(&stem) {
                                continue;
                            }
                            if let Some((id, root)) = leftover_of.get(&stem) {
                                eprintln!(
                                    "LEFTOVER {} (copy of referenced asset {id}; `eidetic relink \
                                     {root} --drop-copies` removes it after re-hashing)",
                                    path.display()
                                );
                                leftovers += 1;
                            } else {
                                eprintln!("ORPHAN   {}", path.display());
                                orphans += 1;
                            }
                        }
                    }
                }
            }

            println!(
                "  copied     {copied_ok} ok, {corrupt} corrupt, {missing} missing{}",
                if leftovers > 0 {
                    format!(", {leftovers} leftover copy file(s) of referenced assets")
                } else {
                    String::new()
                }
            );
            println!(
                "  referenced {} ok, {} changed, {} offline, {} not checked (root unavailable)",
                checked.ok, checked.changed, checked.offline, checked.unchecked
            );
            ok += checked.ok;
            println!(
                "Done. {ok} ok, {corrupt} corrupt, {missing} missing, {} changed, {} offline \
                 ({OFFLINE_MEANING}), {} not checked (root unavailable), {orphans} orphan file(s).",
                checked.changed, checked.offline, checked.unchecked
            );
            if corrupt > 0 || missing > 0 || checked.changed > 0 {
                std::process::exit(1);
            }
        }

        Command::Search {
            query,
            limit,
            fields,
            json,
            person,
            scope,
            kind,
        } => {
            // Validate fields early to fail fast before any model loading.
            if let Some(ref f) = fields {
                for field in f {
                    if !VALID_FIELDS.contains(&field.as_str()) {
                        anyhow::bail!(
                            "Unknown field: '{field}'. Valid fields: {}",
                            VALID_FIELDS.join(", ")
                        );
                    }
                }
            }
            let filters = scope
                .parse()?
                .filters(person, project::parse_kind(kind, "--kind")?);

            let config = Config::from_env()?;
            let pool = eidetic_db::connect(&config)
                .await
                .context("failed to connect to database")?;
            let repo = eidetic_db::AssetsRepo::new(pool);
            // Before the model loads: a library embedded by another model
            // would otherwise download it just to be told to re-embed.
            repo.check_model(eidetic_ml::active_model()?.0).await?;

            let embed = project::siglip(config.paths.models_cache.clone());
            let (model_id, embs) = project::embed_texts(&embed, vec![query.clone()])
                .await?
                .context("text embedding failed; check your internet connection and that the SigLIP 2 model is downloaded")?;
            let query_emb = embs.concat();

            let results = repo
                .search(&query, query_emb.as_slice(), model_id, limit, &filters)
                .await
                .context("search failed")?;

            if results.is_empty() {
                println!("No results.");
                return Ok(());
            }
            // Hits whose original is on a root that is not there, marked.
            let ids: Vec<_> = results.iter().map(|r| r.id).collect();
            let roots = repo.roots();
            let offline = roots
                .offline(&ids, &roots.snapshot_for(&ids).await?)
                .await?;
            // This machine's own terminal: the full verdict, reason included.
            let screens = repo.screens().fetch(&ids).await?;

            if json {
                let arr: Vec<serde_json::Value> = results
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "offline": offline.get(&r.id).map(|o| serde_json::json!({
                                "root": o.root.as_ref().map(|p| p.to_string_lossy()),
                                "why": o.why.slug(),
                            })),
                            "path": r.storage_path.to_string_lossy(),
                            "score": r.score,
                            "date": r.date_taken.map(|d| d.to_rfc3339()),
                            "make": r.camera_make,
                            "model": r.camera_model,
                            "lat": r.latitude,
                            "lon": r.longitude,
                            "mime": r.mime_type,
                            "ts": r.frame_ts,
                            "speech": r.speech,
                            "screen": screens.get(&r.id),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&arr)?);
            } else if let Some(ref field_list) = fields {
                for r in &results {
                    let screen = screens.get(&r.id).map(|v| &v.screen);
                    println!(
                        "{}",
                        format_result(r, field_list, offline.get(&r.id), screen)
                    );
                }
            } else {
                for r in &results {
                    let mut mark = match offline.get(&r.id) {
                        Some(o) if o.root.is_some() => format!("\toffline: {}", offline_where(o)),
                        Some(_) => "\toffline: no known location".into(),
                        None => String::new(),
                    };
                    if let Some(v) = screens.get(&r.id).filter(|v| v.screen.is_marked()) {
                        mark.push_str(&format!("\tscreen: {}", v.screen.mark()));
                    }
                    match (&r.speech, r.frame_ts) {
                        (Some(said), Some(ts)) => println!(
                            "{}\t@{ts:.1}s\tsaid: {said:?}{mark}",
                            r.storage_path.display()
                        ),
                        (_, Some(ts)) => {
                            println!("{}\t@{ts:.1}s{mark}", r.storage_path.display())
                        }
                        _ => println!("{}{mark}", r.storage_path.display()),
                    }
                }
            }
        }
    }

    Ok(())
}

/// `--audio-start`: seconds into the track, or None for automatic.
#[derive(Debug, Clone, Copy)]
struct AudioStart(Option<f64>);

fn parse_audio_start(s: &str) -> Result<AudioStart, String> {
    if s.eq_ignore_ascii_case("auto") {
        return Ok(AudioStart(None));
    }
    match s.parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok(AudioStart(Some(v))),
        _ => Err(format!("expected seconds (0 or more) or auto, got {s:?}")),
    }
}

/// Read and check a recipe file the operator named, listing every problem.
fn load_recipe(path: &std::path::Path) -> anyhow::Result<recipe::Recipe> {
    use anyhow::Context;
    let bytes = project::read_bounded(path, recipe::MAX_BYTES, "recipe file")
        .with_context(|| format!("failed to read recipe {}", path.display()))?;
    recipe::parse(&bytes).map_err(|errors| {
        anyhow::anyhow!(
            "{} is not a valid recipe:\n  {}",
            path.display(),
            errors.join("\n  ")
        )
    })
}

/// `eidetic reel check-recipe`: validate, and show what the sections would
/// search for. Loads no model and opens no library.
fn check_recipe(path: &std::path::Path, params: &[String]) -> anyhow::Result<()> {
    let r = load_recipe(path)?;
    let given = recipe::parse_params(params)?;
    let orientation = r
        .orientation
        .map(|o| format!(", {}", o.name()))
        .unwrap_or_default();
    println!(
        "{}: valid recipe {:?} (format {}{orientation})",
        path.display(),
        r.name,
        r.recipe
    );
    for (name, p) in &r.params {
        let value = given.get(name).or(p.default.as_ref());
        println!(
            "  param {name}: {} [{}]",
            p.description,
            value.map_or("required".to_string(), |v| format!("= {v:?}"))
        );
    }
    // Fill in what is known; a missing value is reported, not fatal here.
    match recipe::plan(&r, &given) {
        Ok(sections) => {
            for s in sections {
                let names: Vec<String> = s.effects.iter().map(|e| e.name()).collect();
                let effect = if names.is_empty() {
                    String::new()
                } else {
                    format!(" [effect {}]", names.join(", else "))
                };
                println!("  {:?}: {}{effect}", s.role, s.queries.join(" | "));
            }
        }
        Err(e) => println!("  (queries not filled in: {e})"),
    }
    Ok(())
}

/// `reel edit`'s effect flags, as clap gathered them.
struct EffectFlags<'a> {
    /// `--add-effect`, four values per use.
    add: &'a [String],
    seed: Option<u32>,
    remove: &'a [usize],
    /// `--set-effect-params`, two values per use.
    set: &'a [String],
}

/// A `--add-effect`/`--set-effect-params` PARAMS value: a JSON object.
fn params_arg(flag: &str, s: &str) -> anyhow::Result<serde_json::Value> {
    use anyhow::Context;
    let v: serde_json::Value = serde_json::from_str(s)
        .with_context(|| format!("--{flag} expects its params as a JSON object, got {s:?}"))?;
    anyhow::ensure!(
        v.is_object(),
        "--{flag} expects its params as a JSON object, got {s:?}"
    );
    Ok(v)
}

/// `eidetic reel edit` (goals-v0.8.md phase 0): structured mutations of a
/// persisted cut list, then a re-render. Slot numbers are 1-based against
/// the cut list as last printed; combined ops are resolved against that
/// same numbering, then applied as pin/unpin → retime → transition → swap
/// → rotate → drop → reorder, effect ranges following the drops and the
/// reorder (see `project::apply_ops`).
#[allow(clippy::too_many_arguments)]
async fn reel_edit(
    project_path: &std::path::Path,
    swap: &[String],
    drop: &[usize],
    pin: &[usize],
    unpin: &[usize],
    retime: &[String],
    transition: &[String],
    rotate: &[String],
    look: Option<reel::Look>,
    reorder: Option<String>,
    fx: EffectFlags<'_>,
    output: Option<PathBuf>,
    export: Option<&str>,
    engine: reel::Engine,
    dry_run: bool,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use project::EditOp;

    // Flag pairs → structured ops. Number parsing happens here; slot
    // validation happens in apply_ops against the loaded project.
    let parse_slot = |flag: &str, s: &str| -> anyhow::Result<usize> {
        s.parse()
            .with_context(|| format!("--{flag} expects a slot number, got {s:?}"))
    };
    let mut ops: Vec<EditOp> = Vec::new();
    for &slot in pin {
        ops.push(EditOp::Pin { slot });
    }
    for &slot in unpin {
        ops.push(EditOp::Unpin { slot });
    }
    for c in retime.chunks(2) {
        ops.push(EditOp::Retime {
            slot: parse_slot("retime", &c[0])?,
            secs: c[1]
                .parse()
                .with_context(|| format!("--retime expects seconds, got {:?}", c[1]))?,
        });
    }
    for c in transition.chunks(2) {
        ops.push(EditOp::Transition {
            slot: parse_slot("transition", &c[0])?,
            style: c[1].clone(),
        });
    }
    for c in rotate.chunks(2) {
        ops.push(EditOp::Rotate {
            slot: parse_slot("rotate", &c[0])?,
            degrees: c[1]
                .parse()
                .with_context(|| format!("--rotate expects degrees, got {:?}", c[1]))?,
        });
    }
    let config = Config::from_env()?;
    for c in swap.chunks(2) {
        ops.push(project::cli_swap(parse_slot("swap", &c[0])?, &c[1], &config).await?);
    }
    for &slot in drop {
        ops.push(EditOp::Drop { slot });
    }
    if let Some(look) = look {
        ops.push(EditOp::Look { look });
    }
    if let Some(spec) = reorder {
        let order = spec
            .split(',')
            .map(|t| parse_slot("reorder", t.trim()))
            .collect::<anyhow::Result<Vec<usize>>>()?;
        ops.push(EditOp::Reorder { order });
    }
    for &effect in fx.remove {
        ops.push(EditOp::RemoveEffect { effect });
    }
    for c in fx.set.chunks(2) {
        ops.push(EditOp::SetEffectParams {
            effect: c[0].parse().with_context(|| {
                format!(
                    "--set-effect-params expects an effect number, got {:?}",
                    c[0]
                )
            })?,
            params: params_arg("set-effect-params", &c[1])?,
        });
    }
    for c in fx.add.chunks(4) {
        ops.push(EditOp::AddEffect {
            effect: eidetic_render::effects::EffectKind::parse(&c[0])?,
            first: parse_slot("add-effect", &c[1])?,
            last: parse_slot("add-effect", &c[2])?,
            params: params_arg("add-effect", &c[3])?,
            seed: fx.seed,
        });
    }

    let mut proj = project::ReelProject::load(project_path)?;
    // Before the edit, so a missing engine saves nothing. A joint the
    // engine cannot draw is refused only by the render, after the edit is
    // saved: whether it fits depends on the edited cut.
    if !dry_run {
        engine.check_installed(&config.paths.cache_dir)?;
    }
    let embed = project::siglip(config.paths.models_cache.clone());
    let notes = project::edit_for_save(&mut proj, &ops, &config, &embed).await?;
    // What renders the edited project (effects may have come or gone), so
    // a render that would be refused saves nothing either.
    let engine = if dry_run {
        engine
    } else {
        let resolved = engine.resolve(&proj.effects)?;
        resolved.check_installed(&config.paths.cache_dir)?;
        resolved
    };
    for note in &notes {
        eprintln!("{note}");
    }

    let render_output = match output {
        Some(o) => std::path::absolute(&o).unwrap_or(o),
        None => proj.output.clone(),
    };
    // Overwriting THIS project's previous render is the whole point of an
    // edit; anything else existing is protected like `reel -o` protects it.
    if render_output != proj.output && render_output.exists() {
        anyhow::bail!(
            "{} already exists; pass a different --output",
            render_output.display()
        );
    }
    proj.output = render_output;
    proj.save(project_path)?;
    proj.print_cut_list();
    if let Some(otio_path) = export_path(export, &proj.output)? {
        otio::export(&proj, &otio_path)?;
        println!("OTIO    {}", otio_path.display());
    }
    if dry_run {
        return Ok(());
    }

    println!("Rendering {}x{} @ 30fps…", proj.width, proj.height);
    let target = proj.render_target(false);
    let interrupted = render_stoppable(&proj, target, &config, engine).await?;
    println!("Wrote {}", proj.output.display());
    if interrupted {
        anyhow::bail!("interrupted (Ctrl-C) after the render had finished");
    }
    Ok(())
}

/// A failed render of a project with effects, with the way out: the
/// project is already saved, and an effect the render refused can be
/// removed from it. A render the user stopped gets no hint.
fn with_effect_hint(e: anyhow::Error, proj: &project::ReelProject) -> anyhow::Error {
    if proj.effects.is_empty() || CTRL_C.load(Ordering::SeqCst) {
        return e;
    }
    let p = project::ReelProject::path_for(&proj.output);
    e.context(format!(
        "the render failed; the project is saved at {p}. If an effect was refused, drop it \
         with `eidetic reel edit {p} --remove-effect N` (N as the error numbers it) and render \
         again",
        p = p.display()
    ))
}

/// `eidetic import --in-place`: register `dir` as a library root (or change
/// its stored excludes: `exclude` is added to them, or replaces them with
/// `replace`), then scan it as `eidetic rescan` does. Exits 1 when a file
/// failed.
async fn import_in_place(
    dir: &std::path::Path,
    exclude: &[String],
    replace: bool,
) -> anyhow::Result<()> {
    let patterns = exclude
        .iter()
        .map(|p| eidetic_core::roots::Pattern::parse(p))
        .collect::<Result<Vec<_>, _>>()?;
    let change = match (replace, patterns.is_empty()) {
        (true, _) => eidetic_db::ExcludeChange::Replace(patterns),
        (false, true) => eidetic_db::ExcludeChange::Keep,
        (false, false) => eidetic_db::ExcludeChange::Add(patterns),
    };
    let config = Config::from_env()?;
    let repo = eidetic_db::AssetsRepo::new(
        eidetic_db::connect(&config)
            .await
            .context("failed to connect to database")?,
    );
    let (root, changed) =
        eidetic_ingest::register_root(dir, change, &config, &repo.roots()).await?;
    let changed = match changed {
        eidetic_db::RootChange::New => "new".to_string(),
        eidetic_db::RootChange::Added(n) => format!("{n} exclude(s) added"),
        eidetic_db::RootChange::Replaced => "excludes replaced".to_string(),
        eidetic_db::RootChange::Unchanged => "unchanged".to_string(),
    };
    println!("Root       {} ({changed})", root.path.display());
    let geocoder = open_geocoder();
    let s = eidetic_ingest::rescan_root(&root, &repo, &config.paths, geocoder.as_ref()).await?;
    if let Some(why) = s.unavailable {
        if why == eidetic_core::roots::Availability::Empty {
            println!("Nothing to import: the directory is empty.");
        } else {
            println!(
                "{} is unavailable ({}); nothing changed.",
                root.path.display(),
                why.describe()
            );
        }
        return Ok(());
    }
    println!("Imported   {:>6} files", s.imported);
    println!(
        "Linked     {:>6} files already in the library (recorded as another location)",
        s.linked
    );
    for (label, n, what) in [
        ("Trusted", s.trusted, "files unchanged since the last scan"),
        ("Re-hashed", s.rehashed, "files"),
        ("Moved", s.moved, "files"),
        ("Edited", s.edited, "files (the new bytes are a new asset)"),
        (
            "Gone",
            s.gone,
            "paths (the asset is still elsewhere in the root)",
        ),
        ("Dropped", s.dropped, "paths (excluded)"),
        ("Missing", s.missing, "files"),
        ("Offline", s.offline, "assets"),
        ("Skipped", s.skipped, "files (not media)"),
    ] {
        println!("{label:<10} {n:>6} {what}");
    }
    println!("Failed     {:>6} files", s.failed.len());
    for (rel, e) in &s.failed {
        eprintln!("  {rel}: {e}");
    }
    if !s.failed.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

/// `eidetic rescan [<root>]`: rescan one registered root, or every one,
/// with a summary line per root. Exits 1 when a file failed.
async fn rescan(only: Option<&std::path::Path>) -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let repo = eidetic_db::AssetsRepo::new(
        eidetic_db::connect(&config)
            .await
            .context("failed to connect to database")?,
    );
    let roots = repo.roots().list_roots().await?;
    if roots.is_empty() {
        println!("No library roots yet; add one with `eidetic import --in-place <dir>`.");
        return Ok(());
    }
    let chosen = match only {
        None => roots,
        Some(arg) => {
            // The root as typed (it may be unmounted), else where it resolves.
            let typed = std::path::absolute(arg).unwrap_or_else(|_| arg.to_path_buf());
            let typed: PathBuf = typed.components().collect();
            let resolved = std::fs::canonicalize(arg).ok();
            let found = roots
                .iter()
                .find(|r| r.path == typed)
                .or_else(|| roots.iter().find(|r| Some(&r.path) == resolved.as_ref()));
            match found {
                Some(r) => vec![r.clone()],
                None => anyhow::bail!(
                    "{} is not a library root; the roots are:\n  {}",
                    arg.display(),
                    roots
                        .iter()
                        .map(|r| r.path.display().to_string())
                        .collect::<Vec<_>>()
                        .join("\n  ")
                ),
            }
        }
    };
    let geocoder = open_geocoder();
    let mut failed = false;
    for root in &chosen {
        let s = eidetic_ingest::rescan_root(root, &repo, &config.paths, geocoder.as_ref()).await?;
        if let Some(why) = s.unavailable {
            println!(
                "{}: unavailable ({}) — nothing changed",
                root.path.display(),
                why.describe()
            );
            continue;
        }
        println!(
            "{}: {} trusted, {} re-hashed, {} imported, {} linked, {} moved, {} edited, {} gone, \
             {} dropped, {} missing, {} offline, {} skipped, {} failed",
            root.path.display(),
            s.trusted,
            s.rehashed,
            s.imported,
            s.linked,
            s.moved,
            s.edited,
            s.gone,
            s.dropped,
            s.missing,
            s.offline,
            s.skipped,
            s.failed.len()
        );
        for (rel, e) in &s.failed {
            eprintln!("  {rel}: {e}");
        }
        failed |= !s.failed.is_empty();
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

/// What `stats` and `verify` mean by offline, the count
/// [`eidetic_db::RootsRepo::offline_ids`] gives.
const OFFLINE_MEANING: &str = "referenced assets with no present location";

/// `eidetic relink <dir> [--drop-copies [--dry-run]]` (ADR-0016 §8): link
/// the files under `dir` to the assets that have their bytes, then, with
/// `drop_copies`, switch the linked copy assets to those files and delete
/// their copies. Exits 1 when a file failed to link or a copy was kept or
/// could not be dropped, and after a Ctrl-C between assets.
async fn relink(dir: &std::path::Path, drop_copies: bool, dry_run: bool) -> anyhow::Result<()> {
    use std::ops::ControlFlow;
    let config = Config::from_env()?;
    let repo = eidetic_db::AssetsRepo::new(
        eidetic_db::connect(&config)
            .await
            .context("failed to connect to database")?,
    );
    let target = eidetic_ingest::relink_target(dir, &config, &repo.roots()).await?;
    let root = target.root.path.display().to_string();
    match target.how {
        eidetic_ingest::RootHow::New => println!("Root       {root} (new)"),
        eidetic_ingest::RootHow::Existing => println!("Root       {root} (existing)"),
        eidetic_ingest::RootHow::Inside => {
            println!(
                "Root       {root} (existing; relinking {} only)",
                target.under
            )
        }
    }
    let s = eidetic_ingest::relink(&target, &repo).await?;
    for (label, n, what) in [
        (
            "Linked",
            s.linked,
            "files (now a location of the asset with their bytes)",
        ),
        ("Already linked", s.already, "files"),
        (
            "No match",
            s.no_match.len() as u32,
            "files (their bytes are not in the library; nothing was imported)",
        ),
        ("Skipped", s.skipped, "files (not media, or CHANGED)"),
        ("Failed", s.failed.len() as u32, "files"),
    ] {
        println!("{label:<14} {n:>6} {what}");
    }
    for rel in &s.no_match {
        eprintln!("NO MATCH  {rel}");
    }
    for rel in &s.changed {
        eprintln!(
            "CHANGED   {rel} (its bytes are no longer its asset's; `eidetic rescan {root}` \
             follows the edit)"
        );
    }
    for (rel, e) in &s.failed {
        eprintln!("FAILED    {rel}: {e}");
    }
    if !s.no_match.is_empty() {
        println!(
            "Files that match nothing stay where they are: `eidetic import --in-place {root}` \
             imports them, and so does any later `eidetic rescan` of the root, unless excluded."
        );
    }
    let mut failed = !s.failed.is_empty();
    if !drop_copies {
        if failed {
            std::process::exit(1);
        }
        return Ok(());
    }

    // From here a Ctrl-C stops between two assets, each left whole.
    watch_ctrl_c();
    let d =
        eidetic_ingest::drop_copies(&target, &repo, &config.paths.library_dir, dry_run, |step| {
            use eidetic_ingest::DropStep;
            let list = |copies: &[PathBuf]| {
                copies
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            match step {
                DropStep::Dropped { .. } => {}
                DropStep::WouldDrop {
                    asset,
                    reference,
                    copies,
                    bytes,
                } => println!(
                    "WOULD DROP  {asset}  {} ({}); it would read {}",
                    list(copies),
                    format_bytes(*bytes),
                    reference.display()
                ),
                DropStep::Kept {
                    asset,
                    reference,
                    copies,
                    got,
                } => eprintln!(
                    "KEPT    {asset}  {}: {} holds other bytes ({got}); that location was \
                     dropped and the copy stays",
                    list(copies),
                    reference.display()
                ),
                DropStep::WouldKeep {
                    asset,
                    reference,
                    copies,
                } => eprintln!(
                    "WOULD KEEP  {asset}  {}: {} changed size or mtime since it was linked (a \
                     real run re-hashes it)",
                    list(copies),
                    reference.display()
                ),
                DropStep::Failed { asset, error } => eprintln!("FAILED  {asset}: {error}"),
                DropStep::Outside { asset, copy } => eprintln!(
                    "LEFT    {asset}  {} is outside the library directory; left in place",
                    copy.display()
                ),
            }
            if CTRL_C.load(Ordering::SeqCst) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .await?;
    if dry_run {
        println!(
            "Would drop {} copies, freeing {}; nothing was deleted (each original is re-hashed \
             before its copy goes)",
            d.dropped,
            format_bytes(d.freed)
        );
    } else {
        println!(
            "Dropped {} copies, freed {}",
            d.dropped,
            format_bytes(d.freed)
        );
    }
    if d.kept + d.failed + d.outside > 0 {
        let kept = if dry_run {
            format!("Would keep {} (original changed since linked)", d.kept)
        } else {
            format!("Kept {} (original differs)", d.kept)
        };
        println!(
            "{kept}, failed {}, left {} outside the library directory",
            d.failed, d.outside
        );
    }
    if d.interrupted {
        println!("Interrupted (Ctrl-C); every asset is whole; re-run to continue.");
    }
    // A dry run keeps nothing: its WOULD KEEP is a guess from size and mtime.
    failed |= (d.kept > 0 && !dry_run) || d.failed > 0 || d.interrupted;
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

/// What `verify` found among the files referenced in place.
#[derive(Default)]
struct RefChecks {
    ok: u32,
    changed: u32,
    /// Referenced assets offline after the pass, by the one rule.
    offline: usize,
    /// Locations on roots that are not available.
    unchecked: u32,
}

/// `verify` for referenced assets (ADR-0016): every location on an
/// available root is re-hashed. A missing file, or one that is no longer a
/// regular file or is reached through a symbolic link
/// ([`eidetic_db::roots::file_matches`]), is OFFLINE and its location is
/// marked missing until a rescan sees it again; one whose bytes differ is
/// CHANGED and its location is dropped from the database (the next rescan
/// imports the new bytes as a new asset); an unavailable root is reported
/// once with how many files it holds. A referenced asset with no location
/// is OFFLINE and no file is opened. A marked-missing file found again is
/// reported, and left marked for a rescan to clear. The offline count is
/// per asset, from [`eidetic_db::RootsRepo::offline_ids`] after the pass.
/// Nothing inside a root is written.
async fn verify_referenced(roots: &eidetic_db::RootsRepo) -> anyhow::Result<RefChecks> {
    use eidetic_db::Fate;
    let snapshot = roots.snapshot().await?;
    let mut checks = RefChecks::default();
    let mut away: std::collections::BTreeMap<PathBuf, u32> = Default::default();
    for asset in roots.reference_assets().await? {
        if asset.locations.is_empty() {
            eprintln!(
                "OFFLINE  {}  (no known location; last at {}) — `eidetic rm {}` removes it",
                asset.id,
                asset.storage_path.display(),
                asset.id
            );
            continue;
        }
        let expected = asset.hash.to_string();
        for loc in &asset.locations {
            let Some(state) = snapshot
                .get(loc.root)
                .filter(|r| r.availability.is_available())
            else {
                *away.entry(loc.root_path.clone()).or_default() += 1;
                continue;
            };
            let path = eidetic_db::roots::join_rel(&loc.root_path, &loc.rel);
            let (p, canonical) = (path.clone(), state.canonical_file(&loc.rel));
            let hashed = tokio::task::spawn_blocking(move || {
                eidetic_db::roots::file_matches(&p, &canonical, None)
                    .then(|| eidetic_ingest::hash_file(&p))
            })
            .await
            .context("hash thread panicked")?;
            let fate = match hashed {
                Some(Ok(actual)) if actual.to_string() == expected => {
                    checks.ok += 1;
                    if loc.missing {
                        eprintln!(
                            "OFFLINE  {}  {} (marked missing, though the file is back; `eidetic \
                             rescan {}` brings it back)",
                            asset.id,
                            path.display(),
                            loc.root_path.display()
                        );
                    }
                    None
                }
                Some(Ok(actual)) => {
                    eprintln!(
                        "CHANGED  {}  {}\n  expected {expected}\n  got      {actual}\n  location \
                         dropped; `eidetic rescan {}` imports the new bytes as a new asset",
                        asset.id,
                        path.display(),
                        loc.root_path.display()
                    );
                    checks.changed += 1;
                    Some(Fate::Changed)
                }
                Some(Err(e)) => {
                    eprintln!("OFFLINE  {}  {} ({e})", asset.id, path.display());
                    Some(Fate::Missing)
                }
                None => {
                    eprintln!(
                        "OFFLINE  {}  {} (not there, not a regular file, or reached through a \
                         symbolic link)",
                        asset.id,
                        path.display()
                    );
                    Some(Fate::Missing)
                }
            };
            if let Some(fate) = fate {
                roots
                    .settle_location(loc.root, &loc.rel, fate, &snapshot)
                    .await?;
            }
        }
    }
    for (root, n) in away {
        eprintln!("UNAVAILABLE  {} ({n} file(s) not checked)", root.display());
        checks.unchecked += n;
    }
    checks.offline = roots.offline_ids(&snapshot).await?.len();
    Ok(checks)
}

/// What `rm` says about the files inside library roots it left alone: where
/// they are and how to keep a rescan from importing them again, by whether
/// `snapshot` found their roots mounted.
fn left_in_place(m: &eidetic_db::RemovalManifest, snapshot: &eidetic_db::Snapshot) -> String {
    if m.locations.is_empty() {
        return if m.referenced {
            "; it had no known original, so nothing was left in a root".into()
        } else {
            String::new()
        };
    }
    let (here, away): (Vec<_>, Vec<_>) = m.locations.iter().partition(|(root, _)| {
        snapshot
            .roots()
            .iter()
            .any(|r| r.path == *root && r.availability.is_available())
    });
    let mut said = String::new();
    if let Some((root, _)) = here.first() {
        let files: Vec<String> = here.iter().map(|(_, f)| f.display().to_string()).collect();
        let root = root.display();
        said.push_str(&format!(
            "; the original was left in place: {}. The next `eidetic rescan {root}` imports it \
             again; to keep it out, move it out of the root or run `eidetic import --in-place \
             {root} --exclude <pattern>` (added to the root's excludes)",
            files.join(", ")
        ));
    }
    if !away.is_empty() {
        let mut roots: Vec<String> = away.iter().map(|(r, _)| r.display().to_string()).collect();
        roots.dedup();
        said.push_str(&format!(
            "; the original was left in place on {} (not mounted), and a rescan with it mounted \
             imports it again unless excluded",
            roots.join(", ")
        ));
    }
    said
}

/// The items of a background pass's backlog whose originals can be read
/// now (ADR-0016), each pointed at its file; `original` gives an item's
/// asset and its path. A referenced asset whose original is offline, or
/// changed since the last rescan, or has no known file is held back, not
/// failed, with one line per kind on stderr. Only the roots of referenced
/// assets are probed.
pub(crate) async fn readable_originals<T>(
    repo: &eidetic_db::AssetsRepo,
    items: Vec<T>,
    original: impl Fn(&mut T) -> (eidetic_core::AssetId, &mut PathBuf),
) -> anyhow::Result<Vec<T>> {
    let mut items = items;
    let ids: Vec<_> = items.iter_mut().map(|t| original(t).0).collect();
    if ids.is_empty() {
        return Ok(items);
    }
    let roots = repo.roots();
    let snapshot = roots.snapshot_for(&ids).await?;
    let found = roots.originals(&ids, &snapshot).await?;
    let (mut offline, mut no_location) = (0usize, 0usize);
    items.retain_mut(|t| {
        let (id, path) = original(t);
        match found.get(&id) {
            Some(eidetic_db::Original::Path(p)) => {
                p.clone_into(path);
                true
            }
            Some(eidetic_db::Original::Offline(o)) => {
                if o.why == eidetic_db::Why::NoLocation {
                    no_location += 1;
                } else {
                    offline += 1;
                }
                false
            }
            None => true,
        }
    });
    if offline > 0 {
        eprintln!(
            "Skipping {offline} asset(s) whose original is offline or changed since the last \
             rescan (mount the root and run `eidetic rescan`)"
        );
    }
    if no_location > 0 {
        eprintln!(
            "Skipping {no_location} asset(s) with no known original (`eidetic rm` removes them)"
        );
    }
    Ok(items)
}

/// Render `proj` to `target` with `engine`, resolved against the project's
/// effects (`auto` picks the effects engine for them). An effects-engine
/// render stops on Ctrl-C: its processes lead their own groups, which the
/// terminal's Ctrl-C misses, so they are killed here, and the render may not
/// publish after it (any earlier file at the target stays). `Ok(true)` means
/// Ctrl-C came only once the render had been published; a Ctrl-C that
/// arrived since an earlier effects-engine render (between variations, say)
/// stops this one before it starts. Other engines keep Ctrl-C's default
/// until an effects-engine render has taken it over: it ends the process.
async fn render_stoppable(
    proj: &project::ReelProject,
    mut target: project::RenderTarget,
    config: &Config,
    engine: reel::Engine,
) -> anyhow::Result<bool> {
    anyhow::ensure!(
        !CTRL_C.load(Ordering::SeqCst),
        "interrupted (Ctrl-C) before rendering {}",
        target.path.display()
    );
    let engine = engine.resolve(&proj.effects)?;
    let paths = &config.paths;
    let repo = eidetic_db::AssetsRepo::new(
        eidetic_db::connect(config)
            .await
            .context("failed to connect to database")?,
    );
    if engine != reel::Engine::Hyperframes {
        for note in project::render_project(proj, &target, paths, &repo, engine).await? {
            eprintln!("note: {note}");
        }
        return Ok(false);
    }
    let earlier = target.before_publish.take();
    target.before_publish = Some(Arc::new(move || {
        anyhow::ensure!(!CTRL_C.load(Ordering::SeqCst), "interrupted (Ctrl-C)");
        earlier.as_ref().map_or(Ok(()), |check| check())
    }));
    let render = project::render_project(proj, &target, paths, &repo, engine);
    match kill_groups_on_ctrl_c(render).await {
        (Err(e), true) => {
            // A failed engine run keeps its composition to debug; one the
            // user stopped is not a failure, and ProRes segments are large.
            let kept = e.chain().find_map(|cause| match cause.downcast_ref() {
                Some(eidetic_render::Error::Render {
                    composition,
                    source,
                }) => Some((composition, source)),
                _ => None,
            });
            if let Some((composition, source)) = kept {
                let _ = std::fs::remove_dir_all(composition);
                return Err(anyhow::anyhow!(
                    "render interrupted (Ctrl-C); its composition was removed: {source}"
                ));
            }
            Err(e.context("render interrupted (Ctrl-C)"))
        }
        (result, interrupted) => result.map(|notes| {
            for note in notes {
                eprintln!("note: {note}");
            }
            interrupted
        }),
    }
}

/// Set by the listener [`watch_ctrl_c`] starts, once Ctrl-C has arrived.
static CTRL_C: AtomicBool = AtomicBool::new(false);

/// Take Ctrl-C over for the rest of the process: tokio keeps its handler
/// once installed, so from then on a Ctrl-C only sets [`CTRL_C`], also
/// between renders. Starts the listener once.
fn watch_ctrl_c() {
    static WATCHING: std::sync::Once = std::sync::Once::new();
    WATCHING.call_once(|| {
        tokio::spawn(async {
            while tokio::signal::ctrl_c().await.is_ok() {
                CTRL_C.store(true, Ordering::SeqCst);
            }
        });
    });
}

/// Run `fut`, and once Ctrl-C has arrived kill the effects engine's process
/// groups every 100 ms until it returns: they lead their own groups, so the
/// terminal's Ctrl-C misses them, and each later engine step starts a fresh
/// one. Returns `fut`'s output and whether Ctrl-C had arrived.
async fn kill_groups_on_ctrl_c<F: std::future::Future>(fut: F) -> (F::Output, bool) {
    watch_ctrl_c();
    tokio::pin!(fut);
    loop {
        if CTRL_C.load(Ordering::SeqCst) {
            eidetic_ingest::subprocess::kill_running_groups();
        }
        tokio::select! {
            out = &mut fut => return (out, CTRL_C.load(Ordering::SeqCst)),
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
    }
}

/// `eidetic embed --backfill-sideways`: score embedded video moments of the
/// active model that have no orientation scores, or none for upside-down
/// content (scored before migration 013), and, under a model with photo
/// thresholds, its unscored photos (migration 014). Each frame or photo is
/// decoded again and embedded four ways (as it is, turned a quarter either
/// way and turned 180°) and all four scores are written; stored embeddings
/// are untouched. One that cannot be decoded stays unscored and is listed
/// again next run.
async fn backfill_sideways_scores(
    repo: &eidetic_db::AssetsRepo,
    models_dir: &std::path::Path,
) -> anyhow::Result<()> {
    let (model_id, _dim) =
        eidetic_ml::active_model().context("failed to resolve the active embedding model")?;
    if !eidetic_ml::orientation::calibrated(model_id) {
        println!(
            "Sideways and upside-down detection is calibrated for base and so400m only; \
             {model_id} moments are not scored. Turn clips by hand with \
             `eidetic reel edit --rotate`."
        );
        return Ok(());
    }
    let backlog = repo
        .fetch_sideways_backlog(model_id)
        .await
        .context("failed to list unscored video moments")?;
    // Photos only where the model's single-frame scores are usable.
    let photos = if eidetic_ml::orientation::photo_calibration(model_id).is_some() {
        repo.fetch_photo_sideways_backlog(model_id)
            .await
            .context("failed to list unscored photos")?
    } else {
        Vec::new()
    };
    let backlog = readable_originals(repo, backlog, |b| (b.id, &mut b.storage_path)).await?;
    let photos = readable_originals(repo, photos, |(id, path)| (*id, path)).await?;
    let checks_photos = eidetic_ml::orientation::photo_calibration(model_id).is_some();
    if backlog.is_empty() && photos.is_empty() {
        println!(
            "Every embedded video moment{} already has its orientation scores.",
            if checks_photos { " and photo" } else { "" }
        );
        return Ok(());
    }
    // Photos need no ffmpeg: score them, and skip the videos with a note.
    let videos_need_ffmpeg = !backlog.is_empty() && eidetic_ingest::video::ffmpeg().is_none();
    if videos_need_ffmpeg && photos.is_empty() {
        anyhow::bail!(
            "sideways backfill needs ffmpeg for videos; install it (or set EIDETIC_FFMPEG_PATH) \
             and re-run"
        );
    }
    let backlog = if videos_need_ffmpeg {
        eprintln!(
            "ffmpeg is not installed: scoring photos only; install it (or set \
             EIDETIC_FFMPEG_PATH) and re-run for the {} video(s).",
            backlog.len()
        );
        Vec::new()
    } else {
        backlog
    };
    let models_dir = models_dir.to_path_buf();
    let mut embedder =
        tokio::task::spawn_blocking(move || eidetic_ml::SiglipEmbedder::load(&models_dir))
            .await
            .context("model load thread panicked")?
            .context("failed to load the embedding model")?;
    let (done, total) = (photos.len(), backlog.len() + photos.len());
    let (mut scored, mut unscorable) = (0usize, 0usize);
    for (i, (id, path)) in photos.into_iter().enumerate() {
        let decode = path.clone();
        let (back, scores) = tokio::task::spawn_blocking(move || {
            let scores = eidetic_ml::image_io::load_oriented_image(&decode)
                .ok()
                .and_then(|img| {
                    let v = embedder.embed_image(&img).ok()?;
                    embedder.sideways_scores(&img, &v).ok().flatten()?.row()
                });
            (embedder, scores)
        })
        .await
        .context("sideways thread panicked")?;
        embedder = back;
        match scores {
            Some(s) => {
                repo.store_photo_sideways(id, model_id, s)
                    .await
                    .context("failed to store sideways scores")?;
                scored += 1;
            }
            None => unscorable += 1,
        }
        println!("[{}/{total}] {}", i + 1, path.display());
    }
    for (i, video) in backlog.into_iter().enumerate() {
        let path = video.storage_path.clone();
        let timestamps = video.timestamps.clone();
        let (back, results) = tokio::task::spawn_blocking(move || {
            let mut results: Vec<(f64, Option<[f32; 4]>)> = Vec::new();
            let sdr = eidetic_ingest::video::sdr_filter(&path);
            for ts in timestamps {
                let frame = match eidetic_ingest::video::extract_frame(&path, ts, sdr) {
                    // A wedged decoder would wait out the same deadline at
                    // every remaining moment; those stay unscored.
                    Err(eidetic_ingest::Error::SubprocessTimeout { .. }) => break,
                    other => other.ok().flatten(),
                };
                let scores = frame.and_then(|frame| {
                    let v = embedder.embed_image(&frame).ok()?;
                    embedder.sideways_scores(&frame, &v).ok().flatten()?.row()
                });
                results.push((ts, scores));
            }
            (embedder, results)
        })
        .await
        .context("sideways thread panicked")?;
        embedder = back;
        let ok: Vec<(f64, [f32; 4])> = results
            .iter()
            .filter_map(|(ts, s)| s.map(|s| (*ts, s)))
            .collect();
        unscorable += results.len() - ok.len();
        scored += ok.len();
        repo.store_frame_sideways(video.id, model_id, &ok)
            .await
            .context("failed to store sideways scores")?;
        println!(
            "[{}/{total}] {} ({}/{} moment(s) scored)",
            done + i + 1,
            video.storage_path.display(),
            ok.len(),
            results.len()
        );
    }
    println!(
        "Done. Scored {scored} photo(s) and video moment(s); {unscorable} could not be decoded \
         or scored and stay listed for the next run."
    );
    Ok(())
}

/// `eidetic embed --backfill-motion`: measure motion for embedded video
/// moments that have none, decoding each moment's frame and its companion.
/// Embeddings are untouched and no model loads. A moment that still cannot
/// be measured stays NULL (unknown) and is listed again next run.
async fn backfill_motion_scores(repo: &eidetic_db::AssetsRepo) -> anyhow::Result<()> {
    if eidetic_ingest::video::ffmpeg().is_none() {
        anyhow::bail!(
            "motion backfill needs ffmpeg; install it (or set EIDETIC_FFMPEG_PATH) and re-run"
        );
    }
    let backlog = repo
        .fetch_motion_backlog()
        .await
        .context("failed to list unmeasured video moments")?;
    let backlog = readable_originals(repo, backlog, |b| (b.id, &mut b.storage_path)).await?;
    if backlog.is_empty() {
        println!("Every embedded video moment already has a motion score.");
        return Ok(());
    }
    let total = backlog.len();
    let (mut measured, mut unmeasurable) = (0usize, 0usize);
    for (i, video) in backlog.into_iter().enumerate() {
        let path = video.storage_path.clone();
        let (duration, timestamps) = (video.duration_secs, video.timestamps.clone());
        let results = tokio::task::spawn_blocking(move || {
            let sdr = eidetic_ingest::video::sdr_filter(&path);
            timestamps
                .into_iter()
                .map(|ts| {
                    let motion = eidetic_ingest::video::extract_frame(&path, ts, sdr)
                        .ok()
                        .flatten()
                        .and_then(|frame| {
                            eidetic_ingest::motion::motion_at(&path, &frame, ts, duration, sdr)
                                .ok()
                                .flatten()
                        });
                    (ts, motion)
                })
                .collect::<Vec<_>>()
        })
        .await
        .context("motion thread panicked")?;
        let ok: Vec<(f64, f32)> = results
            .iter()
            .filter_map(|(ts, m)| m.map(|m| (*ts, m)))
            .collect();
        unmeasurable += results.len() - ok.len();
        measured += ok.len();
        repo.store_frame_motion(video.id, &ok)
            .await
            .context("failed to store motion scores")?;
        println!(
            "[{}/{total}] {} ({}/{} moment(s) measured)",
            i + 1,
            video.storage_path.display(),
            ok.len(),
            results.len()
        );
    }
    println!("Done. Measured {measured} moment(s); {unmeasurable} left unknown.");
    Ok(())
}

/// A video's scene boundaries: detected once (a full decode), persisted,
/// and reused forever after. The embed and faces passes both sample from
/// them, so whichever runs first pays the decode.
async fn video_scenes(
    repo: &eidetic_db::AssetsRepo,
    id: eidetic_core::AssetId,
    path: &std::path::Path,
) -> anyhow::Result<Vec<f64>> {
    use anyhow::Context;
    Ok(
        match repo
            .fetch_video_scenes(id)
            .await
            .context("failed to load scene boundaries")?
        {
            Some(scenes) => scenes,
            None => {
                let p = path.to_path_buf();
                let detected =
                    tokio::task::spawn_blocking(move || eidetic_ingest::video::detect_scenes(&p))
                        .await
                        .context("scene detection thread panicked")?;
                match detected {
                    Ok(Some(s)) => {
                        repo.store_video_scenes(id, &s)
                            .await
                            .context("failed to store scene boundaries")?;
                        s
                    }
                    // ffmpeg missing or the file wouldn't decode for detection:
                    // fall back to even sampling rather than blocking the pass.
                    Ok(None) => Vec::new(),
                    Err(e) => {
                        tracing::warn!(path = %path.display(), error = %e,
                        "scene detection failed; using even sampling");
                        Vec::new()
                    }
                }
            }
        },
    )
}

/// Turn per-frame video detections into rows worth storing: a stricter
/// quality gate than photos (video crops carry motion blur and compression
/// artifacts — the known cluster-poisoning failure mode), then near-identical
/// embeddings across the sampled frames collapse to their best-scoring
/// instance so one person lingering through a clip becomes one face, not
/// five.
fn video_faces_to_record(
    asset_id: eidetic_core::AssetId,
    per_ts: &[(f64, Vec<eidetic_ml::AnalyzedFace>)],
) -> Vec<eidetic_db::NewFace> {
    const MIN_VIDEO_FACE_SCORE: f32 = 0.7;
    const MIN_VIDEO_FACE_PIXELS: f32 = 48.0;
    /// Cosine similarity above which two detections are the same face.
    const DEDUP_SIMILARITY: f32 = 0.9;

    let mut candidates: Vec<(f64, &eidetic_ml::AnalyzedFace)> = per_ts
        .iter()
        .flat_map(|(ts, faces)| faces.iter().map(move |f| (*ts, f)))
        .filter(|(_, f)| {
            f.detection.score >= MIN_VIDEO_FACE_SCORE
                && f.detection.bbox.max_side() >= MIN_VIDEO_FACE_PIXELS
        })
        .collect();
    // Best score first, so the kept instance of each near-dup group is the
    // sharpest crop of that person.
    candidates.sort_by(|a, b| b.1.detection.score.total_cmp(&a.1.detection.score));

    let mut kept: Vec<(f64, &eidetic_ml::AnalyzedFace)> = Vec::new();
    for (ts, face) in candidates {
        let dup = kept.iter().any(|(_, k)| {
            face.embedding
                .iter()
                .zip(&k.embedding)
                .map(|(a, b)| a * b)
                .sum::<f32>()
                > DEDUP_SIMILARITY
        });
        if !dup {
            kept.push((ts, face));
        }
    }

    kept.into_iter()
        .map(|(ts, f)| eidetic_db::NewFace {
            asset_id,
            bbox: (
                f.detection.bbox.x,
                f.detection.bbox.y,
                f.detection.bbox.width,
                f.detection.bbox.height,
            ),
            landmarks: f.detection.landmarks.as_template_order(),
            score: f.detection.score,
            embedding: f.embedding.clone(),
            ts_secs: Some(ts),
        })
        .collect()
}

/// What one clustering pass did.
struct ClusterSummary {
    attached: usize,
    new_people: usize,
    unassigned: usize,
    /// True when the run was skipped because nothing that clustering depends
    /// on has changed since the last completed run.
    skipped: bool,
}

/// Assign stored faces to people (ADR-0010).
///
/// Two phases, in order:
///   1. every unassigned face is offered to the people that already exist;
///   2. whatever is left goes through Chinese Whispers to propose new people.
///
/// Phase 1 first is deliberate: extending a known person is cheaper and more
/// reliable than inventing one, and it stops a new candidate being created for
/// someone who is already named. Phase 1 honours must-not-link against every
/// member of a person (exemplar or not, any model, photo or video) and against
/// faces attached earlier in the same run.
///
/// Faces the user has pinned are never touched — the repo enforces that in SQL,
/// and they are also skipped here so they cannot be counted as work.
async fn cluster_faces(repo: &eidetic_db::FacesRepo) -> anyhow::Result<ClusterSummary> {
    use anyhow::Context;
    use eidetic_db::cluster;

    let params = cluster::ClusterParams::default();

    // Clustering must only ever see one recognition model's vectors: cosine
    // distance across models is noise even when the widths agree.
    let (_, embedder_id) =
        eidetic_ml::face::active_models().context("failed to resolve the active face models")?;

    let (must_link, must_not_link) = repo.fetch_links().await.context("failed to load links")?;
    let rejections = repo
        .fetch_rejections()
        .await
        .context("failed to load rejections")?;

    // Build each existing person's exemplars from the faces already attributed
    // to them. Recomputed per run rather than cached: it is cheap at this scale
    // and a stale exemplar set silently degrades every future assignment.
    let all = repo
        .fetch_embeddings(false, embedder_id)
        .await
        .context("failed to load face embeddings")?;

    // The periodic pass is all-pairs over the leftover pool, and leftovers
    // only grow — so skip the whole run when its inputs match the last
    // completed one. Clustering is deterministic: same inputs, same result.
    let fp = cluster::fingerprint(
        &all,
        &rejections,
        &must_link,
        &must_not_link,
        &params,
        embedder_id,
    );
    if repo
        .fetch_cluster_fingerprint()
        .await
        .context("failed to load cluster state")?
        .is_some_and(|stored| stored == fp)
    {
        return Ok(ClusterSummary {
            attached: 0,
            new_people: 0,
            unassigned: all.iter().filter(|f| f.person_id.is_none()).count(),
            skipped: true,
        });
    }

    let constraints = cluster::Constraints::new(rejections, must_link, must_not_link);

    let mut by_person: std::collections::HashMap<eidetic_core::PersonId, Vec<&_>> =
        std::collections::HashMap::new();
    for face in &all {
        // Video faces never serve as exemplars: a blurred video crop that
        // matched correctly would still drag the person's matching set
        // toward low quality (goals-v0.5.md #2).
        if face.ts_secs.is_some() {
            continue;
        }
        if let Some(p) = face.person_id {
            by_person.entry(p).or_default().push(face);
        }
    }

    let people: Vec<cluster::PersonExemplars> = by_person
        .iter()
        .map(|(&person, faces)| {
            let picked = cluster::select_exemplars(faces.as_slice(), params.max_exemplars);
            cluster::PersonExemplars {
                person,
                exemplars: picked
                    .into_iter()
                    .map(|i| faces[i].embedding.clone())
                    .collect(),
            }
        })
        .collect();

    // Phase 1: offer unassigned faces to existing people. Membership is read
    // across every model and source, not just `all`, so a split face is kept
    // out of any person holding its partner.
    let members = repo
        .fetch_face_persons()
        .await
        .context("failed to load face memberships")?;
    let unassigned: Vec<&eidetic_db::FaceEmbedding> =
        all.iter().filter(|f| f.person_id.is_none()).collect();
    let picks =
        cluster::assign_all_to_existing(&unassigned, &people, members, &constraints, &params);
    let mut attached = 0usize;
    let mut still_unassigned = Vec::new();
    for (face, pick) in unassigned.into_iter().zip(picks) {
        match pick {
            Some(person) => {
                repo.assign_face(face.id, person, false)
                    .await
                    .context("failed to assign face")?;
                attached += 1;
            }
            None => still_unassigned.push(face.clone()),
        }
    }

    // Phase 2: propose new people from what is left — photo faces only.
    // Video faces may match existing people (phase 1) but must never seed a
    // cluster: compression artifacts make them false bridges between people.
    let seed_pool: Vec<_> = still_unassigned
        .iter()
        .filter(|f| f.ts_secs.is_none())
        .cloned()
        .collect();
    let proposed = cluster::propose_people(&seed_pool, &constraints, &params);
    let mut grouped = 0usize;
    for group in &proposed {
        let person = repo
            .create_person()
            .await
            .context("failed to create person")?;
        for &face in &group.faces {
            repo.assign_face(face, person, false)
                .await
                .context("failed to assign face to new person")?;
            grouped += 1;
        }
    }

    // Store the fingerprint of the state this run left behind — phase 1/2
    // assignments changed person_ids, so hashing the pre-run inputs would
    // never match the next run's. Constraint lists cannot change mid-run
    // (single writer), so only faces are re-read.
    let after = repo
        .fetch_embeddings(false, embedder_id)
        .await
        .context("failed to reload face embeddings")?;
    let (must_link, must_not_link) = repo.fetch_links().await.context("failed to load links")?;
    let rejections = repo
        .fetch_rejections()
        .await
        .context("failed to load rejections")?;
    let fp_after = cluster::fingerprint(
        &after,
        &rejections,
        &must_link,
        &must_not_link,
        &params,
        embedder_id,
    );
    repo.store_cluster_fingerprint(&fp_after)
        .await
        .context("failed to store cluster state")?;

    Ok(ClusterSummary {
        attached,
        new_people: proposed.len(),
        unassigned: still_unassigned.len() - grouped,
        skipped: false,
    })
}

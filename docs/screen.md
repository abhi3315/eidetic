# The local screen

`eidetic screen` runs a vision model on your own machine over every photo
and video and stores what it thinks of each one: a 1-10 score, some flags
and a one-line reason. Reels then use that as a screen, not as a picker:
a shot flagged private is never planned, and a screenshot or a receipt is
placed only when nothing else is left. It is a signal you override, not a
decision. Nothing runs unless you invoke the command.

The egress rule and the alternatives behind it are in
[ADR-0017](adr/0017-local-screen.md).

## What is sent where

- A photo: its medium thumbnail (about 1024 px on the long side), as
  stored in the library.
- A video: one JPEG grid of 8 frames, 4 across and 2 down, each cell
  480 px, numbered 1-8 left to right then top to bottom. The frames are
  spread from 10% to 90% of the clip, so fade-ins and fade-outs are
  skipped; HDR clips are tone-mapped first.

Each picture goes in one request to the Ollama server at `--endpoint`,
and nowhere else:

- `--endpoint` must be a loopback address: `localhost` (read as
  127.0.0.1, never looked up), `127.0.0.1` (any 127.x.y.z) or `[::1]`.
  Anything else is refused before the library is opened, and there is no
  flag to change that. A host name other than `localhost` is refused too,
  since a name could resolve anywhere.
- No redirect is followed: a server that answers with one stops the run.
- No proxy is used, whatever `HTTP_PROXY`, `ALL_PROXY` and friends say.
- Ollama cloud models (a `…-cloud` tag, or an entry with a remote host or
  remote model in `/api/tags`) are refused: they run on someone else's
  machine.

What your local Ollama does with a picture after that is up to Ollama.
Refusing cloud models is the guard the screen itself can give.

The model's reason stays on this machine: `eidetic screen`, `eidetic
search` and the slot picker (`serve --reel`, loopback only) show it.
Project files, OTIO exports, edit notes and every MCP reply carry only
the score and flags, and over MCP every private flag shows as just
`private`. MCP's `preview_sheet` refuses a page that holds a
private-flagged slot.

## Install Ollama and the model

1. Install Ollama from <https://ollama.com/download> and start it (the
   desktop app, or `ollama serve`).
2. Pull the model: `ollama pull gemma4:12b`.
3. Run `eidetic screen`.

Without a server the command says it cannot reach Ollama and how to
install and start it; without the model, it says to pull it.

## Cost

Measured with `gemma4:12b` on an RTX 5070 Ti: about 10.5 GB of VRAM,
about 1 s per photo and about 1.5 s per video grid. The first request
also loads the model. Building a video's grid runs ffmpeg 8 times before
its request; that time comes on top and depends on the clip's codec and
resolution (it has not been measured for this doc).

## The command

```
eidetic screen [--model gemma4:12b] [--endpoint http://127.0.0.1:11434]
               [--jobs 1] [--timeout 120]
```

- `--model`: any local vision model Ollama has pulled.
- `--endpoint`: `[http://]HOST[:PORT]`, port 11434 by default.
- `--jobs N` (1-8, default 1): assets in flight at once. `--jobs 2` lets
  one video's frames decode while another asset is being answered; more
  only helps when Ollama itself runs requests in parallel
  (`OLLAMA_NUM_PARALLEL`).
- `--timeout SECS` (default 120): how long one request may take, the
  model's first load included.

It screens every photo and video that has no verdict from this model's
digest, in a fixed order, and stores each verdict as soon as it comes
back, so a stopped run resumes where it left off. A new digest (you
pulled a newer `gemma4:12b`) screens everything again. Assets whose
original is offline (an unmounted root) are skipped and counted, photos
without a medium thumbnail wait for `eidetic thumbnail`, and videos wait
for ffmpeg and ffprobe when they are not installed. The run ends with
one line:

```
Screen: 812 screened (14 private, 97 junk or ≤3), 0 already screened by gemma4:12b (sha256:5e1f…), 3 no thumbnail (run `eidetic thumbnail`), 0 need ffmpeg/ffprobe, 1 unreadable, 0 failed
```

A server that cannot answer stops the run early: nothing listening, the
model gone or a redirect stop it at once, and three failed requests in a
row (timeouts, error statuses, answers with no verdict in them) stop it
too, so a model that rejects the request costs three requests, not the
whole library. What was screened is kept; re-run to resume. The command
exits non-zero when it stopped or a request failed.

## Flags and what they do

| Flag | Kind |
|---|---|
| `screenshot` | junk |
| `document` | junk |
| `receipt` | junk |
| `app-screen` (a chat, app or website screen) | junk |
| `qr-code` | junk |
| `bathroom` | private |
| `medical` | private |
| `nudity` | private |
| `id` (an identity document) | private |

A flag this build does not know (a newer build's, say) counts as private,
so a new private flag is never planned by an older build.

- **Plans** (prompt and recipe) never place a private-flagged shot. A
  junk-flagged one, or one scored 3 or less, is placed only after every
  other unused shot in its pool, clipped frames and received footage
  included; only repeats come later. A recipe fills each section from its
  own pool first, so a section whose pool is mostly junk still uses it.
  The cut list marks such a slot (`[junk: receipt]`, `[screen 2/10]`) and
  a plan note counts them. Scores do not reorder anything else.
- **Query swaps** never bring a private-flagged shot in. Like voiceover
  plans, they do not defer junk.
- **Exact swaps** (`reel edit --swap 4 IMG_2201`, MCP `edit_reel` with an
  asset) and **slot-picker picks** place what you name, flagged or not,
  and say the slot is flagged.
- **The slot picker** never offers a private-flagged shot, lists junk and
  low-scored ones last with their mark on the tile and the reason on
  hover. Opened directly, a flagged shot's pick page says so.
- **Search** hides nothing: `--fields screen` prints the mark, `--json`
  carries the whole verdict, and plain output adds `screen: <mark>` to a
  flagged hit. MCP's `search_library` carries `screen: {score, flags}`.
- An unscreened asset behaves as it did before the screen existed.

A slot's mark is what the screen said when the reel was planned or last
re-annotated (any swap or video retime re-reads it), not a live view.

## Overriding it

The screen is a signal. To place a shot it flagged, name it in an exact
swap or pick it in the slot picker. A wrong private flag keeps that shot
out of plans and query swaps until the asset is screened again by
another model digest; there is no command yet to clear one verdict.

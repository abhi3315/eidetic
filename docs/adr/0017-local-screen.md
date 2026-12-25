# ADR-0017: A local vision-model screen, and media sent only to loopback

Date: 2026-12-24
Status: accepted (owner, 2026-12-20: "write the follow-up tickets and queue them", ticket v1-28)

## Context

Planners pick shots by search score, so a screenshot, a receipt or a photo of a prescription that happens
to match a query lands in a reel. A test on 2026-12-19 ran Gemma 4 12B through Ollama on an RTX 5070 Ti
over the trip library: it was a good junk and privacy screen, a modest judge of taste and weak at
in-points. So the model is used as a screen, not a picker.

Until now no request Eidetic itself makes carries media. Its outbound requests are downloads: the
GeoNames dataset (`eidetic_core::geocoder`), pinned models by URL (`eidetic_ml::pinned`), Hugging Face
model snapshots (SigLIP, the face models, Whisper) and the effects engine's npm packages and headless
Chrome (`eidetic_render::engine`). None of them sends a picture. The one existing path for pixels is the
opt-in MCP `preview_sheet` (ADR-0012, `eidetic mcp --allow-previews`): it returns frames to the MCP
client, and a cloud client passes them to its provider; rule 6 below restricts it. The screen sends
pictures itself: every photo's thumbnail and a grid of every video's frames go to a model server. That
needs a rule.

## Decision

`eidetic screen` (eidetic-ingest `screen`, eidetic-cli `screen`) sends each asset's picture to an Ollama
server and stores a verdict per asset (`screens` table, migration 017): a 1-10 score, flags (junk:
screenshot, document, receipt, app-screen, qr-code; private: bathroom, medical, nudity, id), a one-line
reason and the model's name and digest. It runs only when invoked.

The egress rule:

1. **The first hop is a literal loopback address.** `--endpoint` is parsed as `[http://]HOST[:PORT][/]`
   with HOST `localhost` (rewritten to 127.0.0.1, never resolved), an IPv4 literal or a bracketed IPv6
   literal, and refused unless `is_loopback()`. Nothing is resolved and no socket opens before that.
   HTTPS, user info, a path or a query is refused. There is no flag to allow another host.
2. **No redirect is followed** (`redirects(0)`): a 3xx stops the run.
3. **No proxy** (`try_proxy_from_env(false)`), whatever the environment says.
4. **Cloud models are refused**: a tag ending in `cloud`, or an `/api/tags` entry with a non-empty
   `remote_host` or `remote_model`. This rests on how Ollama marks them as this is written; a later Ollama
   could mark them differently, so the check refuses on any of the markers.
5. **The reason stays local.** The CLI and the loopback slot picker show it. Project files, OTIO, edit
   notes and every MCP reply carry only score and flags, and MCP folds every private flag into one
   `private`, so a cloud client learns that a shot is private but not why.
6. **`preview_sheet` refuses a page with a private-flagged slot**, matched by the slot's asset and by the
   asset whose hash names the slot's source file (what the tile would be decoded from), before anything
   is decoded.

How verdicts are used: plans and query swaps search with private-flagged assets excluded (the same gate
that keeps offline assets out), and the chooser places a junk-flagged or score <= 3 shot after every other
unused shot, below clipped and received footage and above repeats. Exact swaps and slot-picker picks place
what the owner names, with a note. Unscreened assets plan as before. A flag slug this build does not know
reads as private, so a newer private flag fails closed.

## Consequences

- Opt-in, and one more thing to install (Ollama and the model) for those who want it; `gemma4:12b` takes
  about 10.5 GB of VRAM while it runs.
- What the local Ollama does with the pictures is outside Eidetic's control; the cloud refusal is the
  guard Eidetic can give. A model the owner set up to forward elsewhere under a local name is not caught.
- A wrong mark is cleared by the owner with `eidetic screen --clear`, stored beside the verdict
  (migration 018): the asset then reads as unscreened everywhere and is not screened again, under any
  digest, until `eidetic screen --recheck`. MCP exposes no way to clear a mark.
- A future build that adds a non-private flag hides those assets from an older build's plans until it is
  updated: the safer direction.
- Verdicts are kept per model digest, not per prompt version, so a changed prompt does not re-screen.

## Alternatives considered

- **Any endpoint, with a warning.** Rejected: one typo or a copied config sends a photo library to a
  stranger, and a warning in a long batch run goes unread.
- **Allow host names that resolve to loopback.** Rejected: resolution can change between the check and
  the connect, and `/etc/hosts` or DNS can point a name anywhere. Literal addresses leave nothing to
  resolve.
- **Allow a remote host behind a flag (`--allow-remote`).** Rejected for now: no one has asked for it, and
  the rule is easier to trust with no exception.
- **Use the screen as a picker (order by score).** Rejected: the 2026-12-19 test found its taste only
  modestly better than random, so the score only defers the lowest shots.
- **Send only private-flag counts over MCP, no flags.** Rejected: junk flags help an agent explain a plan
  and are not sensitive; folding private flags into one keeps what is.

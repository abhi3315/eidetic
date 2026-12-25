# Footage source and exposure

A reel should be made of the owner's own footage. A library also collects
other people's: WhatsApp and Telegram forwards, downloads, clips that came
back from an editing app. And some frames are unusable whatever their
source: a lens cap, the inside of a pocket, a blown-out sky. Prompt and
recipe plans place both kinds after every shot without the flaw. They are
deferred, never excluded: when the library has nothing else, they are
used, and the cut list says so.

## The source rule

Each asset's source (`origin` in the project file and the MCP cut list,
because `source` already names a slot's file) is `camera`, `received` or
`unknown`. The rule lives in one function, `eidetic_ingest::origin::classify`,
and is worked out when a reel is planned, from facts the database already
holds. It is never stored, so a better rule needs no re-import, and the
camera backfill below changes the answer for old videos straight away.

The facts are the imported filename, the camera make (EXIF `Make` for
photos, the container tags for videos), the software tag (EXIF `Software`,
or a video's `com.apple.quicktime.software`, `software` or `encoder`), and
the picture's short side (a video's stored display size; a photo's
original is read for its header, only when it has no make).

The first rule that matches decides:

| # | When | Source | Evidence shown |
|---|------|--------|----------------|
| 1 | a camera make | camera | `make Apple` |
| 2 | a messenger's filename | received | `WhatsApp filename` |
| 3 | a UUID filename | received | `UUID filename` |
| 4 | a software tag naming a messenger or editor | received | `software CapCut` |
| 5 | a camera filename and a short side of 1080 px or more | camera | `camera filename at 1080 px` |
| 6 | a short side of 720 px or less | received | `short side 480 px` |
| 7 | anything else | unknown | (`[source unknown]` in the cut list) |

A make always wins, so the owner's photos edited in Lightroom or Snapseed
stay camera. Filenames are matched on the name without its extension,
ignoring case:

- **Messengers:** WhatsApp `IMG-20240101-WA0001` (`-WA` and four digits)
  or any name containing `whatsapp`; Signal `signal-…`; Telegram
  `photo_2024-01-01_…`, `video_2024-01-01_…` or any name containing
  `telegram`; Messenger `received_…`; Facebook `FB_IMG_…`; Snapchat
  `Snapchat-…`.
- **UUID:** the name is a UUID (8-4-4-4-12 hex digits), alone or followed
  by `_` and a suffix. A 64-digit hash is not one.
- **Messenger and editor software:** the tag contains whatsapp, telegram,
  signal, messenger, instagram, snapchat, facebook, inshot, capcut,
  kinemaster or picsart. ffmpeg's own `Lavf…` is not one: every remux
  carries it.
- **Camera filenames**, anchored at the start: `IMG_1234`, `IMG_E1234`,
  `IMG_20240101_…`; `VID_20240101_…`, `PXL_20240101_…`; `DSC1234`,
  `DSC_1234`, `DSCF1234`; `MVI_`, `DJI_`, `GOPR`, `GX`, `GH` followed by
  digits; Samsung's `20240101_120000`. `IMG-1234` (a dash) is not one.

Where it goes wrong:

- An old phone or camera that recorded 640x480 or 720p and wrote no make
  is called received. It is only deferred: swap it back in.
- A WhatsApp photo saved on an iPhone is named `IMG_1234` with no make.
  At a short side of 1080 or more it reads as camera, otherwise unknown or
  received. Camera and unknown share a tier, so a wrong camera label
  changes the label, not the order.

## Exposure

The quality gate already decodes each candidate's frame for its sharpness
(the photo's medium thumbnail, or the video frame at the matched moment);
the same decode scores exposure, so it costs no extra ffmpeg run. The
grayscale picture is cut into square cells, 90 along its short side
(160x90 for a 16:9 frame either way up, 120x90 for a 4:3 thumbnail), and
three shares of cells are counted:

- `black`: cells whose mean luma is 20 or less;
- `white`: cells whose mean luma is 245 or more;
- `lit`: cells whose brightest pixel reaches 128. The maximum, not the
  mean, so a street lamp or a star a pixel wide still counts.

A frame is **dark** when `black ≥ 0.90` and `lit < 0.0005` (7 or fewer
lit cells of 14400), and **blown** when `white ≥ 0.85`. The thresholds come from a
synthetic set measured at three scales: a 1920x1080 video frame, a
1080x1920 portrait frame, and a 4032x3024 photo through its 1024-px
thumbnail (Lanczos3, JPEG q85), as reels measure photos. Values are
black / white / lit:

| scene | video 1920x1080 | portrait 1080x1920 | photo thumbnail | verdict |
|-------|-----------------|--------------------|-----------------|---------|
| black (luma 0-6) | 1.0000 0.0000 0.0000 | 1.0000 0.0000 0.0000 | 1.0000 0.0000 0.0000 | dark |
| white (250-255) | 0.0000 1.0000 1.0000 | 0.0000 1.0000 1.0000 | 0.0000 1.0000 1.0000 | blown |
| night city | 0.9790 0.0000 0.0261 | 0.9794 0.0000 0.0265 | 0.9736 0.0000 0.0312 | passes |
| starfield | 1.0000 0.0000 0.0224 | 1.0000 0.0000 0.0228 | 1.0000 0.0000 0.0130 | passes |
| moon and five lamps | 0.9991 0.0000 0.0017 | 0.9992 0.0000 0.0023 | 0.9989 0.0000 0.0031 | passes |
| daylight | 0.0000 0.0000 1.0000 | 0.0000 0.0000 1.0000 | 0.0000 0.0000 0.5000 | passes |
| snow field (215-245) | 0.0000 0.0000 1.0000 | 0.0000 0.0000 1.0000 | 0.0000 0.0000 1.0000 | passes |
| sky 40% blown | 0.0000 0.4000 1.0000 | 0.0000 0.4000 1.0000 | 0.0000 0.3889 1.0000 | passes |

The darkest scene that must pass, a moon and five lamps on black, keeps
over 3x the lit share the dark verdict allows at every scale. These are
synthetic frames; the thresholds have not been checked against a real
library yet. `eidetic-ingest`'s ignored `calibrate_sharpness_on_real_media`
test prints every file's shares for that.

What the check does not do:

- A frame that is flat black or white (no texture at all) has no sharpness
  either, so the sharpness floor drops it before exposure is looked at. A
  dark frame with sensor noise or a little texture clears the floor and is
  deferred.
- Only the planned (or swapped-in) moment's frame is measured. `--min-sharpness 0` turns
  the gate off, and exposure with it.
- Voiceover slots are not measured, so their `exposure` is always absent.
  A query swap measures the frame it brings in (the decode its sharpness
  check already makes) and marks it, but does not defer it. An exact swap
  or a slip is placed as asked and not measured: its `exposure` is absent.

## Planning order

Every prompt and recipe plan picks shots through one chooser. Among the
unused candidates, the first of these that differs decides:

1. a repeat of a shot already placed comes last (no score buys a repeat);
2. then a shot the local screen flagged as junk or scored 3 or less
   (`eidetic screen`, see [screen.md](screen.md));
3. then a clipped frame (dark or blown);
4. then received footage;
5. then a shot whose orientation is in doubt;
6. then a shot that would not fill the frame (letterboxed or pillarboxed);
7. in a sectioned plan (a recipe, or a prompt reel cut to music), then
   another moment of a video already placed;
8. in a sectioned plan, then a shot from a day that has given more whole
   shares (the spans over the capture days, at least two; undated shots
   count as one day);
9. then the better match.

A prompt reel without music skips steps 7 and 8.

So a received shot comes after every unused camera or unknown shot, even
a doubtful or letterboxed one, and a clipped frame after a received one:
an unusable frame is worse than a usable forward. A screenshot or a
receipt is not a shot at all, so it waits behind both. Recipes fill each
section from its own pool first, so a section can take a received shot
while another section's pool still holds a camera shot.

A shot the screen flagged private (bathroom, medical, nudity, an ID) is
not in this order at all: every plan and query swap searches with it left
out, so it is never placed unless someone names it in an exact swap. An
unscreened shot is never deferred by the screen.

Every slot of a cut list shows its source: `[camera: make Apple]`,
`[received: WhatsApp filename]` or `[source unknown]`, and
`[frame mostly near black]` or `[frame blown out]` when its frame was
clipped. The plan notes count the slots that still hold received footage
or a clipped frame. MCP's cut list has `origin`, `origin_evidence` and,
only on a clipped slot, `exposure` (`dark` or `blown`). A slot planned
before the check existed has `origin` null and no mark; an edit that swaps
or retimes a video slot judges every slot again.

Swaps and voiceover plans defer neither received footage, clipped frames
nor junk-flagged shots: a swap asks for a query's best shot, and voiceover
picks among the few hits for what is being said. Neither a query swap
nor a voiceover plan ever takes a private-flagged shot; an exact swap
places what it names. A swapped-in slot still shows its source
mark, and a query swap its exposure mark.

## Backfill

Videos imported before their camera make was read have none. Run:

```
eidetic import --backfill-camera
```

It lists every video with no make and no stored container tags, probes
each with ffprobe, and stores the make, model and tags (filling empty
columns, never overwriting one). It reads the files only, and stores each
video as soon as it is probed, so an interrupted run picks up where it
stopped. It ends with one line of counts:

```
Camera backfill: 212 filled, 40 without a make, 3 missing, 0 offline, 1 unreadable
```

- **filled**: probed, with a make.
- **without a make**: probed, but the container names no make. Its tags
  are stored, so the next run skips it.
- **missing**: the file is not there (a deleted file, or a library on a
  drive that is not mounted). Skipped, never an error, and listed again
  next run.
- **offline**: referenced in place ([ADR-0016](adr/0016-library-storage.md))
  and its original cannot be read now: its root is not available, or the
  file changed since the last rescan. Skipped, never an error, and listed
  again next run; mount the root and run `eidetic rescan` first. A
  referenced video that can be read is probed where its original is now.
- **unreadable**: ffprobe could not read it. Skipped and listed again.

A video whose container has no tags at all stores nothing and is probed
again on every run. That is one header read, and it shows up under
"without a make" each time. The backfill needs ffprobe and refuses to run
without it.

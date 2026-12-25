# Visual cues per meeting app

The speaker of a chunk is named from the video: each app shows a name label on every tile
and marks whoever is speaking. What the app draws differs, so it is read per app in
`scripts/screen_apps.py`. How labels are matched and how votes become speakers is the same
for every app (`scripts/_speaker_core.py`, `scripts/assign_speakers.py`).

The app comes from the recording's `com.meeting-assistant.app` tag (`GoogleMeet` → `meet`,
`ZoomWeb` → `zoom`). `assign_speakers.py` stops on any other tag. One app's cues give
wrong answers on another's video, without any error.

These cues are empirical. They held for the Meet and Zoom web UIs in November 2026 and may
drift. If speaker detection accuracy drops, start here.

## Common to every app

### Layouts

A layout says where the tiles are, in native pixels of the recording. Pass every layout
the meeting shows with `--layout`, repeatable. Each re-read of the names (once a second)
uses the layout that names the most tiles, so one run covers a meeting that changes layout.
There are two forms:

- `ROWSxCOLS@x1,y1,x2,y2[@LABEL]`: an even grid. `x1,y1,x2,y2` are the outer edges of all
  tiles, and the gap between tiles is the app's (Meet 25 px, Zoom 2 px).
- `tiles@x1,y1,x2,y2;x1,y1,x2,y2;...[@LABEL]`: tile by tile, for rows of unequal tiles or a
  centred strip. The positions are T1, T2, ...

`LABEL` is `BOTTOM`, the label's inset from the tile bottom, or `BOTTOM,LEFT,W,H`. Omitted,
it takes the app's label geometry.

**To measure a layout:**

1. Crop the tile area of a frame at native size and read the edges.
2. A lit tile's outline can sit outside the tile (Meet) or inside it (Zoom), so measure an
   unlit tile, or use the outline itself as the edge in Zoom.
3. Run `check_frame.py` with the same `--app`, `--layout` and `--cue` values on frames with
   a known speaker in each layout. Every tile should be named, and every unlit tile should
   read ≈0 on the outline measure.

An earlier version derived the boxes from a guessed gallery box. The top-row indicator
regions landed above the tiles and the right column outside them, so almost every utterance
went to the bottom-left person, while the pipeline ran without errors. Always run
`check_frame.py` before trusting the output.

### Name labels

The label is white text on a dark plate at the tile's bottom-left. It is matched as follows:

1. Crop the label region.
2. Threshold it at luminance > 180, which keeps the text as a binary mask.
3. Downsample the mask to 25×130 and take the normalised cross-correlation against each
   reference built by `build_name_refs.py`.

A tile is named only on a clear match: score ≥ 0.3, at least 0.15 above the runner-up, and
no other tile claiming the same person with a higher score. Frames in a layout you did not
pass give no names instead of wrong ones.

Apps move tiles by a few pixels. In Meet's strip a +5 px shift was seen, and a 3 px shift
halved the right name's score. So the label is compared at every offset within ±6 cells
horizontally and ±3 vertically, and the best offset counts. For Meet's 260×50 label a cell
is 2 px; for Zoom's 120×22 label it is about 1 px. The offset found also moves the regions
where the speaking cues are read.

- **Truncated names.** Small tiles truncate long names (「Firstname Lastn…」). The visible
  part still matches the full label in a bigger tile. Use the full name, seen in a bigger
  tile, as the reference name.
- **Labels that change.** A label can look different for a while: Zoom puts a red
  muted-mic icon before the name and shifts the text about 16 px. Add a second reference
  `name|variant`, for example `T2=山田太郎|muted`. All of a person's references count as
  that person.
- **The user's own tile.** It can lie outside a layout (in Meet's strip it sits below the
  2×2). It need not be covered, because a lit tile outside the layout is simply not seen.
  Build its reference from another layout with `build_name_refs.py --append`.
- **Late joiners.** The set of references must cover everyone who appears, so add a late
  joiner's name.

### Screen shares

Frame files of a share are often 30–40 % larger than gallery frames, which makes the size a
cheap pre-filter. When the share covers most of the meeting, the size says nothing. Build a
contact sheet of the shared region per minute instead, and read where the content changes.
Crop only the shared surface: the tiles and the presenter's account picture in the
browser's top-right corner are faces.

## Google Meet (`--app meet`, 2880×1566 recordings)

### Speaking cues

- **`indicator`** (the default): 2–3 small blue sound-wave dots at the tile's top-right,
  roughly 110×55 px inside the tile. The colour is a bright cyan-blue, about
  `rgb(132, 203, 245)`. The test `blue > 200 AND blue-red > 40 AND blue-green > 20` finds it
  without false positives on skin or neutral backgrounds (`blueness()`).
- **`border`**: an outline about 1–6 px outside the tile. It is blue for a camera tile and
  takes the avatar's colour for a camera-off tile (orange and green were seen).
  - `meet_border()` measures the non-dark share of a 1–6 px strip outside each side, and
    the third-best side decides. An outline lights all four sides; a tile Meet has moved
    lights at most one or two.
- **`both`**: either cue.

**A camera-off tile shows no blue indicator at all.** It shows only the outline and a
pulsing halo around the avatar. Measured on 2026-11-24 (47 min, two of four remote people
camera-off):

- With `indicator` only, both camera-off voices were named after a third person, and 135
  chunks went to the wrong person.
- With `both`, all four were named correctly.

The outline needs tile edges accurate to a few pixels; otherwise the strip lies inside the
tile's video.

- In the screen-share strip with measured edges, lit tiles read 0.71–1.00 and all others
  0.00, at both 2880 and 1920 px.
- In the 2×2 gallery box below, accurate to about 10 px only, the user's unlit tile read
  0.71–0.87.

So the default cue stays `indicator`. Use `both` only after `check_frame.py` shows
`border≈0` on unlit tiles.

### Labels

The label sits ~25 px right of the tile edge and is about 260 × 50 px, enough for 4–6
Japanese characters.

- In the 2026-11-20 gallery box, its bottom was ~55 px above the tile bottom; this is the
  default.
- In the screen-share strip and the 2026-11-24 gallery, it was ~18 px (`@18`).

With the shift search:

- In the strip, the right name scored 0.84–1.00 and the runner-up ≤ 0.54.
- In the old gallery, the right name scored 0.67–1.00, but the user's tile came within
  0.17–0.18 of another name.

### Layouts

The default is the 2×2 gallery `2x2@330,130,2551,1389`. It was re-measured on 2026-11-26 from
27 frames of the 2026-11-20 recording (pixels that are not the background in most frames):

| Position | x1   | y1   | x2   | y2   |
| -------- | ---- | ---- | ---- | ---- |
| TL       |  330 |  130 | 1427 |  747 |
| TR       | 1452 |  130 | 2551 |  747 |
| BL       |  330 |  772 | 1427 | 1389 |
| BR       | 1452 |  772 | 2551 | 1389 |

The earlier default `2x2@317,151,2592,1382` was off by up to 41 px.

On macOS, `scripts/propose_tiles.py` proposes these layouts from per-minute frames. It found
every layout below within 1-5 px, and the 2026-11-26 galleries of three
(`tiles@34,144,955,1374;980,144,1901,1374;1926,144,2847,1374`) and four
(`tiles@34,302,719,1214;745,302,1427,1214;1452,302,2137,1214;2162,302,2847,1214`) within
1 px of a hand measurement.

A name must be read as white text at least once: Meet draws names in white, while the texts
taken for names that were not names were dark text on a light button (a Gemini tip's "Don't
show again", brightest 2 % of the box at most 204), a toolbar control (149) and a garbled
read (170). A real name
read darker only while the whole window was dimmed (176) or over a light avatar (112), and
reached 248-255 in another frame.

Measured on the 2026-11-24 recording:

| Layout | Spec |
| --- | --- |
| Screen share, 3 remote + user (strip of 2×2, user inside) | `2x2@2118,278,2846,1242@18` |
| Screen share, 4 remote (2×2 strip, user's tile below it) | `2x2@2118,130,2848,962@18` |
| Gallery of 5 after the share (2 tiles over 3) | `tiles@330,129,1427,747;1452,129,2550,747;35,772,955,1389;981,772,1901,1389;1927,772,2847,1389@18` |

A 1×1 spotlight view gives no names. The voice labels carry names through it, and
`--intro-fallback NAME --intro-sec N` is a last resort.

### Screen share

Meet moves the tiles to a strip on the right and shows the shared surface on the left,
roughly the leftmost 70 % of the frame. A banner near the top says
"<name> (Presenting…)" or "<name> (画面を共有して…)".

`crop_shared.py`'s default crop (`1200:1300:50:140`) covers the left region in Meet's
left-dominant share at 2880×1566. Otherwise, pass `--crop W:H:X:Y`.

## Zoom web client (`--app zoom`, 1440×782 recordings)

### Speaking cue

**`outline`** (the only cue): a green outline about 2 px wide, drawn just inside the tile.
Zoom's tiles touch each other, so there is no background outside them to look at.

- `zoom_outline()` checks each side's strip 0–3 px inside the edge for Zoom green
  (`g > 150, g-r > 60, g-b > 40`), and the third-best side decides.
- It also lights a camera-off tile.
- Measured on 2026-11-24 on five frames: lit tiles 1.00, all others 0.00. This included a
  camera-off, muted tile.

The green "You are viewing …'s screen" banner sits below the strip, outside the tiles.

**The outline is sticky.** It jumps to whoever made the latest sound (a listener's
"うん", or echo from a participant's speakers) and stays there until someone else is heard.
On 2026-11-24:

- It was lit 97 % of the time.
- During a 16 s turn of one speaker, it moved several times between his tile and a
  listener's.
- His voice label agreed with it only 75 %, even on chunks of 4 s or more and at any time
  shift (−1 to +5 s).

So for Zoom the video names whole voice labels by majority, and no single chunk is
corrected by its own video (`App.chunk_video = False`).

### Labels

A dark plate at the tile's bottom-left, about 120 × 22 px, ~6 px from the left and ~4 px
above the bottom (`ZOOM_LABEL`).

- Names are cut off with "…" ("Firstname Lastname (Company Na…").
- A muted participant's label starts with a red mic icon, which needs a `|muted`
  reference.

### Layouts

Zoom has no default layout. In the speaker view during a share, it shows a strip of
touching tiles of about 207 × 116 px above the shared screen. The strip is centred, so it
moves when someone joins. Measured on 2026-11-24:

| Layout | Spec |
| --- | --- |
| Strip of 3 | `tiles@408,51,614,166;615,51,821,166;822,51,1028,166` |
| Strip of 4 | `tiles@304,51,510,167;511,51,717,167;719,51,925,167;926,51,1132,167` |

The shared screen sits below the strip; crop it with `crop_shared.py --crop W:H:X:Y`.
